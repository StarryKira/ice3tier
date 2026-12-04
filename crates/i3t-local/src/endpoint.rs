//! 本机 RPC 的端点在哪里。Core 和客户端按同一个规则从状态目录推出来：`i3t --state-dir X status` 问的就是 X 那个节点。
//!
//! | 情况 | Linux | macOS | Windows |
//! |---|---|---|---|
//! | 系统服务（状态目录是 [`system_state_dir`]） | `/run/i3t/local.sock` | `/var/run/i3t/local.sock` | `\\.\pipe\i3t` |
//! | 其它状态目录 | `<状态目录>/local.sock` | `<状态目录>/local.sock` | `\\.\pipe\i3t-<状态目录路径的 SHA-256 前 16 个十六进制字符>` |
//!
//! 其它状态目录下的套接字放在状态目录里：它只有属主能进，所以只有运行节点的那个用户（和 root）连得上。

use std::fmt;
use std::path::{Path, PathBuf};

use crate::platform;

/// 装成系统服务时的状态目录：Unix 上是 `/var/lib/i3t`，Windows 上是 `%ProgramData%\i3t`。安装脚本建它。
#[must_use]
pub fn system_state_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("ProgramData").filter(|value| !value.is_empty()).map(|base| PathBuf::from(base).join("i3t"))
    } else {
        Some(PathBuf::from("/var/lib/i3t"))
    }
}

/// 一个节点的本机 RPC 端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Unix 上是套接字文件，Windows 上是管道名。
    path: PathBuf,
    /// 状态目录的绝对路径。
    state_dir: PathBuf,
    /// 状态目录是系统服务的那一个。
    system: bool,
}

impl Endpoint {
    /// 状态目录 `state_dir` 里的节点的端点。
    #[must_use]
    pub fn of(state_dir: &Path) -> Self {
        let absolute = std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        let system = system_state_dir().is_some_and(|system| same_dir(&system, &absolute));
        Self { path: platform::endpoint_path(&absolute, system), state_dir: absolute, system }
    }

    /// Unix 上是套接字文件，Windows 上是管道名。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 状态目录的绝对路径。
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// 状态目录是系统服务的那一个（[`system_state_dir`]）。
    #[must_use]
    pub fn is_system(&self) -> bool {
        self.system
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.path.display().fmt(f)
    }
}

/// 两个路径是不是同一个目录：能解析链接时按解析后的比，否则按绝对路径比（Windows 上不分大小写）。
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => match (std::path::absolute(a), std::path::absolute(b)) {
            (Ok(a), Ok(b)) if cfg!(windows) => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        },
    }
}

/// Windows 上解析出来的路径带着 `\\?\`（`\\?\UNC\` 是网络路径）：去掉它，和解析不了时的写法一样。
fn without_verbatim(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
}

/// Windows 上其它状态目录的管道名：`i3t-` 加上状态目录路径的 SHA-256 的前 16 个十六进制字符。
/// 路径先解析链接（能解析的话，去掉解析出来的 `\\?\`），再转成小写：Windows 的路径不分大小写。Core 和解析不了这个
/// 目录的客户端（比如进不去的普通用户）算出来的是同一个。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn pipe_suffix(state_dir: &Path) -> String {
    let resolved = state_dir.canonicalize().map_or_else(|_| state_dir.to_string_lossy().into_owned(), |path| without_verbatim(&path));
    let text = resolved.to_lowercase();
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref()[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_dir_of_its_own_gets_an_endpoint_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::of(dir.path());
        assert!(!endpoint.system);
        assert!(endpoint.state_dir.is_absolute());
        if cfg!(unix) {
            assert_eq!(endpoint.path, endpoint.state_dir.join("local.sock"));
        }
        assert_eq!(Endpoint::of(dir.path()), endpoint, "两边推出来的一样");
        let other = tempfile::tempdir().unwrap();
        assert_ne!(Endpoint::of(other.path()).path, endpoint.path);
    }

    #[test]
    fn pipe_names_ignore_case_and_differ_per_directory() {
        let suffix = pipe_suffix(Path::new("/no/such/Dir"));
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(suffix, pipe_suffix(Path::new("/no/such/dir")));
        assert_ne!(suffix, pipe_suffix(Path::new("/no/such/other")));
    }

    #[test]
    fn a_resolved_windows_path_is_written_as_an_unresolved_one() {
        assert_eq!(without_verbatim(Path::new(r"\\?\C:\ProgramData\i3t")), r"C:\ProgramData\i3t");
        assert_eq!(without_verbatim(Path::new(r"\\?\UNC\server\share\i3t")), r"\\server\share\i3t");
        assert_eq!(without_verbatim(Path::new(r"C:\i3t")), r"C:\i3t");
    }
}
