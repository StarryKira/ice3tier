//! 以 root 身份往目录里放文件、建目录、换链接。
//!
//! 放文件先写同一目录里的临时文件、设好属主和权限，再改名换上：正在运行的程序（Core 自己）不受影响，也不会有
//! 写了一半的文件。目录可能属于别的账户：Linux 上节点的程序在服务账户 `i3t` 的状态目录里，那个账户能在里面放链接、
//! 换掉文件。所以这里只经目录的文件描述符做，不经路径：新建用 `O_CREAT | O_EXCL | O_NOFOLLOW`，换上用 `renameat`，
//! 都不跟随链接；已有的文件从不改属主和权限（它可能是指向别处的硬链接），要改就整个换掉。

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// 文件、目录的属主。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

pub(crate) const ROOT: Owner = Owner { uid: 0, gid: 0 };

/// 一个打开着的目录。
#[derive(Debug)]
pub(crate) struct Dir {
    fd: OwnedFd,
    path: PathBuf,
}

fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name.contains('/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{name:?} 不是目录里的一个名字")));
    }
    CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{name:?} 里有 NUL")))
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "路径里有 NUL"))
}

/// 系统调用的返回值：-1 是出错。
fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

/// 打开一个目录，最后一级不能是符号链接。
fn open_dir(at: libc::c_int, name: &CString) -> io::Result<OwnedFd> {
    // SAFETY: `name` 以 0 结尾；`at` 是打开着的目录或者 AT_FDCWD。
    let fd = check(unsafe { libc::openat(at, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) })?;
    // SAFETY: `fd` 是刚打开的，只归这里。
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// 设属主和权限，经文件描述符。
fn own(fd: &OwnedFd, owner: Owner, mode: u32) -> io::Result<()> {
    // SAFETY: `fd` 打开着。
    check(unsafe { libc::fchown(fd.as_raw_fd(), owner.uid, owner.gid) })?;
    let mode = libc::mode_t::try_from(mode & 0o7777).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: 同上。
    check(unsafe { libc::fchmod(fd.as_raw_fd(), mode) })?;
    Ok(())
}

impl Dir {
    /// 系统的目录（`/etc/systemd/system`、`/usr/local/bin`）：有就打开，不改它的属主和权限（别的软件也用它）；
    /// 没有就按默认的权限建出来。它本身不能是符号链接。
    pub(crate) fn ensure(path: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(path).map_err(|error| at(path, &error))?;
        let fd = open_dir(libc::AT_FDCWD, &c_path(path)?).map_err(|error| at(path, &error))?;
        Ok(Self { fd, path: path.to_path_buf() })
    }

    /// 建出（或者确认）这个程序自己的目录 `path`，属主、权限按给的设。它的上一级要是只有 root 能改的（`/var/lib`、`/usr/local`）；
    /// 它本身不能是符号链接。
    pub(crate) fn create(path: &Path, owner: Owner, mode: u32) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let name = c_path(path)?;
        // SAFETY: `name` 以 0 结尾。
        match check(unsafe { libc::mkdir(name.as_ptr(), 0o700) }) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(at(path, &error)),
        }
        let fd = open_dir(libc::AT_FDCWD, &name).map_err(|error| at(path, &error))?;
        own(&fd, owner, mode).map_err(|error| at(path, &error))?;
        Ok(Self { fd, path: path.to_path_buf() })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// 目录里的子目录 `name`：没有就建，属主、权限按给的设。它本身不能是符号链接。
    pub(crate) fn subdir(&self, name: &str, owner: Owner, mode: u32) -> io::Result<Self> {
        let path = self.path.join(name);
        let c = c_name(name)?;
        // SAFETY: `c` 以 0 结尾，`self.fd` 打开着。
        match check(unsafe { libc::mkdirat(self.fd.as_raw_fd(), c.as_ptr(), 0o700) }) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(at(&path, &error)),
        }
        let fd = open_dir(self.fd.as_raw_fd(), &c).map_err(|error| at(&path, &error))?;
        own(&fd, owner, mode).map_err(|error| at(&path, &error))?;
        Ok(Self { fd, path })
    }

    /// 打开目录里的一个普通文件读，不跟随链接。没有这个名字是 `None`。
    fn open_file(&self, name: &str) -> io::Result<Option<File>> {
        let c = c_name(name)?;
        // SAFETY: `c` 以 0 结尾，`self.fd` 打开着。O_NONBLOCK：名字要是一个管道，打开时不等。
        let fd = unsafe {
            libc::openat(self.fd.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        match check(fd) {
            // SAFETY: `fd` 是刚打开的，只归这里。
            Ok(fd) => Ok(Some(unsafe { File::from_raw_fd(fd) })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            // 是个符号链接：当作不一样的内容，换掉它。
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 目录里的 `name` 是不是正好是这些内容、这个属主和权限的普通文件。
    fn holds(&self, name: &str, bytes: &[u8], owner: Owner, mode: u32) -> io::Result<bool> {
        let Some(file) = self.open_file(name)? else { return Ok(false) };
        let meta = file.metadata()?;
        let same_kind = meta.is_file() && meta.uid() == owner.uid && meta.gid() == owner.gid && meta.permissions().mode() & 0o7777 == mode;
        if !same_kind || meta.len() != bytes.len() as u64 {
            return Ok(false);
        }
        let mut existing = Vec::with_capacity(bytes.len());
        file.take(bytes.len() as u64 + 1).read_to_end(&mut existing)?;
        Ok(existing == bytes)
    }

    /// 让目录里的 `name` 成为内容是 `bytes`、属主和权限如给的普通文件。已经是了就不动，返回 `false`。
    pub(crate) fn put(&self, name: &str, bytes: &[u8], owner: Owner, mode: u32) -> io::Result<bool> {
        let path = self.path.join(name);
        if self.holds(name, bytes, owner, mode).map_err(|error| at(&path, &error))? {
            return Ok(false);
        }
        self.replace(name, |temporary| {
            // SAFETY: `temporary` 以 0 结尾，`self.fd` 打开着。O_EXCL | O_NOFOLLOW：只新建，不跟随放在这里的链接。
            let fd = check(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    temporary.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            })?;
            // SAFETY: `fd` 是刚打开的，只归这里。
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut file = File::from(fd.try_clone()?);
            file.write_all(bytes)?;
            own(&fd, owner, mode)?;
            file.sync_all()
        })
        .map_err(|error| at(&path, &error))?;
        Ok(true)
    }

    /// 让目录里的 `name` 成为指向 `to` 的符号链接。已经是了就不动，返回 `false`。
    pub(crate) fn link(&self, name: &str, to: &Path) -> io::Result<bool> {
        let path = self.path.join(name);
        if std::fs::read_link(&path).is_ok_and(|current| current == to) {
            return Ok(false);
        }
        let target = c_path(to)?;
        self.replace(name, |temporary| {
            // SAFETY: 两个字符串都以 0 结尾，`self.fd` 打开着。
            check(unsafe { libc::symlinkat(target.as_ptr(), self.fd.as_raw_fd(), temporary.as_ptr()) }).map(drop)
        })
        .map_err(|error| at(&path, &error))?;
        Ok(true)
    }

    /// 在临时的名字上做出新的一项（`make`），再改名换掉 `name`。做不成时删掉临时的那一项。
    fn replace(&self, name: &str, make: impl FnOnce(&CString) -> io::Result<()>) -> io::Result<()> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let temporary = c_name(&format!(".{name}.install.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))?;
        let target = c_name(name)?;
        let made = make(&temporary).and_then(|()| {
            // SAFETY: 两个名字都以 0 结尾，`self.fd` 打开着。
            check(unsafe { libc::renameat(self.fd.as_raw_fd(), temporary.as_ptr(), self.fd.as_raw_fd(), target.as_ptr()) }).map(drop)
        });
        if made.is_err() {
            // SAFETY: `temporary` 以 0 结尾，`self.fd` 打开着。没有建出来时删不了，不要紧。
            unsafe { libc::unlinkat(self.fd.as_raw_fd(), temporary.as_ptr(), 0) };
        }
        made
    }

    /// 删掉目录里的一项（文件或者链接，不是目录）。本来就没有不算错；有过、删掉了是 `true`。
    pub(crate) fn remove(&self, name: &str) -> io::Result<bool> {
        let c = c_name(name)?;
        // SAFETY: `c` 以 0 结尾，`self.fd` 打开着。
        match check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), 0) }) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(at(&self.path.join(name), &error)),
        }
    }
}

/// 打开一个已有的目录，不建、不改。没有是 `None`。
pub(crate) fn existing(path: &Path) -> io::Result<Option<Dir>> {
    match open_dir(libc::AT_FDCWD, &c_path(path)?) {
        Ok(fd) => Ok(Some(Dir { fd, path: path.to_path_buf() })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(at(path, &error)),
    }
}

/// 出错的地方写进错误里。
fn at(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// 这个进程是不是 root。
pub(crate) fn is_root() -> bool {
    // SAFETY: 只读进程自己的身份。
    unsafe { libc::geteuid() == 0 }
}

/// 账户 `name` 的 uid 和主组。没有这个账户是 `None`。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn account(name: &str) -> io::Result<Option<Owner>> {
    let name = CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "账户名里有 NUL"))?;
    let mut size = 1024;
    loop {
        let mut buffer = vec![0 as libc::c_char; size];
        // SAFETY: passwd 是普通的 C 结构体，全零是合法的值；系统只往里面和 `buffer` 里写。
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `name` 以 0 结尾；`entry`、`buffer`、`result` 都可写，`buffer.len()` 是它的真实长度。
        let code = unsafe { libc::getpwnam_r(name.as_ptr(), &raw mut entry, buffer.as_mut_ptr(), buffer.len(), &raw mut result) };
        match code {
            0 => return Ok((!result.is_null()).then_some(Owner { uid: entry.pw_uid, gid: entry.pw_gid })),
            libc::ERANGE if size < 1 << 20 => size *= 4,
            libc::ENOENT | libc::ESRCH | libc::EBADF | libc::EPERM => return Ok(None),
            code => return Err(io::Error::from_raw_os_error(code)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Owner {
        // SAFETY: 只读进程自己的身份。
        unsafe { Owner { uid: libc::geteuid(), gid: libc::getegid() } }
    }

    #[test]
    fn a_file_is_put_in_place_once_and_a_link_in_its_place_is_replaced_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::create(&root.path().join("bin"), me(), 0o700).unwrap();
        assert!(dir.put("i3t", b"one", me(), 0o755).unwrap());
        assert!(!dir.put("i3t", b"one", me(), 0o755).unwrap(), "一样的内容不动");
        assert!(dir.put("i3t", b"two", me(), 0o755).unwrap());
        assert_eq!(std::fs::read(dir.path().join("i3t")).unwrap(), b"two");
        assert_eq!(std::fs::metadata(dir.path().join("i3t")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(dir.put("i3t", b"two", me(), 0o700).unwrap(), "权限不对也换");

        // 别人在这个名字上放了指向别处的链接：换掉链接本身，那边的文件不动。
        let elsewhere = root.path().join("elsewhere");
        std::fs::write(&elsewhere, b"keep").unwrap();
        std::fs::remove_file(dir.path().join("i3t")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.path().join("i3t")).unwrap();
        assert!(dir.put("i3t", b"three", me(), 0o755).unwrap());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"keep");
        assert!(!std::fs::symlink_metadata(dir.path().join("i3t")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(dir.path().join("i3t")).unwrap(), b"three");

        let leftovers: Vec<_> =
            std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).filter(|name| name != "i3t").collect();
        assert!(leftovers.is_empty(), "没有留下临时文件：{leftovers:?}");
    }

    #[test]
    fn a_directory_that_is_a_link_is_refused() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("bin")).unwrap();
        assert!(Dir::create(&root.path().join("bin"), me(), 0o700).is_err());
        let top = Dir::create(&root.path().join("top"), me(), 0o755).unwrap();
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("top/sub")).unwrap();
        assert!(top.subdir("sub", me(), 0o700).is_err());
        assert!(top.subdir("other", me(), 0o700).is_ok());
    }

    #[test]
    fn a_link_is_made_and_an_entry_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = Dir::create(root.path(), me(), 0o755).unwrap();
        std::fs::write(root.path().join("i3t"), b"#!/bin/sh\n").unwrap();
        assert!(dir.link("i3t", Path::new("/usr/local/libexec/i3t/i3t")).unwrap());
        assert!(!dir.link("i3t", Path::new("/usr/local/libexec/i3t/i3t")).unwrap());
        assert_eq!(std::fs::read_link(root.path().join("i3t")).unwrap(), Path::new("/usr/local/libexec/i3t/i3t"));
        assert!(dir.remove("i3t").unwrap());
        assert!(!dir.remove("i3t").unwrap());
        assert!(existing(&root.path().join("missing")).unwrap().is_none());
        assert!(account("root").unwrap().is_some_and(|root| root.uid == 0));
        assert!(account("no-such-account-i3t").unwrap().is_none());
    }
}
