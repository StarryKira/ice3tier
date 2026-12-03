//! Windows 上的本机 RPC：命名管道。这里是两端都要用的部分；监听那一侧在 `i3t-agent` 里。
//!
//! - 系统服务的管道是 `\\.\pipe\i3t`，别的状态目录的是 `\\.\pipe\i3t-<状态目录路径的摘要>`。
//! - 客户端连上之后先看管道的属主：系统服务的管道要是 SYSTEM 或 Administrators，其它的还可以是自己。Core 建管道时
//!   明确写上属主，普通用户建不出属主是这两者的管道，所以抢先建了同名管道的也冒充不了 Core。不看服务端进程的令牌：
//!   普通用户打不开 SYSTEM 进程的令牌。
//! - 客户端打开管道时只给"识别"级别的模拟（`SECURITY_IDENTIFICATION`），冒充的服务端拿不到它的身份去做别的事。
//!
//! 后面是几个和安全对象打交道的小工具，Core 管状态目录的访问控制时也用它们。

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::time::Instant;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SUCCESS, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WIN32_ERROR,
};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorOwner, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_INFORMATION_CLASS,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::client::ConnectError;
use crate::endpoint::{Endpoint, pipe_suffix};

/// SYSTEM 的 SID。
pub const SYSTEM: &str = "S-1-5-18";
/// Administrators 组的 SID。
pub const ADMINISTRATORS: &str = "S-1-5-32-544";

/// 系统服务的管道。
const SYSTEM_PIPE: &str = r"\\.\pipe\i3t";

pub type Stream = NamedPipeClient;

pub(crate) fn endpoint_path(state_dir: &Path, system: bool) -> PathBuf {
    if system { PathBuf::from(SYSTEM_PIPE) } else { PathBuf::from(format!(r"{SYSTEM_PIPE}-{}", pipe_suffix(state_dir))) }
}

/// 连上 `endpoint` 的管道，确认属主是 Core 才用得了的账户。
pub(crate) async fn connect(endpoint: &Endpoint) -> Result<Stream, ConnectError> {
    let name = wide(endpoint.path().as_os_str()).map_err(ConnectError::Io)?;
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
    let owner = owner_of_kernel_object(handle.as_raw_handle()).map_err(ConnectError::Io)?;
    let me = current_user().map_err(ConnectError::Io)?;
    let trusted = owner == SYSTEM || owner == ADMINISTRATORS || (!endpoint.is_system() && owner == me);
    if !trusted {
        return Err(ConnectError::Impostor(owner));
    }
    // SAFETY: 句柄是以 FILE_FLAG_OVERLAPPED 打开的管道客户端，所有权交给 tokio。
    unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }.map_err(ConnectError::Io)
}

/// 运行这个进程的账户的 SID，写成 `S-1-5-…`。
///
/// # Errors
///
/// 打不开进程的令牌，或者读不出里面的账户。
pub fn current_user() -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess 返回的伪句柄不用关闭；成功时系统把打开的令牌句柄写进局部变量 `token`。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `token` 是刚打开的有效句柄，交给 `OwnedHandle` 关闭。
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let user = token_information(&token, TokenUser)?;
    // SAFETY: 系统在缓冲区开头写了一个 TOKEN_USER，其中的 SID 指向同一个缓冲区里面，缓冲区这时还在。
    unsafe { sid_string(user.as_ptr().cast::<TOKEN_USER>().read().User.Sid) }
}

/// 打开着的内核对象（比如命名管道）的属主的 SID。句柄要有效、带 READ_CONTROL。
fn owner_of_kernel_object(handle: HANDLE) -> io::Result<String> {
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: 调用方保证句柄有效、带 READ_CONTROL；属主从整个描述符里取，不单独要它的指针。成功时系统分配描述符，
    // 地址写进 `descriptor`。
    check(unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut descriptor,
        )
    })?;
    let descriptor = Local(descriptor);
    let mut owner: PSID = ptr::null_mut();
    let mut defaulted = 0;
    // SAFETY: 描述符有效；系统只往两个局部变量里写，`owner` 指向描述符里面，`descriptor` 到函数结束才释放。
    if unsafe { GetSecurityDescriptorOwner(descriptor.0, &raw mut owner, &raw mut defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if owner.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "安全描述符中没有属主"));
    }
    // SAFETY: `owner` 指向描述符里面的 SID，`descriptor` 这时还在。
    unsafe { sid_string(owner) }
}

/// Win32 的返回值是不是成功。
///
/// # Errors
///
/// 不是 `ERROR_SUCCESS` 时，是它说的那个系统错误。
pub fn check(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(status.cast_signed())) }
}

/// 令牌里的一项信息，放在按 8 字节对齐的缓冲区里。
///
/// # Errors
///
/// 系统读不出这一项。
pub fn token_information(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut needed = 0u32;
    // SAFETY: 不给缓冲区，只问要多大；系统只往局部变量 `needed` 里写。
    unsafe { GetTokenInformation(token.as_raw_handle(), class, ptr::null_mut(), 0, &raw mut needed) };
    let mut buffer = vec![0u64; needed.div_ceil(8) as usize];
    // SAFETY: 缓冲区可写，至少有 `needed` 个字节。
    if unsafe { GetTokenInformation(token.as_raw_handle(), class, buffer.as_mut_ptr().cast(), needed, &raw mut needed) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

/// 以 0 结尾的 UTF-16，给 Win32 函数用。中间有 0 时报错，免得被截成另一个路径。
///
/// # Errors
///
/// `text` 中间有空字符。
pub fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    terminated(text.encode_wide().collect())
}

/// 给一段 UTF-16 加上结尾的 0。
///
/// # Errors
///
/// 中间已经有空字符。
pub fn terminated(mut wide: Vec<u16>) -> io::Result<Vec<u16>> {
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "路径中有空字符"));
    }
    wide.push(0);
    Ok(wide)
}

/// 系统分配、要由调用者用 LocalFree 释放的内存。
#[derive(Debug)]
pub struct Local(pub *mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: 指针来自系统的 LocalAlloc（或者是空指针，LocalFree 不做什么），只释放这一次。
        unsafe { LocalFree(self.0) };
    }
}

/// SID 写成 `S-1-5-…`。
///
/// # Errors
///
/// 系统说 `sid` 不是一个有效的 SID。
///
/// # Safety
///
/// `sid` 要指向一段这时还能读的内存，里面是系统给出的 SID。
pub unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = ptr::null_mut();
    // SAFETY: 调用方保证 `sid` 指向一个 SID，系统会再检查它；成功时系统分配一段以 0 结尾的字符串，地址写进 `text`。
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    let mut len = 0;
    // SAFETY: `text` 以 0 结尾，0 之前的每个字符都能读。
    while unsafe { text.add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: 同上，前 `len` 个字符都能读，`_free` 到函数结束才释放。
    Ok(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pipe_nobody_serves_is_not_running_and_one_of_this_account_is_trusted_off_the_system_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::of(dir.path());
        assert!(endpoint.path().to_string_lossy().starts_with(r"\\.\pipe\i3t-"), "{}", endpoint.path().display());
        assert!(matches!(connect(&endpoint).await, Err(ConnectError::NotRunning)));
        // 没有明确写属主的管道，属主是建它的账户（提权的管理员建的是 Administrators）：两种都算数。
        let server = tokio::net::windows::named_pipe::ServerOptions::new().first_pipe_instance(true).create(endpoint.path()).unwrap();
        let client = connect(&endpoint).await.expect("连得上自己的管道");
        server.connect().await.unwrap();
        drop((client, server));
        assert!(matches!(connect(&endpoint).await, Err(ConnectError::NotRunning)), "关掉之后就没有了");
        assert!(current_user().unwrap().starts_with("S-1-"));
    }
}
