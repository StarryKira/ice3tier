//! 节点在本机开的接口：
//!
//! - **本机 RPC**：`i3t status`、`i3t routes`、`i3t ping` 和以后的桌面 GUI 向正在运行的节点（Core）问状态、让它量往返。
//!   Unix 上是 Unix 域套接字，Windows 上是命名管道（端点见 [`Endpoint`]），消息见 [`i3t_model::local`]。谁能用由 Core
//!   按操作系统报告的对端身份决定：root、节点自己的账户（Windows 上还有 SYSTEM 和提权的管理员）总是可以，别的账户要在
//!   `config.toml` 的 `[local]` 里列出（`i3t local allow`），所以普通用户不提权也能看状态。
//! - **指标**：`http://<配置里的地址>/metrics`，Prometheus 的文本格式，不带认证。里面只有计数和对端的名字，
//!   没有密钥、令牌和目标地址。地址在 `config.toml` 的 `[metrics]` 里，写 `"off"` 就不开。
//! - **老的本机状态接口**：回环地址上一个系统挑的端口，每个请求带每次启动生成的令牌（`/status`、`/ping`），
//!   端口和令牌写在状态目录的 `local.json` 里，所以只有能读状态目录的账户问得了。本机 RPC 之前的命令行只认它，
//!   所以再保留两个小版本：新的命令行连不上本机 RPC 时（问的是老的节点）也退回去用它。
//!
//! 这些接口都不是节点运行所必需的：启动失败只记日志，节点照常运行。

mod access;
mod server;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use access::{Account, Role, resolve};
use anyhow::{Context, anyhow};
use i3t_local::{CallError, Client, Greeting, OpenError};
pub use i3t_local::{Endpoint, system_state_dir};
use i3t_model::local::{ByeReason, method};
pub use i3t_model::local::{CoreState, PingParams, RestartReason, Supervisor};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use self::access::Access;
use self::server::{Backend, Server};
use crate::config::LocalAccess;
use crate::http::{self, Request, Response};
use crate::metrics;
use crate::ping::{self, PingReport};
use crate::runtime::Runtime;
use crate::state::{LocalEndpoint, StateDir};
use crate::status::{LiveStatus, live_status};
use crate::texts::texts;

const STATUS_PATH: &str = "/status";
const PING_PATH: &str = "/ping";
const METRICS_PATH: &str = "/metrics";
/// Prometheus 的文本格式。
const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// 命令行等一次 `status` 的结果最多这么久。
const STATUS_WAIT: Duration = Duration::from_secs(10);
/// 等一次 `ping` 的结果最多这么久：节点那边最多做 [`ping::DEADLINE`]。
const PING_WAIT: Duration = ping::DEADLINE.saturating_add(Duration::from_secs(5));

/// 开着的本机接口。用完调用 [`LocalServers::stop`]；直接丢弃也会关掉，只是不向客户端告别。
pub(crate) struct LocalServers {
    state: StateDir,
    tasks: Vec<JoinHandle<()>>,
    rpc: Option<Rpc>,
}

/// 开着的本机 RPC。
struct Rpc {
    server: Arc<Server<Node>>,
    state: watch::Sender<CoreState>,
    task: JoinHandle<()>,
}

/// 本机 RPC 怎么开。
pub(crate) struct RpcSetup<'a> {
    pub(crate) access: &'a LocalAccess,
    pub(crate) supervisor: Option<Supervisor>,
}

impl LocalServers {
    /// 启动本机 RPC、老的本机状态接口，以及（若配置未关闭）指标接口。
    pub(crate) async fn start(runtime: &Arc<Runtime>, state: &StateDir, metrics_at: Option<SocketAddr>, rpc: &RpcSetup<'_>) -> Self {
        let mut tasks = Vec::new();
        let rpc = match start_rpc(runtime, state, rpc) {
            Ok(rpc) => Some(rpc),
            Err(error) => {
                tracing::error!("本机接口启动失败，i3t status、i3t routes 和桌面程序将无法查询运行状态：{error:#}");
                None
            }
        };
        match start_status(runtime, state).await {
            Ok(task) => tasks.push(task),
            Err(error) => tracing::warn!("老的本机状态接口启动失败，旧版本的 i3t status 将无法查询运行状态：{error:#}"),
        }
        if let Some(addr) = metrics_at {
            match TcpListener::bind(addr).await {
                Ok(listener) => {
                    tracing::info!(%addr, "指标接口已启动：http://{addr}{METRICS_PATH}");
                    let runtime = Arc::clone(runtime);
                    tasks.push(tokio::spawn(http::serve(listener, move |request| {
                        let response = respond_metrics(&runtime, &request);
                        async move { response }
                    })));
                }
                Err(error) => {
                    tracing::warn!(%addr, %error, "指标接口启动失败（如端口已被占用，可在 config.toml 的 [metrics] 中更换地址或设为 \"off\"）")
                }
            }
        }
        Self { state: state.clone(), tasks, rpc }
    }

    /// 关掉所有接口。本机 RPC 的客户端先收到 `state`（订阅了的话）和 `bye`，最多等 [`server::BYE_TIMEOUT`]。
    pub(crate) async fn stop(mut self, state: CoreState) {
        if let Some(rpc) = self.rpc.take() {
            rpc.state.send_replace(state);
            rpc.server.drained(server::BYE_TIMEOUT).await;
            rpc.task.abort();
            // 等它真的结束：监听的套接字文件在它结束时删掉。
            let _ = rpc.task.await;
        }
    }
}

impl Drop for LocalServers {
    fn drop(&mut self) {
        for task in self.tasks.iter().chain(self.rpc.as_ref().map(|rpc| &rpc.task)) {
            task.abort();
        }
        if let Err(error) = self.state.remove_local() {
            tracing::debug!("删除本机状态接口记录失败：{error:#}");
        }
    }
}

/// 运行着的节点能回答的问题。
struct Node(Arc<Runtime>);

impl Backend for Node {
    fn status(&self) -> LiveStatus {
        live_status(&self.0)
    }

    fn ping(&self, peer: String, count: u32) -> impl Future<Output = PingReport> + Send + 'static {
        let runtime = Arc::clone(&self.0);
        async move { ping::ping(&runtime, &peer, count).await }
    }
}

fn start_rpc(runtime: &Arc<Runtime>, state: &StateDir, setup: &RpcSetup<'_>) -> anyhow::Result<Rpc> {
    let endpoint = Endpoint::of(state.path());
    let listener = platform::Listener::bind(&endpoint)?;
    let (state_tx, state_rx) = watch::channel(CoreState::Running);
    let server = Arc::new(Server::new(
        Node(Arc::clone(runtime)),
        Access::resolve(setup.access),
        runtime.program.version.to_string(),
        setup.supervisor,
        state_rx,
    ));
    tracing::info!(%endpoint, supervisor = ?setup.supervisor, "本机接口已启动");
    let task = tokio::spawn(platform::accept(listener, Arc::clone(&server)));
    Ok(Rpc { server, state: state_tx, task })
}

/// 这个进程是谁拉起来的：systemd 和 launchd 按它们留下的痕迹认（父进程是 1 号进程，带着它们设的环境变量）。
/// Windows 的服务由调用方说（`i3t run --service`）。
#[must_use]
pub fn detect_supervisor() -> Option<Supervisor> {
    #[cfg(unix)]
    {
        // SAFETY: getppid 不会失败，不碰内存。
        let parent = unsafe { libc::getppid() };
        let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty() && value != "0");
        if parent == 1 && cfg!(target_os = "linux") && set("INVOCATION_ID") {
            return Some(Supervisor::Systemd);
        }
        if parent == 1 && cfg!(target_vendor = "apple") && set("XPC_SERVICE_NAME") {
            return Some(Supervisor::Launchd);
        }
    }
    None
}

/// 问哪一个节点。
pub struct Target<'a> {
    endpoint: Endpoint,
    /// 打开着的状态目录：本机 RPC 连不上时退回老的本机状态接口，要读里面的 `local.json`。打不开（没有权限）时没有。
    state: Option<&'a StateDir>,
}

impl<'a> Target<'a> {
    /// 状态目录 `dir` 里的节点；`state` 是打开着的同一个目录（能打开的话）。
    #[must_use]
    pub fn new(dir: &Path, state: Option<&'a StateDir>) -> Self {
        Self { endpoint: Endpoint::of(dir), state }
    }

    #[must_use]
    pub fn of(state: &'a StateDir) -> Self {
        Self::new(state.path(), Some(state))
    }

    /// 本机 RPC 的端点。
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 连上本机 RPC，连不上时看能不能退回老的接口。
    async fn open(&self) -> anyhow::Result<Opened<'a>> {
        let greeting = Greeting { client: format!("i3t/{}", env!("CARGO_PKG_VERSION")), lang: Some(i3t_lang::current().code().to_owned()) };
        let failure = match Client::open(&self.endpoint, &greeting).await {
            Ok(client) => return Ok(Opened::Rpc(client)),
            Err(OpenError::NotRunning) => None,
            Err(error) => Some(anyhow!(open_failure(&self.endpoint, &error))),
        };
        // 能打开状态目录的账户（root、节点自己的账户）还可以问老的接口：问的是老的节点，或者本机 RPC 出了别的问题。
        match (self.state, failure) {
            (Some(state), failure) => Ok(Opened::Legacy { state, failure }),
            (None, None) => Ok(Opened::Nothing),
            (None, Some(failure)) => Err(failure),
        }
    }
}

/// 连不上本机 RPC 的原因，按当前语言说。
fn open_failure(endpoint: &Endpoint, error: &OpenError) -> String {
    let rpc = &texts().rpc;
    match error {
        OpenError::Unreachable(error) => (rpc.unreachable)(&endpoint.to_string(), &error.to_string()),
        OpenError::Impostor(who) => (rpc.impostor)(&endpoint.to_string(), who),
        OpenError::Timeout => rpc.timeout.to_owned(),
        // 没有节点在听的情况调用方先处理了，到不了这里。
        OpenError::NotRunning | OpenError::Closed => rpc.closed.to_owned(),
        OpenError::Refused(refused) => (rpc.refused)(&refused.message),
        OpenError::CoreOlder(api) => (rpc.core_older)(*api),
        OpenError::CoreNewer(api) => (rpc.core_newer)(*api),
        OpenError::Io(error) => (rpc.unreachable)(&endpoint.to_string(), &error.to_string()),
    }
}

/// 一次调用为什么失败，按当前语言说。
fn call_failure(error: CallError) -> anyhow::Error {
    let rpc = &texts().rpc;
    match error {
        CallError::Failed(failure) => anyhow!((rpc.failed)(failure.code.spelling(), &failure.message)),
        CallError::Bye(ByeReason::Restarting) => anyhow!(rpc.restarting),
        CallError::Bye(_) => anyhow!(rpc.stopping),
        CallError::Closed => anyhow!(rpc.closed),
        CallError::Timeout => anyhow!(rpc.timeout),
        CallError::Io(error) => anyhow::Error::new(error),
        CallError::Unreadable(error) => anyhow::Error::new(error).context(texts().status_unreadable),
    }
}

/// 连本机 RPC 的结果。
enum Opened<'a> {
    Rpc(Client),
    /// 问老的接口。`failure` 是本机 RPC 为什么没用上（不是因为没有节点在听的话）：老的接口也说没有节点在运行时报它。
    Legacy {
        state: &'a StateDir,
        failure: Option<anyhow::Error>,
    },
    /// 没有节点在运行。
    Nothing,
}

impl Opened<'_> {
    /// 经老的接口问到的结果：老的接口也没有回答时，本机 RPC 的失败比"没有节点在运行"说得更准。
    fn settle<T>(failure: Option<anyhow::Error>, legacy: anyhow::Result<Option<T>>) -> anyhow::Result<Option<T>> {
        match (legacy, failure) {
            (Ok(Some(answer)), _) => Ok(Some(answer)),
            (Ok(None), None) => Ok(None),
            (Ok(None) | Err(_), Some(failure)) => Err(failure),
            (Err(error), None) => Err(error),
        }
    }
}

/// 查询正在运行节点的状态。无节点运行时返回 `None`。
///
/// # Errors
///
/// 连不上本机 RPC（不是因为没有节点在运行）、被拒绝，或者节点的应答读不懂。
pub async fn query(target: &Target<'_>) -> anyhow::Result<Option<LiveStatus>> {
    match target.open().await? {
        Opened::Rpc(mut client) => client.call(method::STATUS, Value::Null, STATUS_WAIT).await.map(Some).map_err(call_failure),
        Opened::Legacy { state, failure } => Opened::settle(failure, legacy_query(state).await),
        Opened::Nothing => Ok(None),
    }
}

/// 让正在运行的节点在到 `peer` 的连接上量 `count` 个往返（`i3t ping`）。没有节点在运行时返回 `None`。
///
/// # Errors
///
/// 同 [`query`]，以及 `peer` 包含节点名与地址中不允许的字符。
pub async fn ping(target: &Target<'_>, peer: &str, count: u32) -> anyhow::Result<Option<PingReport>> {
    if peer.is_empty() || !peer.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)) {
        return Err(anyhow!((texts().bad_peer)(peer)));
    }
    match target.open().await? {
        Opened::Rpc(mut client) => {
            let params = serde_json::to_value(PingParams { peer: peer.to_owned(), count }).context("序列化参数")?;
            client.call(method::PING, params, PING_WAIT).await.map(Some).map_err(call_failure)
        }
        Opened::Legacy { state, failure } => Opened::settle(failure, legacy_ping(state, peer, count).await),
        Opened::Nothing => Ok(None),
    }
}

async fn start_status(runtime: &Arc<Runtime>, state: &StateDir) -> anyhow::Result<JoinHandle<()>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.context("在回环地址上绑定一个端口")?;
    let addr = listener.local_addr().context("查询绑定到的端口")?;
    let token: String = rand::random::<[u8; 24]>().iter().map(|byte| format!("{byte:02x}")).collect();
    state.save_local(&LocalEndpoint { addr, token: token.clone() })?;
    let runtime = Arc::clone(runtime);
    let token: Arc<str> = token.into();
    Ok(tokio::spawn(http::serve(listener, move |request| {
        let (runtime, token) = (Arc::clone(&runtime), Arc::clone(&token));
        async move { respond_status(&runtime, &token, &request).await }
    })))
}

async fn respond_status(runtime: &Runtime, token: &str, request: &Request) -> Response {
    if !request.bearer.as_deref().is_some_and(|presented| same(presented, token)) {
        tracing::warn!(path = %request.path, "已拒绝本机状态接口请求：缺少令牌或令牌无效");
        return Response::error(401, "需要提供状态目录中 local.json 记录的令牌");
    }
    let body = match request.path.as_str() {
        STATUS_PATH => serde_json::to_string(&live_status(runtime)),
        PING_PATH => {
            let Some((peer, count)) = ping_query(&request.query) else {
                return Response::error(400, "参数错误：需要 peer=<节点>，可选 count=<次数>");
            };
            serde_json::to_string(&ping::ping(runtime, &peer, count).await)
        }
        _ => return Response::error(404, "未找到请求的路径"),
    };
    match body {
        Ok(body) => Response::ok("application/json", body),
        Err(error) => Response::error(500, &format!("响应序列化为 JSON 失败：{error}")),
    }
}

/// `/ping` 的查询串：`peer=<节点>&count=<次数>`。节点只能是名字、全名或者虚拟 IP 用到的字符，不用解码。
fn ping_query(query: &str) -> Option<(String, u32)> {
    let mut peer = None;
    let mut count = ping::DEFAULT_COUNT;
    for pair in query.split('&') {
        match pair.split_once('=')? {
            ("peer", value) if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)) => {
                peer = Some(value.to_owned());
            }
            ("count", value) => count = value.parse().ok()?,
            _ => return None,
        }
    }
    Some((peer?, count))
}

fn respond_metrics(runtime: &Runtime, request: &Request) -> Response {
    match request.path.as_str() {
        METRICS_PATH => Response::ok(METRICS_CONTENT_TYPE, metrics::render(runtime)),
        _ => Response::error(404, "指标在 /metrics"),
    }
}

/// 比较两个令牌，花的时间不随第一个不同的位置变化。
fn same(presented: &str, expected: &str) -> bool {
    presented.len() == expected.len() && presented.bytes().zip(expected.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

/// 经老的本机状态接口问 `ping`。
async fn legacy_ping(state: &StateDir, peer: &str, count: u32) -> anyhow::Result<Option<PingReport>> {
    let Some(local) = state.local()? else { return Ok(None) };
    let path = format!("{PING_PATH}?peer={peer}&count={count}");
    let body = match http::get(local.addr, &path, Some(&local.token)).await {
        Ok(body) => body,
        Err(error) if refused(&error) => return Ok(None),
        Err(error) => return Err(anyhow!((texts().query_running)(&format!("{error:#}")))),
    };
    serde_json::from_str(&body).map(Some).context(texts().status_unreadable)
}

/// 记录文件仍存在但端口无法连接：通常是节点被异常终止，未能清理记录。
fn refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused))
}

/// 经老的本机状态接口问状态。
async fn legacy_query(state: &StateDir) -> anyhow::Result<Option<LiveStatus>> {
    let Some(local) = state.local()? else { return Ok(None) };
    let body = match http::get(local.addr, STATUS_PATH, Some(&local.token)).await {
        Ok(body) => body,
        Err(error) => {
            return if refused(&error) { Ok(None) } else { Err(anyhow!((texts().query_running)(&format!("{error:#}")))) };
        }
    };
    serde_json::from_str(&body).map(Some).context(texts().status_unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_must_match_exactly() {
        assert!(same("abc123", "abc123"));
        assert!(!same("abc124", "abc123") && !same("abc12", "abc123") && !same("", "abc123"));
    }

    #[tokio::test]
    async fn no_record_or_a_stale_record_means_no_node_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::open(dir.path()).unwrap();
        assert_eq!(query(&Target::of(&state)).await.unwrap(), None);
        // 被杀掉的节点留下的记录：端口上已经没有人了。
        let gone = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        state.save_local(&LocalEndpoint { addr: gone, token: "t".to_owned() }).unwrap();
        assert_eq!(query(&Target::of(&state)).await.unwrap(), None);
        assert_eq!(query(&Target::new(dir.path(), None)).await.unwrap(), None, "打不开状态目录时也一样");
    }

    #[test]
    fn a_failed_local_rpc_is_reported_when_the_old_interface_has_no_answer_either() {
        let failure = || Some(anyhow!("rpc failed"));
        assert_eq!(Opened::settle(failure(), Ok(Some(1))).unwrap(), Some(1), "老的接口答了就用它");
        assert_eq!(Opened::settle::<u8>(None, Ok(None)).unwrap(), None, "都说没有在运行");
        assert_eq!(Opened::settle::<u8>(failure(), Ok(None)).unwrap_err().to_string(), "rpc failed");
        assert_eq!(Opened::settle::<u8>(failure(), Err(anyhow!("http failed"))).unwrap_err().to_string(), "rpc failed");
        assert_eq!(Opened::settle::<u8>(None, Err(anyhow!("http failed"))).unwrap_err().to_string(), "http failed");
    }

    #[tokio::test]
    async fn a_new_command_line_still_asks_an_old_node_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::open(dir.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.save_local(&LocalEndpoint { addr, token: "old".to_owned() }).unwrap();
        let old = LiveStatus { version: "0.1.30".into(), ..LiveStatus::default() };
        let body = serde_json::to_string(&old).unwrap();
        tokio::spawn(http::serve(listener, move |request: Request| {
            let body = body.clone();
            async move {
                match (request.path.as_str(), request.bearer.as_deref()) {
                    (STATUS_PATH, Some("old")) => Response::ok("application/json", body),
                    _ => Response::error(401, "no"),
                }
            }
        }));
        assert_eq!(query(&Target::of(&state)).await.unwrap(), Some(old));
    }
}
