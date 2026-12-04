//! `i3t service logs` 在 macOS 和 Windows 上：服务的日志是一个文件（launchd 替它收的标准输出、Windows 服务自己写的
//! `i3t.log`），没有 journald。先输出最后几行；要接着看时隔一会儿看一次文件长了没有。
//!
//! 日志文件满了会被换掉（newsyslog 改名换新、Windows 的服务改名或者复制之后清空）：文件变得比读到的地方短时，
//! 从新文件的开头接着读。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// 接着看时多久看一次。
const POLL: Duration = Duration::from_millis(500);
/// 往回找行时一次读这么多。
const CHUNK: u64 = 64 * 1024;

/// 把 `path` 的最后 `lines` 行写到 `out`；`follow` 时接着写新的，直到出错（比如输出被关掉）。
pub(crate) fn tail(path: &Path, lines: usize, follow: bool, out: &mut impl Write) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut read = last_lines(&mut file, lines)?;
    read += io::copy(&mut file, out)?;
    out.flush()?;
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(POLL);
        let Ok(now) = std::fs::metadata(path).map(|meta| meta.len()) else { continue };
        if now < read {
            // 换了一个新文件，或者被清空了。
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
}
