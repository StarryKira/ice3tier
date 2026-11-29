//! Windows 上的本机 RPC：命名管道。
//!
//! - 系统服务的管道是 `\\.\pipe\i3t`，访问控制给 SYSTEM、Administrators 和 Core 自己的账户全部权限，给
//!   Authenticated Users 读写，但不给"新建管道实例"（`FILE_CREATE_PIPE_INSTANCE`，和 `FILE_APPEND_DATA` 是同一位）：
//!   别人不能在 Core 的名下再开一个实例来冒充它。谁能用由 Core 在握手时按对端身份决定。
//! - 其它状态目录的管道只给当前账户、SYSTEM 和 Administrators。
//! - 第一个实例用 `FILE_FLAG_FIRST_PIPE_INSTANCE` 建：别人抢先建了同名管道时 Core 建不出来，记一条错误。
//! - 管道的属主明确写上：SYSTEM 运行时是 SYSTEM，提权的管理员是 Administrators，否则是当前账户。客户端连上之后
//!   先看属主：系统服务的管道要是 SYSTEM 或 Administrators，其它的还可以是自己。普通用户建不出属主是这两个组的
//!   管道，所以抢先建了同名管道的也冒充不了 Core。不看服务端进程的令牌：普通用户打不开 SYSTEM 进程的令牌。
//! - 对端身份：读到握手之后（命名管道要先读到数据才能模拟）`ImpersonateNamedPipeClient`，取线程令牌里的账户和
//!   已启用的组，马上 `RevertToSelf`。客户端打开管道时只给"识别"级别的模拟（`SECURITY_IDENTIFICATION`），
//!   冒充的服务端拿不到它的身份去做别的事。

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use tokio::task::JoinSet;
use tokio::time::Instant;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_NONE_MAPPED, ERROR_PIPE_BUSY, GENERIC_READ, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    LookupAccountNameW, PSID, RevertToSelf, SID_AND_ATTRIBUTES, SID_NAME_USE, TOKEN_GROUPS, TOKEN_QUERY, TOKEN_USER, TokenGroups, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::SystemServices::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY};
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

use super::access::{Account, Identity};
use super::client::ConnectError;
use super::endpoint::{Endpoint, pipe_suffix};
use super::server::{self, Backend, Server};
use crate::state::windows::{
    ADMINISTRATORS, Account as Me, Descriptor, Local, SYSTEM, security_attributes, sid_string, token_information, wide,
};

/// 系统服务的管道。
const SYSTEM_PIPE: &str = r"\\.\pipe\i3t";

/// Authenticated Users 对系统服务的管道的权限：读（`FILE_GENERIC_READ`），写数据和属性，但没有
/// `FILE_APPEND_DATA`（对管道来说就是 `FILE_CREATE_PIPE_INSTANCE`）。
const READ_WRITE: u32 = 0x0012_019B;

pub(crate) type Stream = NamedPipeClient;

pub(crate) fn endpoint_path(state_dir: &Path, system: bool) -> PathBuf {
    if system { PathBuf::from(SYSTEM_PIPE) } else { PathBuf::from(format!(r"{SYSTEM_PIPE}-{}", pipe_suffix(state_dir))) }
}

/// 运行这个进程的账户，查一次。
fn me() -> io::Result<&'static Me> {
    static ME: OnceLock<Me> = OnceLock::new();
    if let Some(me) = ME.get() {
        return Ok(me);
    }
    let me = Me::current()?;
    Ok(ME.get_or_init(|| me))
}

/// 监听着的管道：下一个等客户端的实例。
pub(crate) struct Listener {
    name: PathBuf,
    sddl: String,
    next: NamedPipeServer,
}

impl Listener {
    /// 建出第一个实例。
    ///
    /// # Errors
    ///
    /// 同名的管道已经有了（另一个 Core，或者别的程序抢先建了），或者建不出来。
    pub(crate) fn bind(endpoint: &Endpoint) -> anyhow::Result<Self> {
        let me = me().context("查询运行节点的账户")?;
        let owner = if me.user == SYSTEM {
            "SY"
        } else if me.privileged {
            "BA"
        } else {
            &me.user
        };
        let everyone = if endpoint.system { format!("(A;;{READ_WRITE:#x};;;AU)") } else { String::new() };
        let sddl = format!("O:{owner}D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{}){everyone}", me.user);
        let next = create(&endpoint.path, &sddl, true).map_err(|error| {
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED.cast_signed()) {
                anyhow::anyhow!("管道 {} 已经存在：另一个节点在用同一个状态目录运行，或者被别的程序抢先占用", endpoint.path.display())
            } else {
                anyhow::Error::new(error).context(format!("建立管道 {}", endpoint.path.display()))
            }
        })?;
        Ok(Self { name: endpoint.path.clone(), sddl, next })
    }
}

/// 建一个管道实例，访问控制按 `sddl`。
fn create(name: &Path, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let mut attributes = security_attributes(&descriptor);
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: `attributes` 是一个完整的 SECURITY_ATTRIBUTES，指向的描述符 `descriptor` 在这次调用之后才释放；
    // 系统在建管道时复制描述符，不留着这个指针。
    unsafe { options.create_with_security_attributes_raw(name.as_os_str(), (&raw mut attributes).cast()) }
}

/// 接受连接，每条交给 [`server::serve`]，直到这个 future 被丢弃（连同所有连接）。
pub(crate) async fn accept<B: Backend>(mut listener: Listener, server: Arc<Server<B>>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            connected = listener.next.connect() => {
                // 先建出下一个实例，再把连上的这个交出去：中间没有一段时间管道名不存在，别人抢不走。
                let next = match create(&listener.name, &listener.sddl, false) {
                    Ok(next) => next,
                    Err(error) => {
                        tracing::warn!(%error, "本机接口：建立新的管道实例失败");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let pipe = std::mem::replace(&mut listener.next, next);
                match connected {
                    Ok(()) => {
                        let slot = server.admit();
                        connections.spawn(server::serve(Arc::clone(&server), pipe, slot, Box::new(identify)));
                    }
                    Err(error) => tracing::debug!(%error, "本机接口：等待客户端连接失败"),
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// 握手时取对端身份：模拟客户端，取线程令牌，马上回到自己。全在这一次调用里做完，不跨 `await`：
/// 模拟是按线程的。
fn identify(pipe: &NamedPipeServer, _groups: bool) -> Pin<Box<dyn Future<Output = io::Result<Identity>> + Send>> {
    let identity = impersonated(pipe.as_raw_handle());
    Box::pin(async move { identity })
}

fn impersonated(pipe: HANDLE) -> io::Result<Identity> {
    // SAFETY: `pipe` 是一个连着客户端、已经读到过数据的管道实例的句柄。
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentThread 返回的伪句柄不用关闭；以进程自己的身份打开（客户端只给了识别级别）；成功时系统把
    // 令牌句柄写进局部变量 `token`。
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &raw mut token) };
    let error = io::Error::last_os_error();
    // SAFETY: 不碰内存。
    if unsafe { RevertToSelf() } == 0 {
        // 回不到自己的身份时这个线程一直带着客户端的令牌：不能让它再跑别的任务。
        tracing::error!(error = %io::Error::last_os_error(), "本机接口：模拟客户端之后无法恢复本进程的身份，节点退出");
        std::process::abort();
    }
    if opened == 0 {
        return Err(error);
    }
    // SAFETY: `token` 是刚打开的有效句柄，交给 `OwnedHandle` 关闭。
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let user = token_information(&token, TokenUser)?;
    // SAFETY: 系统在缓冲区开头写了一个 TOKEN_USER，其中的 SID 指向同一个缓冲区里面，缓冲区这时还在。
    let user = sid_string(unsafe { user.as_ptr().cast::<TOKEN_USER>().read() }.User.Sid)?;
    let groups = token_information(&token, TokenGroups)?;
    let groups = groups.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: 系统在缓冲区开头写了一个 TOKEN_GROUPS，后面跟着 `GroupCount` 个 SID_AND_ATTRIBUTES，SID 都指向同一个
    // 缓冲区里面，缓冲区这时还在。
    let count = unsafe { (*groups).GroupCount } as usize;
    // SAFETY: 同上；`Groups` 是数组的开头。
    let first = unsafe { (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>() };
    let mut principals = vec![user.clone()];
    for index in 0..count {
        // SAFETY: `index` 小于 `GroupCount`，这一项在缓冲区里面。
        let group = unsafe { first.add(index).read_unaligned() };
        let enabled = group.Attributes & SE_GROUP_ENABLED.cast_unsigned() != 0;
        let deny_only = group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY.cast_unsigned() != 0;
        if enabled && !deny_only {
            principals.push(sid_string(group.Sid)?);
        }
    }
    let me = me()?;
    let admin = user == SYSTEM || user == me.user || principals.iter().any(|sid| sid == ADMINISTRATORS);
    Ok(Identity { key: user.clone(), display: user, principals, admin })
}

/// 连上 `endpoint` 的管道，确认属主是 Core 才用得了的账户。
pub(crate) async fn connect(endpoint: &Endpoint) -> Result<Stream, ConnectError> {
    let name = wide(endpoint.path.as_os_str()).map_err(ConnectError::Io)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let handle = loop {
        // SAFETY: `name` 以 0 结尾；不给安全属性和模板。只要读和写数据：没有 `FILE_APPEND_DATA`（管道的"新建实例"），
        // Core 不给普通用户它。只给识别级别的模拟。
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | FILE_WRITE_DATA,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break handle;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(i32::cast_unsigned) {
            Some(ERROR_FILE_NOT_FOUND) => return Err(ConnectError::NotRunning),
            // 实例都在用（Core 刚接受一条、还没建出下一个）：等一下。
            Some(ERROR_PIPE_BUSY) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(20)).await,
            _ => return Err(ConnectError::Io(error)),
        }
    };
    // SAFETY: `handle` 是刚打开的有效句柄，交给 `OwnedHandle` 关闭。
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let owner = Descriptor::owner_of(handle.as_raw_handle()).and_then(|descriptor| descriptor.owner()).map_err(ConnectError::Io)?;
    let me = me().map_err(ConnectError::Io)?;
    let trusted = owner == SYSTEM || owner == ADMINISTRATORS || (!endpoint.system && owner == me.user);
    if !trusted {
        return Err(ConnectError::Impostor(owner));
    }
    // SAFETY: 句柄是以 FILE_FLAG_OVERLAPPED 打开的管道客户端，所有权交给 tokio。
    unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }.map_err(ConnectError::Io)
}

/// `[local]` 里的一项解析成 SID。直接写的 SID 照收（检查写法）；账户和组按名字在本机和域里找。
pub(crate) fn principal(account: &Account) -> io::Result<Option<String>> {
    let (Account::User(name) | Account::Group(name)) = account;
    if name.starts_with("S-1-") {
        let text = wide(OsStr::new(name))?;
        let mut sid: PSID = ptr::null_mut();
        // SAFETY: `text` 以 0 结尾；成功时系统分配 SID，地址写进 `sid`。
        if unsafe { ConvertStringSidToSidW(text.as_ptr(), &raw mut sid) } == 0 {
            return Ok(None);
        }
        let sid = Local(sid);
        return sid_string(sid.0).map(Some);
    }
    let text = wide(OsStr::new(name))?;
    let (mut sid_len, mut domain_len) = (0u32, 0u32);
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: 只问要多大：不给缓冲区，系统只往三个局部变量里写。
    let sized = unsafe {
        LookupAccountNameW(
            ptr::null(),
            text.as_ptr(),
            ptr::null_mut(),
            &raw mut sid_len,
            ptr::null_mut(),
            &raw mut domain_len,
            &raw mut kind,
        )
    };
    if sized == 0 {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(i32::cast_unsigned) {
            Some(ERROR_INSUFFICIENT_BUFFER) => {}
            Some(ERROR_NONE_MAPPED) => return Ok(None),
            _ => return Err(error),
        }
    }
    let mut sid = vec![0u64; (sid_len as usize).div_ceil(8)];
    let mut domain = vec![0u16; domain_len as usize];
    // SAFETY: 两个缓冲区可写，至少有系统刚说的那么大；系统只往它们和三个局部变量里写。
    let found = unsafe {
        LookupAccountNameW(
            ptr::null(),
            text.as_ptr(),
            sid.as_mut_ptr().cast(),
            &raw mut sid_len,
            domain.as_mut_ptr(),
            &raw mut domain_len,
            &raw mut kind,
        )
    };
    if found == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error().map(i32::cast_unsigned) == Some(ERROR_NONE_MAPPED) { Ok(None) } else { Err(error) };
    }
    sid_string(sid.as_mut_ptr().cast()).map(Some)
}

#[cfg(test)]
mod tests {
    use i3t_model::local::{CoreState, LiveStatus, PingReport, Role};
    use tokio::sync::watch;

    use super::*;
    use crate::local::access::Access;
    use crate::local::client::Client;

    struct Quiet;

    impl Backend for Quiet {
        fn status(&self) -> LiveStatus {
            LiveStatus { version: "windows-test".into(), ..LiveStatus::default() }
        }

        fn ping(&self, _peer: String, _count: u32) -> impl Future<Output = PingReport> + Send + 'static {
            std::future::ready(PingReport::default())
        }
    }

    #[tokio::test]
    async fn the_pipe_serves_its_own_account_and_nobody_can_open_a_second_one() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::of(dir.path());
        assert!(endpoint.path.to_string_lossy().starts_with(r"\\.\pipe\i3t-"), "{}", endpoint.path.display());
        let listener = Listener::bind(&endpoint).unwrap();
        assert!(Listener::bind(&endpoint).is_err(), "第一个实例已经有了");
        let (_state, states) = watch::channel(CoreState::Running);
        let server = Arc::new(Server::new(Quiet, Access::default(), "t".into(), None, states));
        let serving = tokio::spawn(accept(listener, server));
        for _ in 0..3 {
            let stream = connect(&endpoint).await.expect("连得上自己的管道");
            let mut client = Client::handshake(stream).await.unwrap();
            assert_eq!(client.welcome().role, Role::Admin, "Core 自己的账户");
            let status: LiveStatus = client.call("status", serde_json::Value::Null, Duration::from_secs(5)).await.unwrap();
            assert_eq!(status.version, "windows-test");
        }
        serving.abort();
        let _ = serving.await;
        assert!(matches!(connect(&endpoint).await, Err(ConnectError::NotRunning)), "关掉之后就没有了");
    }

    #[test]
    fn accounts_resolve_to_sids() {
        let me = me().unwrap();
        let name = std::env::var("USERNAME").unwrap();
        assert_eq!(principal(&Account::User(name)).unwrap().as_deref(), Some(me.user.as_str()));
        assert_eq!(principal(&Account::User(SYSTEM.into())).unwrap().as_deref(), Some(SYSTEM));
        assert_eq!(principal(&Account::Group("Administrators".into())).unwrap().as_deref(), Some(ADMINISTRATORS));
        assert_eq!(principal(&Account::User("S-1-not-a-sid".into())).unwrap(), None);
        assert_eq!(principal(&Account::User("i3t-no-such-user-0xdead".into())).unwrap(), None);
    }
}
