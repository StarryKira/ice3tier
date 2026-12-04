//! Linux 和 macOS 都有的那一半：root 所有的命令行程序，和指向它的 `/usr/local/bin/i3t`。
//!
//! Core 的程序在状态目录里（`/var/lib/i3t/bin/i3t`），它自己更新自己；Linux 上它对服务账户可写。别的账户执行它，
//! 就等于给了服务账户一条在别的账户下执行代码的路，root 更不能执行它。所以命令行用另一份：root 所有、不自己更新的
//! `/usr/local/libexec/i3t/i3t`，`/usr/local/bin/i3t` 是指向它的链接。谁执行它都以自己的身份，经本机 RPC 请 Core 做事。

use std::path::Path;
use std::process::Command;

use i3t_agent::Version;
use i3t_cli::texts::texts;

use super::place::{self, Dir, Owner, ROOT};
use super::{Seed, say, version_of};

/// 程序文件的名字。
pub(super) const PROGRAM: &str = "i3t";
/// root 所有的那一份所在的目录。
pub(super) const ROOT_BIN_DIR: &str = "/usr/local/libexec/i3t";
/// 命令行：指向 root 所有的那一份。
const COMMAND_DIR: &str = "/usr/local/bin";

/// 把 `seed` 放成 `dir` 里的程序，属主是 `owner`。装着的那份（版本 `installed`）更新时不换。换了返回 `true`。
pub(super) fn place_program(dir: &Dir, seed: &Seed, installed: Option<&Version>, owner: Owner) -> anyhow::Result<bool> {
    let path = dir.path().join(PROGRAM);
    if !seed.replaces(&path, installed) {
        return Ok(false);
    }
    let changed = dir.put(PROGRAM, &seed.bytes, owner, 0o755)?;
    if changed {
        say(&(texts().service.placing)(&path.display().to_string()));
    }
    Ok(changed)
}

/// 放好 root 所有的那一份和指向它的 `/usr/local/bin/i3t`。
pub(super) fn place_command(seed: &Seed) -> anyhow::Result<()> {
    let dir = Dir::create(Path::new(ROOT_BIN_DIR), ROOT, 0o755)?;
    let program = dir.path().join(PROGRAM);
    // 这一份只有 root 写得了，执行它问版本没有危险。
    let installed = program.is_file().then(|| version_of(Command::new(&program))).flatten();
    place_program(&dir, seed, installed.as_ref(), ROOT)?;
    Dir::ensure(Path::new(COMMAND_DIR))?.link(PROGRAM, &program)?;
    Ok(())
}

/// 删掉 root 所有的那一份和 `/usr/local/bin/i3t`。
pub(super) fn remove_command() -> anyhow::Result<()> {
    if let Some(dir) = place::existing(Path::new(COMMAND_DIR))? {
        dir.remove(PROGRAM)?;
    }
    super::remove_tree(Path::new(ROOT_BIN_DIR))
}

/// 要 root。
pub(super) fn is_admin() -> bool {
    place::is_root()
}
