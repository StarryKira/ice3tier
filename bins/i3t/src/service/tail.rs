//! `i3t service logs` 在 macOS 和 Windows 上：服务的日志是一个文件（launchd 替它收的标准输出、Windows 服务自己写的
//! `i3t.log`），没有 journald。先输出最后几行；要接着看时隔一会儿看一次文件长了没有。
//!
//! 日志文件满了会被换掉（newsyslog 改名换新、Windows 的服务改名或者复制之后清空）：文件变得比读到的地方短时，
//! 或者（Unix 上）路径指向的已经不是开着的那个文件时，从新文件的开头接着读。
//!
//! 输出被关掉（`| head`）不算出错。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// 接着看时多久看一次。
const POLL: Duration = Duration::from_millis(500);
/// 往回找行时一次读这么多。
const CHUNK: u64 = 64 * 1024;

/// 把 `path` 的最后 `lines` 行写到 `out`；`follow` 时接着写新的，直到出错或者输出被关掉。
pub(crate) fn tail(path: &Path, lines: usize, follow: bool, out: &mut impl Write) -> io::Result<()> {
    match follow_file(path, lines, follow, out) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        done => done,
    }
}

fn follow_file(path: &Path, lines: usize, follow: bool, out: &mut impl Write) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut read = last_lines(&mut file, lines)?;
    read += io::copy(&mut file, out)?;
    out.flush()?;
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(POLL);
        let Ok(now) = std::fs::metadata(path) else { continue };
        if now.len() < read || replaced(&file, &now) {
            // 换了一个新文件，或者被清空了。旧文件里还没读到的先读完。
            io::copy(&mut file, out)?;
            let Ok(new) = File::open(path) else { continue };
            file = new;
            read = 0;
        }
        let copied = io::copy(&mut file, out)?;
        if copied > 0 {
            read += copied;
            out.flush()?;
        }
    }
}

/// 路径 `path`（元数据 `now`）指向的已经不是开着的 `file`：改了名、换了新的。
#[cfg(unix)]
fn replaced(file: &File, now: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|open| (open.dev(), open.ino()) != (now.dev(), now.ino()))
}

/// Windows 上稳定版的标准库给不出文件的编号：只看长短。日志满了才换，新文件从空的开始，比读到的地方短。
#[cfg(not(unix))]
fn replaced(_file: &File, _now: &std::fs::Metadata) -> bool {
    false
}

/// 把 `file` 移到最后 `lines` 行开头的地方，返回那个位置。最后一行没有换行符也算一行。
fn last_lines(file: &mut File, lines: usize) -> io::Result<u64> {
    let len = file.seek(SeekFrom::End(0))?;
    if lines == 0 {
        return Ok(len);
    }
    let mut end = len;
    let mut seen = 0;
    let mut buffer = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        buffer.resize(usize::try_from(end - start).unwrap_or(0), 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer)?;
        for (index, byte) in buffer.iter().enumerate().rev() {
            let at = start + index as u64;
            // 文件末尾的换行符不算：它结束的是最后一行。
            if *byte == b'\n' && at + 1 != len {
                seen += 1;
                if seen == lines {
                    file.seek(SeekFrom::Start(at + 1))?;
                    return Ok(at + 1);
                }
            }
        }
        end = start;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tail_of(text: &str, lines: usize) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i3t.log");
        std::fs::write(&path, text).unwrap();
        let mut out = Vec::new();
        tail(&path, lines, false, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_last_lines_are_shown() {
        assert_eq!(tail_of("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(tail_of("a\nb\nc", 2), "b\nc", "最后一行没有换行符");
        assert_eq!(tail_of("a\nb\nc\n", 10), "a\nb\nc\n");
        assert_eq!(tail_of("a\nb\nc\n", 0), "");
        assert_eq!(tail_of("", 5), "");
        assert_eq!(tail_of("\n\n\n", 2), "\n\n");
        let long: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
        assert_eq!(tail_of(&long, 3), "line 19997\nline 19998\nline 19999\n", "跨过好几块往回找");
    }

    /// 写到一半被关掉的输出。
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_output_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i3t.log");
        std::fs::write(&path, "a\nb\n").unwrap();
        tail(&path, 10, true, &mut Closed).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_log_replaced_by_a_longer_one_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i3t.log");
        std::fs::write(&path, "old\n").unwrap();
        let file = File::open(&path).unwrap();
        assert!(!replaced(&file, &std::fs::metadata(&path).unwrap()));
        std::fs::rename(&path, dir.path().join("i3t.log.0")).unwrap();
        std::fs::write(&path, "a much longer new file\n").unwrap();
        assert!(replaced(&file, &std::fs::metadata(&path).unwrap()), "新文件比读到的地方长也认得出");
    }
}
