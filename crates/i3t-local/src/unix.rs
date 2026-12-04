//! Unix 上的本机 RPC：Unix 域套接字。这里是两端都要用的部分；监听那一侧在 `i3t-agent` 里。
//!
//! - 系统服务的套接字在 `/run/i3t`（Linux）或者 `/var/run/i3t`（其它系统），别的状态目录的放在状态目录里。
//! - 客户端连上之后先看对面的 uid（Linux 是 `SO_PEERCRED`，macOS 是 `getpeereid`）：要是 root、状态目录的属主，
//!   或者（不是系统服务的端点时）自己，否则就是别人冒充的，不发任何东西。

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use tokio::net::UnixStream;

use crate::client::ConnectError;
use crate::endpoint::Endpoint;

/// 套接字文件的名字。
const SOCKET: &str = "local.sock";

/// 系统服务的套接字所在的目录。
const SYSTEM_RUN_DIR: &str = if cfg!(target_os = "linux") { "/run/i3t" } else { "/var/run/i3t" };

/// 套接字路径最多这么多字节（`sockaddr_un` 的 `sun_path`，含结尾的 0）。
pub const SUN_PATH: usize = if cfg!(any(target_os = "linux", target_os = "android")) { 108 } else { 104 };

pub type Stream = UnixStream;

pub(crate) fn endpoint_path(state_dir: &Path, system: bool) -> PathBuf {
    if system { Path::new(SYSTEM_RUN_DIR).join(SOCKET) } else { state_dir.join(SOCKET) }
}

/// 这个路径放不进 `sockaddr_un`：Core 绑不上，客户端也连不上。
#[must_use]
pub fn too_long(path: &Path) -> bool {
    path.as_os_str().len() >= SUN_PATH
}

/// 对端的 uid 和主组。
///
/// # Errors
///
/// 系统取不到（连接已经断开）。
pub fn peer(stream: &Stream) -> io::Result<(u32, u32)> {
    let cred = stream.peer_cred()?;
    Ok((cred.uid(), cred.gid()))
}

/// 这个进程的有效 uid。
#[must_use]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid 不会失败，不碰内存。
    unsafe { libc::geteuid() }
}

/// 连上 `endpoint`，确认对面是 Core：root、状态目录的属主，或者（不是系统服务的端点时）自己。系统服务的 Core 是服务
/// 账户或者 root，就是状态目录的属主；普通用户自己开的不算，和 Windows 一样。
pub(crate) async fn connect(endpoint: &Endpoint) -> Result<Stream, ConnectError> {
    if too_long(endpoint.path()) {
        // Core 也绑不上这样的路径（它会记一条错误）：当作没有在运行。
        return Err(ConnectError::NotRunning);
    }
    let stream = match UnixStream::connect(endpoint.path()).await {
        Ok(stream) => stream,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            return Err(ConnectError::NotRunning);
        }
        Err(error) => return Err(ConnectError::Io(error)),
    };
    let (uid, _) = peer(&stream).map_err(ConnectError::Io)?;
    let owner = fs::symlink_metadata(endpoint.state_dir()).ok().map(|meta| meta.uid());
    let mine = !endpoint.is_system() && uid == effective_uid();
    if uid != 0 && !mine && owner != Some(uid) {
        return Err(ConnectError::Impostor(format!("uid {uid}")));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_listening_socket_of_this_account_is_the_core_and_anything_else_is_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::of(dir.path());
        assert!(matches!(connect(&endpoint).await, Err(ConnectError::NotRunning)), "没有套接字文件");
        let listener = tokio::net::UnixListener::bind(endpoint.path()).unwrap();
        let client = connect(&endpoint).await.expect("自己连自己");
        let (server, _) = listener.accept().await.unwrap();
        assert_eq!(peer(&server).unwrap().0, effective_uid());
        assert_eq!(peer(&client).unwrap().0, effective_uid());
        drop(listener);
        assert!(matches!(connect(&endpoint).await, Err(ConnectError::NotRunning)), "残留的文件当作没有在运行");

        let long = dir.path().join("x".repeat(SUN_PATH));
        std::fs::create_dir(&long).unwrap();
        assert!(too_long(Endpoint::of(&long).path()));
        assert!(matches!(connect(&Endpoint::of(&long)).await, Err(ConnectError::NotRunning)));
    }
}
