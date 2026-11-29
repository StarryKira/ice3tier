//! 节点本机 RPC：正在运行的节点（Core）和本机的客户端（命令行的 `i3t status`、`i3t routes`、`i3t ping`，以后的桌面 GUI）
//! 之间的消息。
//!
//! 承载它们的是一条本机长连接：Unix 上是 Unix 域套接字，Windows 上是命名管道。谁能做什么由 Core 按操作系统报告的
//! 对端身份决定（[`Role`]）。每条消息是一帧，和节点与 controller 之间的一样：4 字节大端长度（不含它自己），后面是
//! 一个 JSON 对象，对象里的 `type` 字段说明是哪一种消息。客户端发给 Core 的一帧最长 [`MAX_REQUEST_LEN`]，Core 发给
//! 客户端的最长 [`MAX_RESPONSE_LEN`]，超了就断开。
//!
//! 一条连接的过程：
//!
//! 1. 客户端连上之后 [`HELLO_TIMEOUT_SECS`] 秒内发 [`Hello`]，否则 Core 断开。
//! 2. Core 回 [`Welcome`]，或者回 [`Refused`] 后断开（没有权限、接口版本不兼容、连接太多）。
//! 3. 之后客户端可以连着发多个 [`Call`]、[`Subscribe`]，不用等前一个的应答。应答可以不按顺序到，按 `id` 对上。
//!    `id` 由客户端选，`call` 和 `subscribe` 共用一个编号空间，在一条连接上不能和还没有结束的重复。
//! 4. Core 停止或者要重启时，先给每条连接发 [`Bye`]，再断开。
//! 5. 任何一方都可以随时断开，这条连接上的订阅一并取消。
//!
//! ```text
//! C → {"type":"hello","api":1,"client":"i3t/0.1.35","lang":"zh-CN"}
//! S → {"type":"welcome","api":1,"version":"0.1.35","caps":["subscribe"],"role":"reader","state":{"state":"running"},"supervisor":"systemd"}
//! C → {"type":"subscribe","id":1,"topic":"status","params":{"interval_ms":1000}}
//! S → {"type":"event","id":1,"topic":"status","value":{…}}
//! C → {"type":"call","id":2,"method":"ping","params":{"peer":"nas","count":4}}
//! S → {"type":"result","id":2,"value":{…}}
//! S → {"type":"bye","reason":"restarting"}
//! ```
//!
//! 兼容性和 crate 里别的约定一样：新增字段带默认值，接收方忽略不认识的字段；不认识的取值归为 `Unknown`。
//! 只有不兼容的改动才把 [`API`] 加一；可选的功能写在 [`Welcome::caps`] 里，客户端按它判断能用什么，不看 Core 的版本号。

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod live;

pub use live::{
    Link, ListenerState, LiveListener, LiveRelay, LiveRoute, LiveStatus, LiveUpdate, PingOutcome, PingPeer, PingReport, RelayName,
};

/// 接口的版本。只有不兼容的改动才加一。
pub const API: u32 = 1;

/// 客户端发给 Core 的一帧最长多少字节。请求都很小，这样一个客户端撑不大 Core 的内存。
pub const MAX_REQUEST_LEN: usize = 64 * 1024;

/// Core 发给客户端的一帧最长多少字节：上千个对端时 [`LiveStatus`] 也有几百 KB。
pub const MAX_RESPONSE_LEN: usize = crate::control::MAX_FRAME_LEN;

/// 连上之后多久之内要发 [`Hello`]。
pub const HELLO_TIMEOUT_SECS: u64 = 5;

/// 方法的名字（[`Call::method`]）。
pub mod method {
    /// 节点现在的样子，结果是 [`LiveStatus`](super::LiveStatus)。要 reader。
    pub const STATUS: &str = "status";
    /// 在到另一个节点的连接上量往返，参数是 [`PingParams`](super::PingParams)，结果是 [`PingReport`](super::PingReport)。要 reader。
    pub const PING: &str = "ping";
    /// Core 在哪个阶段，结果是 [`CoreState`](super::CoreState)。要 reader。
    pub const STATE: &str = "state";
}

/// 订阅的主题（[`Subscribe::topic`]）。
pub mod topic {
    /// 按间隔推 [`LiveStatus`](super::LiveStatus) 的快照，参数是 [`StatusParams`](super::StatusParams)。要 reader。
    pub const STATUS: &str = "status";
    /// [`CoreState`](super::CoreState) 变化时推。要 reader。
    pub const STATE: &str = "state";
}

/// 可选的功能（[`Welcome::caps`]）。
pub mod cap {
    /// 支持 [`Subscribe`](super::Subscribe)。
    pub const SUBSCRIBE: &str = "subscribe";
}

/// `ping` 不说要几个时量几个往返。
pub const PING_DEFAULT_COUNT: u32 = 5;
/// `ping` 最多量几个。
pub const PING_MAX_COUNT: u32 = 10;

/// 订阅 `status` 时推送的间隔（毫秒）能取的范围和默认值。
pub const STATUS_INTERVAL_MS: RangeInclusive<u64> = 500..=60_000;
pub const STATUS_DEFAULT_INTERVAL_MS: u64 = 1000;

/// 客户端发给 Core 的消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToCore {
    Hello(Hello),
    Call(Call),
    Subscribe(Subscribe),
    Unsubscribe(Unsubscribe),
}

impl ToCore {
    /// 这几种消息的 `type`。Core 用它分清"不认识的消息"和"认识、但是写错了"。
    pub const TYPES: [&'static str; 4] = ["hello", "call", "subscribe", "unsubscribe"];
}

/// 握手：连上之后的第一条消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// 客户端说的接口版本，现在是 [`API`]。
    pub api: u32,
    /// 客户端是谁，写成 `程序/版本`，只用来记日志。
    #[serde(default)]
    pub client: String,
    /// 错误说明用哪种语言（`zh-CN`、`en`）。不给就按 Core 所在系统的语言。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
}

/// 调一个方法。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: u64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// 订阅一个主题。订阅后立即推一次当前值，之后按间隔或者变化时推。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Subscribe {
    pub id: u64,
    pub topic: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// 取消一个订阅。不认识的 `id` 不回什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsubscribe {
    pub id: u64,
}

/// 方法 `ping` 的参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingParams {
    /// 节点名、全名或者虚拟 IP。
    pub peer: String,
    /// 1 到 [`PING_MAX_COUNT`]。
    #[serde(default = "ping_default_count")]
    pub count: u32,
}

fn ping_default_count() -> u32 {
    PING_DEFAULT_COUNT
}

/// 主题 `status` 的参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StatusParams {
    /// 在 [`STATUS_INTERVAL_MS`] 之内，不给是 [`STATUS_DEFAULT_INTERVAL_MS`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

/// Core 发给客户端的消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToClient {
    Welcome(Welcome),
    Refused(Refused),
    Result(Answer),
    Error(Failure),
    Event(Event),
    Bye(Bye),
    /// 更新的 Core 发来的、这个版本不认识的消息。客户端跳过它。
    #[serde(other)]
    Unknown,
}

/// 握手成功。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// Core 说的接口版本。
    pub api: u32,
    /// Core 的程序版本，只给人看：能用什么按 `caps` 判断。
    #[serde(default)]
    pub version: String,
    /// 可选的功能（[`cap`]）。
    #[serde(default)]
    pub caps: Vec<String>,
    /// 这条连接的角色。GUI 据此把用不了的按钮置灰。
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub state: CoreState,
    /// 谁在看护 Core：没有时（终端里运行）是 `None`。
    #[serde(default)]
    pub supervisor: Option<Supervisor>,
}

/// 握手被拒，之后 Core 断开连接。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    /// [`ErrorCode::Unauthorized`]、[`ErrorCode::ApiMismatch`] 或 [`ErrorCode::Busy`]。
    pub code: ErrorCode,
    #[serde(default)]
    pub message: String,
    /// `api_mismatch` 时是 Core 自己的接口版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<u32>,
}

/// 一次调用的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub id: u64,
    pub value: Value,
}

/// 一次调用或者订阅出了错，或者一帧读不懂（这时没有 `id`）。连接仍然可用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub code: ErrorCode,
    /// 给人看的说明，按 [`Hello::lang`] 写。判断用 `code`，不要解析它。
    #[serde(default)]
    pub message: String,
}

/// 订阅推送的一个值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: u64,
    pub topic: String,
    pub value: Value,
}

/// Core 要断开所有连接了。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bye {
    pub reason: ByeReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByeReason {
    /// 停止：停服务、Ctrl-C。
    Stopping,
    /// 马上重启：更新完了。客户端退避着重连（0.5 秒起，最长 5 秒）。
    Restarting,
    #[serde(other)]
    Unknown,
}

/// 一条连接能做什么。每条连接在握手时定一次。
///
/// 按 [`Role::allows`] 比较：`admin` 能做 `operator` 的一切，`operator` 能做 `reader` 的一切。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// 看状态、`ping`、订阅状态。
    Reader,
    /// 另外能改设置、重启、加入网络、看日志（以后的阶段）。
    Operator,
    /// 全部。root、Core 自己的账户；Windows 上还有 SYSTEM 和提权的管理员。
    Admin,
    /// 更新的 Core 给的、这个版本不认识的角色。当作什么都不能做。
    #[default]
    #[serde(other)]
    Unknown,
}

impl Role {
    /// 这个角色能不能做要 `needed` 的事。
    #[must_use]
    pub fn allows(self, needed: Self) -> bool {
        self.rank().zip(needed.rank()).is_some_and(|(have, need)| have >= need)
    }

    fn rank(self) -> Option<u8> {
        match self {
            Self::Reader => Some(1),
            Self::Operator => Some(2),
            Self::Admin => Some(3),
            Self::Unknown => None,
        }
    }
}

/// Core 在哪个阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CoreState {
    /// 正在运行。
    Running,
    /// 正在停止。
    Stopping,
    /// 正在重启，马上回来。
    Restarting { reason: RestartReason },
    /// 还没有加入网络，等着加入（`run --wait`，以后的阶段）。
    Unjoined,
    /// 被 controller 吊销了，等着重新加入（以后的阶段）。
    Revoked,
    /// controller 不认识这个节点，等着重新加入（以后的阶段）。
    Rejected,
    /// 更新的 Core 给的、这个版本不认识的阶段。
    #[default]
    #[serde(other)]
    Unknown,
}

/// 为什么重启。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartReason {
    /// 程序更新完了。
    Update,
    /// 改了要重启才生效的设置。
    Settings,
    /// 有人要它重启。
    Requested,
    #[serde(other)]
    Unknown,
}

/// 谁在看护 Core，也就是 Core 退出之后谁把它拉起来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Supervisor {
    Systemd,
    Launchd,
    /// Windows 的服务控制管理器。
    Scm,
    #[serde(other)]
    Unknown,
}

/// 错误的代码。客户端按它判断，不解析说明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 帧的内容不是带 `type` 的 JSON 对象。
    BadFrame,
    /// 参数不对、`id` 重复。
    BadRequest,
    UnknownMessage,
    UnknownMethod,
    UnknownTopic,
    /// 角色不够；在 [`Refused`] 里表示连接被拒绝。
    Unauthorized,
    /// 接口版本不兼容（只出现在 [`Refused`] 里）。
    ApiMismatch,
    /// 连接数超限（只出现在 [`Refused`] 里）。
    Busy,
    /// 节点不在 `running` 阶段，这个方法用不了。
    NotRunning,
    /// 已经加入了网络（以后的阶段）。
    AlreadyJoined,
    /// 没有服务管理器，`restart` 用不了（以后的阶段）。
    Unsupervised,
    /// 入网令牌不对（以后的阶段）。
    InvalidToken,
    /// controller 拒绝或者连不上（以后的阶段）。
    EnrollFailed,
    /// Core 自己出错。
    Internal,
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// 写在 JSON 里的样子。
    #[must_use]
    pub fn spelling(self) -> &'static str {
        match self {
            Self::BadFrame => "bad_frame",
            Self::BadRequest => "bad_request",
            Self::UnknownMessage => "unknown_message",
            Self::UnknownMethod => "unknown_method",
            Self::UnknownTopic => "unknown_topic",
            Self::Unauthorized => "unauthorized",
            Self::ApiMismatch => "api_mismatch",
            Self::Busy => "busy",
            Self::NotRunning => "not_running",
            Self::AlreadyJoined => "already_joined",
            Self::Unsupervised => "unsupervised",
            Self::InvalidToken => "invalid_token",
            Self::EnrollFailed => "enroll_failed",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn messages_are_written_as_the_spec_shows() {
        let hello = ToCore::Hello(Hello { api: 1, client: "i3t-gui/0.1.0".into(), lang: Some("zh-CN".into()) });
        assert_eq!(serde_json::to_value(&hello).unwrap(), json!({"type": "hello", "api": 1, "client": "i3t-gui/0.1.0", "lang": "zh-CN"}));
        let call = ToCore::Call(Call { id: 1, method: method::STATUS.into(), params: Value::Null });
        assert_eq!(serde_json::to_value(&call).unwrap(), json!({"type": "call", "id": 1, "method": "status"}));
        let ping = serde_json::to_value(PingParams { peer: "nas".into(), count: 4 }).unwrap();
        let call = ToCore::Call(Call { id: 2, method: method::PING.into(), params: ping });
        assert_eq!(
            serde_json::to_value(&call).unwrap(),
            json!({"type": "call", "id": 2, "method": "ping", "params": {"peer": "nas", "count": 4}})
        );
        assert_eq!(serde_json::to_value(ToCore::Unsubscribe(Unsubscribe { id: 3 })).unwrap(), json!({"type": "unsubscribe", "id": 3}));

        let welcome = ToClient::Welcome(Welcome {
            api: 1,
            version: "0.1.30".into(),
            caps: vec![cap::SUBSCRIBE.into()],
            role: Role::Reader,
            state: CoreState::Running,
            supervisor: Some(Supervisor::Systemd),
        });
        assert_eq!(
            serde_json::to_value(&welcome).unwrap(),
            json!({"type": "welcome", "api": 1, "version": "0.1.30", "caps": ["subscribe"], "role": "reader",
                   "state": {"state": "running"}, "supervisor": "systemd"})
        );
        let error = ToClient::Error(Failure { id: None, code: ErrorCode::BadFrame, message: "…".into() });
        assert_eq!(serde_json::to_value(&error).unwrap(), json!({"type": "error", "code": "bad_frame", "message": "…"}));
        let restarting = CoreState::Restarting { reason: RestartReason::Update };
        assert_eq!(serde_json::to_value(restarting).unwrap(), json!({"state": "restarting", "reason": "update"}));
        assert_eq!(
            serde_json::to_value(ToClient::Bye(Bye { reason: ByeReason::Restarting })).unwrap(),
            json!({"type": "bye", "reason": "restarting"})
        );
    }

    #[test]
    fn a_client_reads_what_a_newer_core_sends() {
        let unknown: ToClient = serde_json::from_value(json!({"type": "log_line", "at": 1})).unwrap();
        assert_eq!(unknown, ToClient::Unknown);
        let welcome: ToClient = serde_json::from_value(json!({
            "type": "welcome", "api": 1, "role": "superuser", "state": {"state": "hibernating"}, "supervisor": "runit", "later": true
        }))
        .unwrap();
        let ToClient::Welcome(welcome) = welcome else { panic!("{welcome:?}") };
        assert_eq!((welcome.role, welcome.state, welcome.supervisor), (Role::Unknown, CoreState::Unknown, Some(Supervisor::Unknown)));
        let error: ToClient = serde_json::from_value(json!({"type": "error", "id": 4, "code": "brand_new"})).unwrap();
        assert_eq!(error, ToClient::Error(Failure { id: Some(4), code: ErrorCode::Unknown, message: String::new() }));
    }

    #[test]
    fn roles_are_ordered_and_an_unknown_one_can_do_nothing() {
        assert!(Role::Admin.allows(Role::Operator) && Role::Operator.allows(Role::Reader) && Role::Reader.allows(Role::Reader));
        assert!(!Role::Reader.allows(Role::Operator) && !Role::Operator.allows(Role::Admin));
        assert!(!Role::Unknown.allows(Role::Reader));
    }

    #[test]
    fn error_codes_spell_like_their_json() {
        for code in [ErrorCode::BadFrame, ErrorCode::UnknownTopic, ErrorCode::ApiMismatch, ErrorCode::Internal, ErrorCode::EnrollFailed] {
            assert_eq!(serde_json::to_value(code).unwrap(), code.spelling());
        }
    }

    #[test]
    fn ping_params_default_their_count() {
        let params: PingParams = serde_json::from_value(json!({"peer": "nas"})).unwrap();
        assert_eq!(params.count, PING_DEFAULT_COUNT);
    }
}
