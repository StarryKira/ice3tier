//! 本机 RPC 的客户端：连上、确认对面是 Core、握手、一问一答。
//!
//! 一条连接上按顺序做：发一个 `call`，读到同一个 `id` 的 `result` 或 `error` 为止，中间别的消息（推送、不认识的消息）
//! 跳过。命令行一次只问一两件事，这样就够了。
//!
//! 出的错按原因分开（[`OpenError`]、[`CallError`]），不带界面文字：命令行和桌面程序各自按自己的语言说给人听。
//! 它们的 `Display` 只给日志和测试看。

use std::io;
use std::time::Duration;

use i3t_model::local::{
    API, ByeReason, Call, ErrorCode, Failure, Hello, MAX_REQUEST_LEN, MAX_RESPONSE_LEN, Refused, ToClient, ToCore, Welcome,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::endpoint::Endpoint;
use crate::{Stream, frame, platform};

/// 连上加握手最多等这么久。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// 连不上端点的原因。
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// 没有节点在听：端点不存在，或者是被杀掉的 Core 留下的。
    #[error("没有节点在听")]
    NotRunning,
    /// 连不上，比如没有权限进状态目录。
    #[error("连不上本机接口：{0}")]
    Io(#[source] io::Error),
    /// 对面不是 Core：属主不对（写的是对面是谁）。什么也没有发给它。
    #[error("本机接口的另一端不是节点（属于 {0}）")]
    Impostor(String),
}

/// 连上 `endpoint`，确认对面是 Core。还没有握手：一般用 [`Client::open`]。
///
/// # Errors
///
/// 见 [`ConnectError`]。
pub async fn connect(endpoint: &Endpoint) -> Result<Stream, ConnectError> {
    platform::connect(endpoint).await
}

/// 握手时的自我介绍。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Greeting {
    /// 客户端是谁，写成 `程序/版本`（`i3t/0.1.35`、`i3t-desktop/0.1.0`）。Core 只用它记日志。
    pub client: String,
    /// Core 的错误说明用哪种语言（`zh-CN`、`en`）。不给就按 Core 所在系统的语言。
    pub lang: Option<String>,
}

/// 打开一条连接失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// 没有节点在听。
    #[error("没有节点在听")]
    NotRunning,
    /// 连不上（系统的错误），不是因为没有节点在听。
    #[error("连不上本机接口：{0}")]
    Unreachable(#[source] io::Error),
    /// 对面不是 Core（写的是对面是谁）。什么也没有发给它。
    #[error("本机接口的另一端不是节点（属于 {0}）")]
    Impostor(String),
    /// 连上或者握手超时。
    #[error("等待节点回答超时")]
    Timeout,
    /// Core 没有回 `welcome` 就断开了。
    #[error("节点断开了连接")]
    Closed,
    /// Core 拒绝了这条连接：没有权限、连接太多。接口版本不兼容不在这里，见后两项。
    #[error("节点拒绝了连接（{}）：{}", .0.code.spelling(), .0.message)]
    Refused(Refused),
    /// Core 的接口版本（写的是它的）比这个客户端旧。
    #[error("节点的本机接口是第 {0} 版，比这个客户端旧")]
    CoreOlder(u32),
    /// Core 的接口版本（写的是它的）比这个客户端新。
    #[error("节点的本机接口是第 {0} 版，比这个客户端新")]
    CoreNewer(u32),
    /// 握手时读写出错。
    #[error("和节点握手时出错：{0}")]
    Io(#[source] io::Error),
}

impl From<ConnectError> for OpenError {
    fn from(error: ConnectError) -> Self {
        match error {
            ConnectError::NotRunning => Self::NotRunning,
            ConnectError::Io(error) => Self::Unreachable(error),
            ConnectError::Impostor(who) => Self::Impostor(who),
        }
    }
}

/// 一次调用失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// Core 回了 `error`：按 [`Failure::code`] 判断，[`Failure::message`] 已经是握手时要的那种语言。
    #[error("节点回答出错（{}）：{}", .0.code.spelling(), .0.message)]
    Failed(Failure),
    /// Core 告别了：正在停止，或者马上重启。
    #[error("节点告别了（{0:?}）")]
    Bye(ByeReason),
    /// Core 没有回答就断开了。
    #[error("节点断开了连接")]
    Closed,
    #[error("等待节点回答超时")]
    Timeout,
    /// 读写出错。
    #[error("和节点通信时出错：{0}")]
    Io(#[source] io::Error),
    /// Core 的结果读不懂。
    #[error("节点返回的内容读不懂：{0}")]
    Unreadable(#[source] serde_json::Error),
}

impl CallError {
    /// Core 回的错误代码；不是 Core 回的错误时没有。
    #[must_use]
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Failed(failure) => Some(failure.code),
            _ => None,
        }
    }
}

/// 握手之后的一条连接。
#[derive(Debug)]
pub struct Client<S = Stream> {
    stream: S,
    next_id: u64,
    welcome: Welcome,
    /// 上一次调用做到一半没做完（超时、读写出错、调用的 future 被丢下）：流里可能留着半帧，再用会错位。
    broken: bool,
}

impl Client<Stream> {
    /// 连上 `endpoint` 的 Core 并握手。
    ///
    /// # Errors
    ///
    /// 见 [`OpenError`]。
    pub async fn open(endpoint: &Endpoint, greeting: &Greeting) -> Result<Self, OpenError> {
        let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, connect(endpoint)).await {
            Ok(connected) => connected?,
            Err(_) => return Err(OpenError::Timeout),
        };
        Self::handshake(stream, greeting).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    /// 在已经确认过对面的连接上握手。
    ///
    /// # Errors
    ///
    /// 见 [`OpenError`]。
    pub async fn handshake(mut stream: S, greeting: &Greeting) -> Result<Self, OpenError> {
        let hello = ToCore::Hello(Hello { api: API, client: greeting.client.clone(), lang: greeting.lang.clone() });
        let greet = async {
            frame::write(&mut stream, &frame::encode(&hello, MAX_REQUEST_LEN).map_err(OpenError::Io)?).await.map_err(OpenError::Io)?;
            loop {
                let Some(bytes) = frame::read(&mut stream, MAX_RESPONSE_LEN).await.map_err(OpenError::Io)? else {
                    return Err(OpenError::Closed);
                };
                match serde_json::from_slice::<ToClient>(&bytes) {
                    Ok(ToClient::Welcome(welcome)) => return Ok(welcome),
                    Ok(ToClient::Refused(refused)) if refused.code == ErrorCode::ApiMismatch => {
                        return Err(match refused.api {
                            Some(api) if api < API => OpenError::CoreOlder(api),
                            Some(api) if api > API => OpenError::CoreNewer(api),
                            _ => OpenError::Refused(refused),
                        });
                    }
                    Ok(ToClient::Refused(refused)) => return Err(OpenError::Refused(refused)),
                    // 推送、不认识的消息、读不懂的帧：跳过。
                    Ok(_) | Err(_) => {}
                }
            }
        };
        let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, greet).await.map_err(|_| OpenError::Timeout)??;
        if welcome.api != API {
            return Err(if welcome.api < API { OpenError::CoreOlder(welcome.api) } else { OpenError::CoreNewer(welcome.api) });
        }
        Ok(Self { stream, next_id: 1, welcome, broken: false })
    }

    /// 握手时 Core 说的：它的版本、能力、这条连接的角色、它在哪个阶段。
    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// 调一个方法，最多等 `wait`。
    ///
    /// # Errors
    ///
    /// 见 [`CallError`]。
    pub async fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value, wait: Duration) -> Result<T, CallError> {
        if self.broken {
            return Err(CallError::Closed);
        }
        // 先记成坏的：调用的 future 中途被丢下（调用方不等了）时它就留着这个记号。
        self.broken = true;
        let result = self.exchange(method, params, wait).await;
        // 回答读完整了的（结果、错误、读不懂的结果）连接还能用；超时、读写出错、对面断开、告别了的不能。
        self.broken = !matches!(result, Ok(_) | Err(CallError::Failed(_) | CallError::Unreadable(_)));
        result
    }

    async fn exchange<T: DeserializeOwned>(&mut self, method: &str, params: Value, wait: Duration) -> Result<T, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let call = ToCore::Call(Call { id, method: method.to_owned(), params });
        let exchange = async {
            let frame = frame::encode(&call, MAX_REQUEST_LEN).map_err(CallError::Io)?;
            // 写不出去（Core 刚好告别、断开了）时照样往下读：先到的 `bye` 说得清是怎么回事。
            let written = frame::write(&mut self.stream, &frame).await;
            loop {
                let bytes = match frame::read(&mut self.stream, MAX_RESPONSE_LEN).await {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return Err(CallError::Closed),
                    Err(error) => return Err(CallError::Io(written.err().unwrap_or(error))),
                };
                match serde_json::from_slice::<ToClient>(&bytes) {
                    Ok(ToClient::Result(answer)) if answer.id == id => {
                        return serde_json::from_value(answer.value).map_err(CallError::Unreadable);
                    }
                    Ok(ToClient::Error(failure)) if failure.id.is_none_or(|got| got == id) => return Err(CallError::Failed(failure)),
                    Ok(ToClient::Bye(bye)) => return Err(CallError::Bye(bye.reason)),
                    Ok(_) | Err(_) => {}
                }
            }
        };
        tokio::time::timeout(wait, exchange).await.map_err(|_| CallError::Timeout)?
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, DuplexStream};

    use super::*;

    fn greeting() -> Greeting {
        Greeting { client: "test/0".into(), lang: Some("en".into()) }
    }

    async fn send(stream: &mut DuplexStream, message: &Value) {
        frame::write(stream, &frame::encode(message, usize::MAX).unwrap()).await.unwrap();
    }

    /// 一个假的 Core：读到握手之后发 `answers`，然后读到客户端断开。
    fn fake_core(answers: Vec<Value>) -> (DuplexStream, tokio::task::JoinHandle<Value>) {
        let (mut core, stream) = tokio::io::duplex(1 << 20);
        let fake = tokio::spawn(async move {
            let hello = frame::read(&mut core, MAX_REQUEST_LEN).await.unwrap().unwrap();
            for answer in &answers {
                send(&mut core, answer).await;
            }
            let mut rest = Vec::new();
            let _ = core.read_to_end(&mut rest).await;
            serde_json::from_slice(&hello).unwrap()
        });
        (stream, fake)
    }

    #[tokio::test]
    async fn the_handshake_introduces_the_client_and_reads_past_what_it_does_not_understand() {
        // 更新的 Core 在 welcome 之前多发一条这个版本不认识的消息。
        let (stream, fake) = fake_core(vec![
            json!({"type": "news", "x": 1}),
            json!({"type": "welcome", "api": API, "role": "operator", "future_field": true}),
        ]);
        let client = Client::handshake(stream, &greeting()).await.unwrap();
        assert_eq!(client.welcome().role, i3t_model::local::Role::Operator);
        drop(client);
        assert_eq!(fake.await.unwrap(), json!({"type": "hello", "api": API, "client": "test/0", "lang": "en"}));
    }

    #[tokio::test]
    async fn refusals_are_told_apart() {
        let refused = |answer: Value| async move {
            let (stream, _fake) = fake_core(vec![answer]);
            Client::handshake(stream, &greeting()).await.unwrap_err()
        };
        let error = refused(json!({"type": "refused", "code": "unauthorized", "message": "no"})).await;
        assert!(
            matches!(&error, OpenError::Refused(refused) if refused.code == ErrorCode::Unauthorized && refused.message == "no"),
            "{error}"
        );
        let error = refused(json!({"type": "refused", "code": "api_mismatch", "api": API - 1})).await;
        assert!(matches!(error, OpenError::CoreOlder(api) if api == API - 1), "{error}");
        let error = refused(json!({"type": "refused", "code": "api_mismatch", "api": API + 1})).await;
        assert!(matches!(error, OpenError::CoreNewer(api) if api == API + 1), "{error}");
        let error = refused(json!({"type": "welcome", "api": API + 1})).await;
        assert!(matches!(error, OpenError::CoreNewer(api) if api == API + 1), "{error}");

        let (core, stream) = tokio::io::duplex(64);
        drop(core);
        let error = Client::handshake(stream, &greeting()).await.unwrap_err();
        assert!(matches!(error, OpenError::Io(_) | OpenError::Closed), "{error}");
    }

    #[tokio::test]
    async fn a_call_takes_its_own_answer_and_tells_failures_apart() {
        let wait = Duration::from_secs(5);
        let welcome = json!({"type": "welcome", "api": API, "role": "reader"});
        let (stream, _fake) = fake_core(vec![
            welcome.clone(),
            json!({"type": "event", "id": 9, "topic": "status", "value": {}}),
            json!({"type": "result", "id": 7, "value": "someone else's"}),
            json!({"type": "result", "id": 1, "value": {"n": 3}}),
            json!({"type": "error", "id": 2, "code": "bad_request", "message": "later"}),
            json!({"type": "result", "id": 3, "value": "not a number"}),
            json!({"type": "bye", "reason": "restarting"}),
        ]);
        let mut client = Client::handshake(stream, &greeting()).await.unwrap();
        assert_eq!(client.call::<Value>("status", Value::Null, wait).await.unwrap(), json!({"n": 3}));
        let error = client.call::<Value>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(&error, CallError::Failed(failure) if failure.message == "later"), "{error}");
        assert_eq!(error.code(), Some(ErrorCode::BadRequest));
        let error = client.call::<u32>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(error, CallError::Unreadable(_)), "{error}");
        let error = client.call::<Value>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(error, CallError::Bye(ByeReason::Restarting)), "{error}");
        let error = client.call::<Value>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(error, CallError::Closed), "告别了的连接不再用：{error}");

        // 等到一半超时了：流里可能还留着半帧，这条连接不再用，免得读错位。
        let (stream, _fake) = fake_core(vec![welcome.clone()]);
        let mut client = Client::handshake(stream, &greeting()).await.unwrap();
        let error = client.call::<Value>("status", Value::Null, Duration::from_millis(50)).await.unwrap_err();
        assert!(matches!(error, CallError::Timeout), "{error}");
        let error = client.call::<Value>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(error, CallError::Closed), "{error}");

        let (stream, fake) = fake_core(vec![welcome]);
        let mut client = Client::handshake(stream, &greeting()).await.unwrap();
        fake.abort();
        let _ = fake.await;
        let error = client.call::<Value>("status", Value::Null, wait).await.unwrap_err();
        assert!(matches!(error, CallError::Closed | CallError::Io(_)), "{error}");
    }
}
