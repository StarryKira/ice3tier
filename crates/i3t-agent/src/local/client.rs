//! 本机 RPC 的客户端（命令行一侧）：连上、确认对面是 Core、握手、一问一答。
//!
//! 命令行一次只问一件事，所以这里按顺序做：发一个 `call`，读到同一个 `id` 的 `result` 或 `error` 为止，
//! 中间别的消息（推送、不认识的消息）跳过。GUI 用自己的客户端，只依赖 `i3t-model`。

use std::io;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use i3t_model::local::{API, ByeReason, Call, ErrorCode, Hello, MAX_REQUEST_LEN, MAX_RESPONSE_LEN, ToClient, ToCore, Welcome};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

use super::endpoint::Endpoint;
use super::{frame, platform};
use crate::texts::{Texts, texts};

/// 连上加握手最多等这么久。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// 连不上端点的原因。
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// 没有节点在听：端点不存在，或者是被杀掉的 Core 留下的。
    NotRunning,
    /// 连不上，比如没有权限进状态目录。
    Io(io::Error),
    /// 对面不是 Core：属主不对（写的是对面是谁）。什么也没有发给它。
    Impostor(String),
}

/// 打开一条连接的结果里，调用方要分开处理的几种。
#[derive(Debug)]
pub(crate) enum OpenError {
    /// 没有节点在听。
    NotRunning,
    /// 连不上（系统的错误）。
    Unreachable(io::Error),
    /// 别的：对面不是 Core、握手被拒、接口版本不兼容、读写出错。说明已经按当前语言写好。
    Failed(anyhow::Error),
}

/// 握手之后的一条连接。
pub(crate) struct Client<S> {
    stream: S,
    next_id: u64,
    welcome: Welcome,
    t: &'static Texts,
}

impl Client<platform::Stream> {
    /// 连上 `endpoint` 的 Core 并握手。
    pub(crate) async fn open(endpoint: &Endpoint) -> Result<Self, OpenError> {
        let t = texts();
        let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, platform::connect(endpoint)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(ConnectError::NotRunning)) => return Err(OpenError::NotRunning),
            Ok(Err(ConnectError::Io(error))) => return Err(OpenError::Unreachable(error)),
            Ok(Err(ConnectError::Impostor(who))) => {
                return Err(OpenError::Failed(anyhow!((t.rpc.impostor)(&endpoint.to_string(), &who))));
            }
            Err(_) => return Err(OpenError::Failed(anyhow!(t.rpc.timeout))),
        };
        Self::handshake(stream).await.map_err(OpenError::Failed)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    /// 在已经确认过对面的连接上握手。
    pub(crate) async fn handshake(mut stream: S) -> anyhow::Result<Self> {
        let t = texts();
        let hello = ToCore::Hello(Hello {
            api: API,
            client: format!("i3t/{}", env!("CARGO_PKG_VERSION")),
            lang: Some(i3t_lang::current().code().to_owned()),
        });
        let greet = async {
            frame::write(&mut stream, &frame::encode(&hello, MAX_REQUEST_LEN)?).await?;
            loop {
                let Some(bytes) = frame::read(&mut stream, MAX_RESPONSE_LEN).await? else { bail!(t.rpc.closed) };
                match serde_json::from_slice::<ToClient>(&bytes) {
                    Ok(ToClient::Welcome(welcome)) => return Ok(welcome),
                    Ok(ToClient::Refused(refused))
                        if refused.code == ErrorCode::ApiMismatch && refused.api.is_some_and(|api| api < API) =>
                    {
                        bail!((t.rpc.core_older)(refused.api.unwrap_or_default()))
                    }
                    Ok(ToClient::Refused(refused)) => bail!((t.rpc.refused)(&refused.message)),
                    // 推送、不认识的消息、读不懂的帧：跳过。
                    Ok(_) | Err(_) => {}
                }
            }
        };
        let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, greet).await.map_err(|_| anyhow!(t.rpc.timeout))??;
        if welcome.api != API {
            bail!((t.rpc.core_newer)(welcome.api));
        }
        Ok(Self { stream, next_id: 1, welcome, t })
    }

    /// 握手时 Core 说的。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// 调一个方法，最多等 `wait`。
    pub(crate) async fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value, wait: Duration) -> anyhow::Result<T> {
        let t = self.t;
        let id = self.next_id;
        self.next_id += 1;
        let call = ToCore::Call(Call { id, method: method.to_owned(), params });
        let exchange = async {
            // 写不出去（Core 刚好告别、断开了）时照样往下读：先到的 `bye` 说得清是怎么回事。
            let written = frame::write(&mut self.stream, &frame::encode(&call, MAX_REQUEST_LEN)?).await;
            loop {
                let bytes = match frame::read(&mut self.stream, MAX_RESPONSE_LEN).await {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => bail!(t.rpc.closed),
                    Err(error) => return Err(written.err().unwrap_or(error).into()),
                };
                match serde_json::from_slice::<ToClient>(&bytes) {
                    Ok(ToClient::Result(answer)) if answer.id == id => {
                        return serde_json::from_value(answer.value).context(t.status_unreadable);
                    }
                    Ok(ToClient::Error(failure)) if failure.id.is_none_or(|got| got == id) => {
                        bail!((t.rpc.failed)(failure.code.spelling(), &failure.message))
                    }
                    Ok(ToClient::Bye(bye)) => bail!(if bye.reason == ByeReason::Restarting { t.rpc.restarting } else { t.rpc.stopping }),
                    Ok(_) | Err(_) => {}
                }
            }
        };
        tokio::time::timeout(wait, exchange).await.map_err(|_| anyhow!(t.rpc.timeout))?
    }
}
