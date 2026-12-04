//! 本机 RPC 的帧：4 字节大端长度（不含它自己），后面是 UTF-8 的 JSON 对象。和节点与 controller 之间的一样，
//! 只是两个方向的上限不同（[`MAX_REQUEST_LEN`](i3t_model::local::MAX_REQUEST_LEN)、
//! [`MAX_RESPONSE_LEN`](i3t_model::local::MAX_RESPONSE_LEN)），所以单独写，不用 `control` 里那一份。
//!
//! Core 和客户端用的是同一份。

use std::io;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 读一帧的内容，不解析。对端在两帧之间关闭连接时返回 `None`。
///
/// # Errors
///
/// 读失败，长度只读到一半就断了，或者对端说的长度超过 `limit`（这时不读内容，调用方应当断开）。
pub async fn read<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; size_of::<u32>()];
    // 一个字节也没有读到才是在两帧之间关的；读到一部分就断了是帧不完整。
    let first = reader.read(&mut header).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[first..]).await?;
    let len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| too_long(usize::MAX, limit))?;
    if len > limit {
        return Err(too_long(len, limit));
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

fn too_long(len: usize, limit: usize) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("对端说这一帧有 {len} 字节，超过上限 {limit}"))
}

/// 一条消息写成一整帧（带长度）。
///
/// # Errors
///
/// 序列化失败，或者超过 `limit`。
pub fn encode<T: Serialize + ?Sized>(message: &T, limit: usize) -> io::Result<Vec<u8>> {
    let mut frame = vec![0; size_of::<u32>()];
    serde_json::to_writer(&mut frame, message).map_err(io::Error::other)?;
    let len = frame.len() - size_of::<u32>();
    if len > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("这一帧有 {len} 字节，超过上限 {limit}")));
    }
    let len = u32::try_from(len).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "帧太长"))?;
    frame[..size_of::<u32>()].copy_from_slice(&len.to_be_bytes());
    Ok(frame)
}

/// 写一整帧（[`encode`] 的结果）。
///
/// # Errors
///
/// 写失败。
pub async fn write<W: AsyncWrite + Unpin>(writer: &mut W, frame: &[u8]) -> io::Result<()> {
    writer.write_all(frame).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_frame_reads_back_and_an_oversized_one_is_refused_unread() {
        let frame = encode(&serde_json::json!({"type": "hello"}), 64).unwrap();
        assert_eq!(&frame[..4], &16u32.to_be_bytes());
        let mut input: &[u8] = &frame;
        assert_eq!(read(&mut input, 64).await.unwrap().unwrap(), br#"{"type":"hello"}"#);
        assert_eq!(read(&mut input, 64).await.unwrap(), None, "两帧之间关闭");

        let mut input: &[u8] = &frame;
        assert_eq!(read(&mut input, 15).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(input.len(), frame.len() - 4, "超长时不读内容");
        assert!(encode(&serde_json::json!({"type": "hello"}), 15).is_err());

        let mut cut: &[u8] = &frame[..10];
        assert_eq!(read(&mut cut, 64).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof, "一帧读到一半断开");
    }
}
