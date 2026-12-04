//! 老的节点程序的状态接口：没有本机 RPC 的版本只有它。
//!
//! 老的节点启动时在回环地址上开一个端口，把地址和每次启动生成的令牌写进状态目录的 `local.json`，只答 `GET /status`
//! 和 `GET /ping`。新的 `i3t status`、`routes`、`ping` 在本机 RPC 上没有人在听时退回来问它：换了程序、节点还没有重启
//! 的那一段时间里照样看得到状态。只读，而且只有读得了状态目录的账户（root、运行节点的账户）问得到，和以前一样。
//!
//! 老的接口再保留两个小版本，到时候这个模块一起删掉。

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use i3t_model::local::{LiveStatus, PingReport};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `local.json` 的名字。
const RECORD: &str = "local.json";
/// 应答最长这么多字节。
const MAX_RESPONSE: u64 = 16 * 1024 * 1024;
/// 问状态最多等这么久；`ping` 要量几个往返，多等一些。
const STATUS_WAIT: Duration = Duration::from_secs(10);
const PING_WAIT: Duration = Duration::from_secs(15);

/// 老的节点留下的记录：接口在哪里，问它要带的令牌。
#[derive(Deserialize)]
struct Record {
    addr: SocketAddr,
    token: String,
}

/// 读记录。没有这个文件、读不了（没有权限）、是链接、内容不对，或者地址不是回环地址时都是 `None`：当作没有老的节点。
fn record(state_dir: &Path) -> Option<Record> {
    let path = state_dir.join(RECORD);
    if !std::fs::symlink_metadata(&path).ok()?.file_type().is_file() {
        return None;
    }
    let text = std::fs::read(&path).ok()?;
    let record: Record = serde_json::from_slice(&text).ok()?;
    // 令牌原样写进请求头：只认看得见的 ASCII 字符，换行之类的写不进去。
    let token_ok = !record.token.is_empty() && record.token.bytes().all(|byte| byte.is_ascii_graphic());
    // 令牌只发给本机：记录里写着别的地址就不用它。
    (record.addr.ip().is_loopback() && token_ok).then_some(record)
}

/// 经老的接口问状态。没有老的节点在运行时是 `None`。
pub(crate) async fn status(state_dir: &Path) -> anyhow::Result<Option<LiveStatus>> {
    ask(state_dir, "/status", STATUS_WAIT).await
}

/// 经老的接口量往返。`peer` 已经查过只有名字和地址里用得到的字符，不用转义。
pub(crate) async fn ping(state_dir: &Path, peer: &str, count: u32) -> anyhow::Result<Option<PingReport>> {
    ask(state_dir, &format!("/ping?peer={peer}&count={count}"), PING_WAIT).await
}

async fn ask<T: DeserializeOwned>(state_dir: &Path, path: &str, wait: Duration) -> anyhow::Result<Option<T>> {
    let Some(record) = record(state_dir) else { return Ok(None) };
    let body = match tokio::time::timeout(wait, get(&record, path)).await {
        Ok(Ok(body)) => body,
        // 记录还在、端口上已经没有人了：节点被杀掉时没来得及删记录。
        Ok(Err(error)) if refused(&error) => return Ok(None),
        Ok(Err(error)) => return Err(error),
        Err(_) => bail!(crate::texts::texts().core.timeout),
    };
    serde_json::from_str(&body).map(Some).context(crate::texts::texts().core.unreadable)
}

fn refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<io::Error>().is_some_and(|io| io.kind() == io::ErrorKind::ConnectionRefused))
}

/// 发一个带令牌的 `GET`，返回应答体。
async fn get(record: &Record, path: &str) -> anyhow::Result<String> {
    let addr = record.addr;
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", record.token);
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    stream.take(MAX_RESPONSE).read_to_end(&mut response).await?;
    let text = String::from_utf8(response).context(crate::texts::texts().core.unreadable)?;
    let (head, body) = text.split_once("\r\n\r\n").context(crate::texts::texts().core.unreadable)?;
    let status = head.split(' ').nth(1).and_then(|code| code.parse::<u16>().ok());
    ensure!(head.starts_with("HTTP/1.") && status == Some(200), "{}", body.trim());
    Ok(body.to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    /// 一个只答一次的假的老接口：收到的请求头原样返回给测试。
    async fn old_node(dir: &Path, token: &str, answer: &'static str) -> tokio::task::JoinHandle<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        std::fs::write(dir.join(RECORD), format!(r#"{{"addr":"{addr}","token":"{token}"}}"#)).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 1024];
            let read = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..read]).into_owned()
        })
    }

    #[tokio::test]
    async fn an_old_node_is_asked_with_its_token_and_nothing_else_counts_as_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(status(dir.path()).await.unwrap().is_none(), "没有记录");

        let body = r#"{"version":"0.1.30"}"#;
        let answer: &'static str = Box::leak(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_boxed_str());
        let served = old_node(dir.path(), "s3cret", answer).await;
        let live = status(dir.path()).await.unwrap().unwrap();
        assert_eq!(live.version, "0.1.30");
        let request = served.await.unwrap();
        assert!(request.starts_with("GET /status HTTP/1.1\r\n") && request.contains("Authorization: Bearer s3cret\r\n"), "{request}");
        // 那个端口上现在没有人了：被杀掉的节点留下的记录。
        assert!(status(dir.path()).await.unwrap().is_none());

        let served = old_node(dir.path(), "s3cret", "HTTP/1.1 401 Unauthorized\r\n\r\nno token").await;
        let error = ping(dir.path(), "nas", 2).await.unwrap_err();
        assert!(error.to_string().contains("no token"), "{error:#}");
        assert!(served.await.unwrap().starts_with("GET /ping?peer=nas&count=2 "));

        std::fs::write(dir.path().join(RECORD), r#"{"addr":"192.0.2.1:80","token":"t"}"#).unwrap();
        assert!(status(dir.path()).await.unwrap().is_none(), "令牌不发给别的机器");
        std::fs::write(dir.path().join(RECORD), "not json").unwrap();
        assert!(status(dir.path()).await.unwrap().is_none());
    }
}
