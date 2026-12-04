//! 本机 RPC 的服务端（Core 一侧）：握手、授权、分发调用、推送订阅、告别。消息见 [`i3t_model::local`]。
//!
//! 和平台无关：监听和取对端身份在 `unix`、`windows` 里，这里只要一条能读能写的连接。每条连接：
//!
//! - 读的一侧按顺序读请求，调用交给各自的任务去做（`ping` 要几秒），应答做完就排进发件箱，可以不按顺序回。
//! - 写的一侧只有一个，从发件箱里取。应答和错误按先后排队；订阅推送的每个订阅只留最新的一份，客户端读得慢时
//!   旧的直接换成新的，不排队。
//!   日志一条一条地推，每个订阅最多排 [`STREAM_DEPTH`] 条，满了就让推它的任务等着（广播那边自己会丢、会计数）。
//! - 还没写出去的应答（含正在做的调用）到了 [`MAX_PENDING`] 就先不读新的请求：只发不读的客户端撑不大 Core 的内存。
//! - Core 的进程要退出时（停止，或者更新换了程序），订阅了 `state` 的先收到新的状态，然后每条连接收到 `bye`，
//!   最多等 [`BYE_TIMEOUT`] 写出去。节点在进程内重启时连接不断。
//!
//! 这里只管协议：`status`、`ping`、`state` 和订阅在这里答，别的方法（加入网络、改设置……）交给 [`Backend::ask`]。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use i3t_lang::Lang;
use i3t_local::frame;
use i3t_model::local::{
    API, Bye, ByeReason, Call, CoreState, ErrorCode, Failure, HELLO_TIMEOUT_SECS, LOG_BACKLOG_MAX, LiveStatus, LogLine, LogParams,
    MAX_REQUEST_LEN, MAX_RESPONSE_LEN, PING_MAX_COUNT, PingParams, PingReport, Refused, RestartReason, Role, STATUS_DEFAULT_INTERVAL_MS,
    STATUS_INTERVAL_MS, StatusParams, Subscribe, Supervisor, ToClient, ToCore, Unsubscribe, Welcome, cap, method, topic,
};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{AbortHandle, JoinSet};

use super::access::{Access, Identity};
use super::log::{self, LogHub};
use crate::texts::{Texts, texts_in};

/// 同时最多这么多条连接（含还在握手的）。
pub(crate) const MAX_CONNECTIONS: usize = 64;
/// 同一个账户最多这么多条。接受连接时就知道是谁的（Unix）从那时算起，不握手、占着名额的连接也算在它名下。
pub(crate) const MAX_PER_ACCOUNT: usize = 16;
/// 总数里留给 admin（root、Core 自己的账户……）的：别的账户占满了，管理员照样连得上。
pub(crate) const RESERVED_FOR_ADMIN: usize = 8;
/// 还不知道是谁的连接（Windows 上读到握手之前）最多这么多条：连上不握手的占满了它，已经连着的不受影响。
pub(crate) const MAX_UNIDENTIFIED: usize = 16;
/// 同时最多这么多条"连接太多"的拒绝在写；再多的直接断开，不再为它们开任务、等它们读。
const MAX_REFUSING: usize = 8;
/// 一条连接上最多这么多个还没写出去的应答（含正在做的调用）。
const MAX_PENDING: usize = 32;
/// 一条连接上最多这么多个订阅。
const MAX_SUBSCRIPTIONS: usize = 16;
/// 一条一条推的订阅（日志）最多排这么多条没写出去的。
const STREAM_DEPTH: usize = 64;
/// `ping` 的节点最长这么多字节：节点名、全名、虚拟 IP 都远远短于它。
const MAX_PEER_LEN: usize = 255;
/// 告别（和拒绝）最多等这么久写出去，客户端还不读就断开。
pub(crate) const BYE_TIMEOUT: Duration = Duration::from_secs(1);
/// 客户端关了写的一侧之后，最多再等这么久：做完手上的调用、把应答写出去（`join` 要连 controller，最长）。
const LINGER: Duration = Duration::from_secs(60);

/// 取对端身份：拿着连接同步地取出系统给的编号，再（可能要查账户数据库）异步地查清是谁。参数说要不要查所在的组。
pub(crate) type Identify<S> = Box<dyn FnOnce(&S, bool) -> Pin<Box<dyn Future<Output = io::Result<Identity>> + Send>> + Send>;

/// 一个出错的请求：代码和说明。
pub(crate) type Refusal = (ErrorCode, String);

/// 一次要 Core 去做的调用：`status`、`ping`、`state` 之外的方法。角色已经查过了。
pub(crate) struct Asked {
    pub(crate) method: String,
    pub(crate) params: Value,
    /// 谁在调用，记日志用。
    pub(crate) who: String,
    /// 出错的说明用的语言。
    pub(crate) t: &'static Texts,
}

/// Core 能回答的问题。真的那个在 [`daemon`](crate::daemon) 里，测试里是假的。
pub(crate) trait Backend: Send + Sync + 'static {
    /// 运行着的节点现在的样子。节点没有在运行时是 `None`。
    fn status(&self) -> Option<LiveStatus>;
    /// 在到 `peer` 的连接上量 `count` 个往返。节点没有在运行时是 `None`。
    fn ping(&self, peer: String, count: u32) -> impl Future<Output = Option<PingReport>> + Send + 'static;
    /// 别的方法。结果是应答里的 `value`。
    fn ask(&self, asked: Asked) -> impl Future<Output = Result<Value, Refusal>> + Send + 'static;
}

/// 一个 Core 的本机 RPC。
pub(crate) struct Server<B> {
    backend: B,
    /// `[local]` 解析出来的。`local.allow`、`local.deny` 和重读配置时换成新的，已经连着的连接保持握手时定下的角色。
    access: RwLock<Access>,
    version: String,
    supervisor: Option<Supervisor>,
    state: watch::Receiver<CoreState>,
    /// 日志的集散处；没有时不支持订阅 `log`。
    logs: Option<Arc<LogHub>>,
    counts: Arc<Counts>,
    /// 正在写的"连接太多"的拒绝。
    refusing: Arc<Semaphore>,
}

/// 接受连接时就知道的对端：Unix 上内核给的 uid（不用查账户数据库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    /// 和握手之后的 [`Identity::key`] 一样。
    pub(crate) key: String,
    pub(crate) admin: bool,
}

/// 刚接受的连接怎么办。
pub(crate) enum Admission {
    /// 给它一个名额，交给 [`serve`]。
    Admitted(Slot),
    /// 满了：回 `busy`（[`refuse_busy`]）。
    Busy(OwnedSemaphorePermit),
    /// 满了，回 `busy` 的也太多了：直接断开。
    Dropped,
}

/// 开着的连接数。
#[derive(Debug, Default)]
struct Counts {
    open: Mutex<Open>,
    /// 最后一条连接结束时通知。
    idle: Notify,
}

#[derive(Debug, Default)]
struct Open {
    total: usize,
    per_account: HashMap<String, usize>,
    /// 还不知道是谁的。
    unidentified: usize,
}

impl Open {
    /// 记到 `account` 名下，`admin` 不是时不用留给 admin 的名额。`counted` 是这条连接已经算在总数里了。
    fn enter(&mut self, account: &str, admin: bool, counted: bool) -> bool {
        let others = self.total - usize::from(counted);
        let count = self.per_account.get(account).copied().unwrap_or(0);
        if others >= MAX_CONNECTIONS || (!admin && others >= MAX_CONNECTIONS - RESERVED_FOR_ADMIN) || count >= MAX_PER_ACCOUNT {
            return false;
        }
        *self.per_account.entry(account.to_owned()).or_default() += 1;
        true
    }

    fn leave(&mut self, account: &str) {
        if let Some(count) = self.per_account.get_mut(account) {
            *count -= 1;
            if *count == 0 {
                self.per_account.remove(account);
            }
        }
    }
}

/// 一条连接占着的名额，丢弃时还回去。
pub(crate) struct Slot {
    counts: Arc<Counts>,
    account: Option<String>,
}

impl Slot {
    /// 握手之后知道是谁了：记到它名下。接受时已经记过的（同一个账户）不再记；这个账户的连接已经到了上限，或者
    /// 不是 admin 而总数只剩留给 admin 的了，不行。
    fn enter(&mut self, who: &Identity) -> bool {
        let mut open = lock(&self.counts.open);
        match self.account.take() {
            Some(account) if account == who.key => {
                self.account = Some(account);
                return true;
            }
            Some(account) => open.leave(&account),
            None => open.unidentified -= 1,
        }
        if !open.enter(&who.key, who.admin, true) {
            // 还回去的时候按"不知道是谁"还。
            open.unidentified += 1;
            return false;
        }
        self.account = Some(who.key.clone());
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.counts.open);
        open.total -= 1;
        match &self.account {
            Some(account) => open.leave(account),
            None => open.unidentified -= 1,
        }
        let idle = open.total == 0;
        drop(open);
        if idle {
            self.counts.idle.notify_waiters();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<B: Backend> Server<B> {
    pub(crate) fn new(
        backend: B,
        access: Access,
        version: String,
        supervisor: Option<Supervisor>,
        state: watch::Receiver<CoreState>,
    ) -> Self {
        Self {
            backend,
            access: RwLock::new(access),
            version,
            supervisor,
            state,
            logs: None,
            counts: Arc::default(),
            refusing: Arc::new(Semaphore::new(MAX_REFUSING)),
        }
    }

    /// 支持订阅 `log`，日志从 `logs` 来。
    pub(crate) fn with_logs(mut self, logs: Option<Arc<LogHub>>) -> Self {
        self.logs = logs;
        self
    }

    /// 换一份访问规则。之后握手的连接按它来。
    pub(crate) fn set_access(&self, access: Access) {
        *self.access.write().unwrap_or_else(PoisonError::into_inner) = access;
    }

    fn role_of(&self, who: &Identity) -> Option<Role> {
        self.access.read().unwrap_or_else(PoisonError::into_inner).role(who)
    }

    /// 握手时说的可选功能。
    fn caps(&self) -> Vec<String> {
        let mut caps = vec![cap::SUBSCRIBE, cap::SET, cap::JOIN, cap::LOCAL];
        if self.logs.is_some() {
            caps.push(cap::LOG);
        }
        caps.into_iter().map(str::to_owned).collect()
    }

    /// 刚接受的连接占一个名额。`caller` 是接受时就知道的对端（Unix），这时就按账户算：同一个账户最多
    /// [`MAX_PER_ACCOUNT`] 条，不是 admin 的用不了留给 admin 的 [`RESERVED_FOR_ADMIN`] 条。不知道是谁的最多
    /// [`MAX_UNIDENTIFIED`] 条。
    pub(crate) fn admit(&self, caller: Option<&Caller>) -> Admission {
        let mut open = lock(&self.counts.open);
        let admitted = match caller {
            Some(caller) => open.enter(&caller.key, caller.admin, false),
            None if open.total < MAX_CONNECTIONS && open.unidentified < MAX_UNIDENTIFIED => {
                open.unidentified += 1;
                true
            }
            None => false,
        };
        if admitted {
            open.total += 1;
            return Admission::Admitted(Slot { counts: Arc::clone(&self.counts), account: caller.map(|caller| caller.key.clone()) });
        }
        drop(open);
        match Arc::clone(&self.refusing).try_acquire_owned() {
            Ok(permit) => Admission::Busy(permit),
            Err(_) => Admission::Dropped,
        }
    }

    /// 等所有连接结束，最多等 `within`。
    pub(crate) async fn drained(&self, within: Duration) {
        let all_closed = async {
            loop {
                let notified = self.counts.idle.notified();
                tokio::pin!(notified);
                // 先登记再看数：看完之后才结束的那一条也会叫醒它。
                notified.as_mut().enable();
                if lock(&self.counts.open).total == 0 {
                    return;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(within, all_closed).await;
    }

    /// 握手要不要查对端所在的组：`[local]` 里写了组才要。
    fn wants_groups(&self) -> bool {
        self.access.read().unwrap_or_else(PoisonError::into_inner).has_groups()
    }
}

/// 接受连接时就满了（[`Admission::Busy`]）：不等握手，回 `busy` 后断开。
pub(crate) async fn refuse_busy<S: AsyncWrite + Unpin>(mut stream: S, _refusing: OwnedSemaphorePermit) {
    tracing::debug!("本机接口：连接数已到上限，拒绝新连接");
    refuse(&mut stream, ErrorCode::Busy, texts_in(i3t_lang::current()).rpc.busy.to_owned(), None).await;
}

/// 接受了的连接：按 [`Server::admit`] 的结果服务它、回 `busy`，或者直接断开。
pub(crate) fn dispatch<B, S>(
    server: &Arc<Server<B>>,
    connections: &mut JoinSet<()>,
    stream: S,
    caller: Option<&Caller>,
    identify: Identify<S>,
) where
    B: Backend,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match server.admit(caller) {
        Admission::Admitted(slot) => {
            connections.spawn(serve(Arc::clone(server), stream, slot, identify));
        }
        Admission::Busy(permit) => {
            connections.spawn(refuse_busy(stream, permit));
        }
        Admission::Dropped => tracing::debug!("本机接口：连接数已到上限，拒绝的也太多，直接断开"),
    }
}

/// 服务一条连接，直到任何一方断开或者 Core 告别。`slot` 是 [`Server::admit`] 给的名额。
pub(crate) async fn serve<B, S>(server: Arc<Server<B>>, mut stream: S, mut slot: Slot, identify: Identify<S>)
where
    B: Backend,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let system = texts_in(i3t_lang::current());
    let first = match tokio::time::timeout(Duration::from_secs(HELLO_TIMEOUT_SECS), frame::read(&mut stream, MAX_REQUEST_LEN)).await {
        Ok(Ok(Some(first))) => first,
        Ok(Ok(None)) => return,
        Ok(Err(error)) => {
            tracing::debug!(%error, "本机接口：读握手失败，断开");
            return;
        }
        Err(_) => {
            tracing::debug!("本机接口：连上之后 {HELLO_TIMEOUT_SECS} 秒内没有握手，断开");
            return;
        }
    };
    let Ok(ToCore::Hello(hello)) = serde_json::from_slice::<ToCore>(&first) else {
        refuse(&mut stream, ErrorCode::BadRequest, system.rpc.hello_first.to_owned(), None).await;
        return;
    };
    let t = texts_in(hello.lang.as_deref().map_or_else(i3t_lang::current, Lang::from_tag));
    // 客户端自己说的名字，谁都能写：进日志之前截短、去掉控制字符，免得一行日志被它写成好几行。
    let client = printable(&hello.client);
    let wants_groups = server.wants_groups();
    let who = match identify(&stream, wants_groups).await {
        Ok(who) => who,
        // 发完握手就断开的客户端：系统已经说不出它是谁了。
        Err(error) if error.kind() == io::ErrorKind::NotConnected => return,
        Err(error) => {
            tracing::warn!(%error, client = %client, "本机接口：取不到对端的身份，拒绝连接");
            refuse(&mut stream, ErrorCode::Internal, t.rpc.identity.to_owned(), None).await;
            return;
        }
    };
    let Some(role) = server.role_of(&who) else {
        tracing::warn!(who = %who.display, client = %client, "本机接口：拒绝了没有获准的账户（可用 i3t local allow 授权）");
        refuse(&mut stream, ErrorCode::Unauthorized, (t.rpc.unauthorized)(&who.display), None).await;
        return;
    };
    if hello.api != API {
        tracing::info!(who = %who.display, client = %client, api = hello.api, "本机接口：客户端的接口版本不兼容");
        refuse(&mut stream, ErrorCode::ApiMismatch, (t.rpc.api_mismatch)(hello.api, API), Some(API)).await;
        return;
    }
    if !slot.enter(&who) {
        tracing::info!(who = %who.display, "本机接口：这个账户的连接数已到上限 {MAX_PER_ACCOUNT}，或者只剩留给管理员的名额");
        refuse(&mut stream, ErrorCode::Busy, t.rpc.busy.to_owned(), None).await;
        return;
    }
    let state = server.state.borrow().clone();
    let welcome = ToClient::Welcome(Welcome {
        api: API,
        version: server.version.clone(),
        caps: server.caps(),
        role,
        state,
        supervisor: server.supervisor,
    });
    let Ok(welcome) = frame::encode(&welcome, MAX_RESPONSE_LEN) else { return };
    if frame::write(&mut stream, &welcome).await.is_err() {
        return;
    }
    tracing::debug!(who = %who.display, ?role, client = %client, "本机接口：已连接");

    let (reader, writer) = tokio::io::split(stream);
    let session = Arc::new(Session {
        server: Arc::clone(&server),
        role,
        who,
        t,
        outbox: Outbox::default(),
        busy: Mutex::default(),
        state_subscriptions: Mutex::default(),
        permits: Arc::new(Semaphore::new(MAX_PENDING)),
    });
    let writing = write_out(writer, &session.outbox);
    let reading = Arc::clone(&session).read_loop(reader);
    let mut states = server.state.clone();
    let closing = async move {
        loop {
            if let Some(reason) = bye_reason(&states.borrow_and_update()) {
                return reason;
            }
            if states.changed().await.is_err() {
                return ByeReason::Stopping;
            }
        }
    };
    tokio::pin!(writing, reading);
    tokio::select! {
        written = &mut writing => {
            if let Err(error) = written {
                tracing::debug!(who = %session.who.display, %error, "本机接口：写应答失败，断开");
            }
        }
        () = &mut reading => {}
        reason = closing => {
            session.farewell(reason);
            let _ = tokio::time::timeout(BYE_TIMEOUT, &mut writing).await;
        }
    }
    tracing::debug!(who = %session.who.display, "本机接口：连接结束");
}

/// 客户端名字最多记这么多个字符。
const MAX_CLIENT_NAME: usize = 64;

/// `text` 写进日志的样子：最多 [`MAX_CLIENT_NAME`] 个字符，控制字符（换行、终端的转义……）写成转义。
fn printable(text: &str) -> String {
    let mut shown: String =
        text.chars().take(MAX_CLIENT_NAME).flat_map(|c| if c.is_control() { c.escape_default().collect() } else { vec![c] }).collect();
    if text.chars().nth(MAX_CLIENT_NAME).is_some() {
        shown.push('…');
    }
    shown
}

/// 这个阶段要不要向客户端告别：只有进程要退出时才要。节点在进程内重启（改了设置、刚加入……）时连接留着。
fn bye_reason(state: &CoreState) -> Option<ByeReason> {
    match state {
        CoreState::Stopping => Some(ByeReason::Stopping),
        CoreState::Restarting { reason: RestartReason::Update } => Some(ByeReason::Restarting),
        _ => None,
    }
}

/// 回 `refused` 后断开。
async fn refuse<S: AsyncWrite + Unpin>(stream: &mut S, code: ErrorCode, message: String, api: Option<u32>) {
    let Ok(frame) = frame::encode(&ToClient::Refused(Refused { code, message, api }), MAX_RESPONSE_LEN) else { return };
    let _ = tokio::time::timeout(BYE_TIMEOUT, async {
        frame::write(stream, &frame).await?;
        stream.shutdown().await
    })
    .await;
}

/// 握手之后的一条连接。
struct Session<B> {
    server: Arc<Server<B>>,
    role: Role,
    who: Identity,
    /// 错误说明用的语言。
    t: &'static Texts,
    outbox: Outbox,
    /// 还没有结束的调用和订阅的 `id`。
    busy: Mutex<HashSet<u64>>,
    /// 订阅了 `state` 的 `id`：告别之前先把新的状态推给它们。
    state_subscriptions: Mutex<HashSet<u64>>,
    /// 还没写出去的应答的名额。
    permits: Arc<Semaphore>,
}

impl<B: Backend> Session<B> {
    async fn read_loop<R: AsyncRead + Unpin>(self: Arc<Self>, mut reader: R) {
        // 调用和订阅的任务：这条连接结束时随它们一起丢弃。
        let mut tasks = JoinSet::new();
        let mut subscriptions: HashMap<u64, AbortHandle> = HashMap::new();
        loop {
            // 先占一个名额再读。
            let Ok(permit) = Arc::clone(&self.permits).acquire_owned().await else { return };
            let frame = match frame::read(&mut reader, MAX_REQUEST_LEN).await {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    // 客户端只关了写的一侧（发完请求就半关闭的脚本）：订阅不再推，手上的调用做完、应答写出去再断开。
                    // 整条连接都断了的话写应答会失败，连接随之结束，不会等到这里。
                    drop(permit);
                    for task in subscriptions.into_values() {
                        task.abort();
                    }
                    let _ = tokio::time::timeout(LINGER, async {
                        while tasks.join_next().await.is_some() {}
                        // 名额都回来了：没有还没写出去的应答。
                        let _ = self.permits.acquire_many(u32::try_from(MAX_PENDING).unwrap_or(u32::MAX)).await;
                    })
                    .await;
                    return;
                }
                Err(error) => {
                    tracing::debug!(who = %self.who.display, %error, "本机接口：读请求失败，断开");
                    return;
                }
            };
            while tasks.try_join_next().is_some() {}
            match self.parse(&frame) {
                Err(failure) => self.send(&ToClient::Error(failure), permit),
                Ok(ToCore::Hello(_)) => self.fail(None, (ErrorCode::BadRequest, self.t.rpc.hello_again.to_owned()), permit),
                Ok(ToCore::Call(call)) => self.call(call, permit, &mut tasks),
                Ok(ToCore::Subscribe(subscribe)) => {
                    let id = subscribe.id;
                    match self.subscribe(subscribe, subscriptions.len(), &mut tasks) {
                        Ok(task) => {
                            subscriptions.insert(id, task);
                        }
                        Err(refusal) => self.fail(Some(id), refusal, permit),
                    }
                }
                Ok(ToCore::Unsubscribe(Unsubscribe { id })) => {
                    if let Some(task) = subscriptions.remove(&id) {
                        task.abort();
                        lock(&self.state_subscriptions).remove(&id);
                        self.outbox.forget(id);
                        self.release(id);
                    }
                }
            }
        }
    }

    /// 读懂一帧。读不懂时是要回的错误。
    fn parse(&self, frame: &[u8]) -> Result<ToCore, Failure> {
        let rpc = &self.t.rpc;
        let bad_frame = || Failure { id: None, code: ErrorCode::BadFrame, message: rpc.bad_frame.to_owned(), state: None };
        let value: Value = serde_json::from_slice(frame).map_err(|_| bad_frame())?;
        let Some(kind) = value.get("type").and_then(Value::as_str).map(str::to_owned) else { return Err(bad_frame()) };
        let id = value.get("id").and_then(Value::as_u64);
        if !ToCore::TYPES.contains(&kind.as_str()) {
            return Err(Failure { id, code: ErrorCode::UnknownMessage, message: (rpc.unknown_message)(&kind), state: None });
        }
        serde_json::from_value(value).map_err(|error| Failure {
            id,
            code: ErrorCode::BadRequest,
            message: (rpc.bad_request)(&error.to_string()),
            state: None,
        })
    }

    fn call(self: &Arc<Self>, call: Call, permit: OwnedSemaphorePermit, tasks: &mut JoinSet<()>) {
        let Call { id, method, params } = call;
        let rpc = &self.t.rpc;
        let Some(needed) = method::role(&method) else {
            return self.fail(Some(id), (ErrorCode::UnknownMethod, (rpc.unknown_method)(&method)), permit);
        };
        if !self.role.allows(needed) {
            return self.fail(Some(id), (ErrorCode::Unauthorized, (rpc.forbidden)(&method)), permit);
        }
        if !self.claim(id) {
            return self.fail(Some(id), (ErrorCode::BadRequest, (rpc.id_in_use)(id)), permit);
        }
        let session = Arc::clone(self);
        tasks.spawn(async move {
            let outcome = session.answer(id, &method, params).await;
            // 先放开 `id` 再排进发件箱：客户端收到结果之后马上用同一个 `id` 也不算重复。
            session.release(id);
            match outcome {
                Ok(frame) => session.outbox.push(frame, permit),
                Err(refusal) => session.fail(Some(id), refusal, permit),
            }
        });
    }

    /// 做一次调用，结果写成一整帧。
    async fn answer(&self, id: u64, method: &str, params: Value) -> Result<Vec<u8>, Refusal> {
        let rpc = &self.t.rpc;
        match method {
            method::STATUS => match self.server.backend.status() {
                Some(status) => self.result(id, &status),
                None => Err(self.wrong_state(method)),
            },
            method::STATE => {
                let state = self.server.state.borrow().clone();
                self.result(id, &state)
            }
            method::PING => {
                let params: PingParams =
                    serde_json::from_value(params).map_err(|error| (ErrorCode::BadRequest, (rpc.bad_request)(&error.to_string())))?;
                if !(1..=PING_MAX_COUNT).contains(&params.count) {
                    return Err((ErrorCode::BadRequest, (rpc.ping_count)(PING_MAX_COUNT)));
                }
                if params.peer.trim().is_empty() || params.peer.len() > MAX_PEER_LEN {
                    return Err((ErrorCode::BadRequest, (self.t.bad_peer)(&params.peer)));
                }
                tracing::info!(who = %self.who.display, peer = %params.peer, count = params.count, "本机接口：ping");
                match self.server.backend.ping(params.peer, params.count).await {
                    Some(report) => self.result(id, &report),
                    None => Err(self.wrong_state(method)),
                }
            }
            other => {
                let asked = Asked { method: other.to_owned(), params, who: self.who.display.clone(), t: self.t };
                let value = self.server.backend.ask(asked).await?;
                self.result(id, &value)
            }
        }
    }

    /// 这个方法在 Core 现在的阶段用不了。
    fn wrong_state(&self, method: &str) -> Refusal {
        (ErrorCode::WrongState, (self.t.rpc.wrong_state)(method, self.server.state.borrow().spelling()))
    }

    fn result<T: Serialize>(&self, id: u64, value: &T) -> Result<Vec<u8>, Refusal> {
        #[derive(Serialize)]
        #[serde(tag = "type", rename = "result")]
        struct Out<'a, T> {
            id: u64,
            value: &'a T,
        }
        frame::encode(&Out { id, value }, MAX_RESPONSE_LEN).map_err(|error| {
            tracing::warn!(%error, "本机接口：应答无法写成一帧");
            (ErrorCode::Internal, (self.t.rpc.internal)(&error.to_string()))
        })
    }

    /// 开始一个订阅，返回推送它的任务。
    fn subscribe(self: &Arc<Self>, subscribe: Subscribe, open: usize, tasks: &mut JoinSet<()>) -> Result<AbortHandle, Refusal> {
        let Subscribe { id, topic, params } = subscribe;
        let rpc = &self.t.rpc;
        let Some(needed) = topic::role(&topic) else {
            return Err((ErrorCode::UnknownTopic, (rpc.unknown_topic)(&topic)));
        };
        if !self.role.allows(needed) {
            return Err((ErrorCode::Unauthorized, (rpc.forbidden)(&topic)));
        }
        if open >= MAX_SUBSCRIPTIONS {
            return Err((ErrorCode::BadRequest, (rpc.too_many_subscriptions)(MAX_SUBSCRIPTIONS)));
        }
        if topic == topic::LOG {
            return self.subscribe_log(id, params, tasks);
        }
        let every = if topic == topic::STATUS {
            let params: StatusParams = if params.is_null() {
                StatusParams::default()
            } else {
                serde_json::from_value(params).map_err(|error| (ErrorCode::BadRequest, (rpc.bad_request)(&error.to_string())))?
            };
            let ms = params.interval_ms.unwrap_or(STATUS_DEFAULT_INTERVAL_MS);
            if !STATUS_INTERVAL_MS.contains(&ms) {
                return Err((ErrorCode::BadRequest, (rpc.interval)(*STATUS_INTERVAL_MS.start(), *STATUS_INTERVAL_MS.end())));
            }
            Some(Duration::from_millis(ms))
        } else {
            None
        };
        if !self.claim(id) {
            return Err((ErrorCode::BadRequest, (rpc.id_in_use)(id)));
        }
        let session = Arc::clone(self);
        Ok(match every {
            Some(every) => tasks.spawn(session.push_status(id, every)),
            None => {
                lock(&self.state_subscriptions).insert(id);
                tasks.spawn(session.push_state(id))
            }
        })
    }

    /// 开始订阅日志。
    fn subscribe_log(self: &Arc<Self>, id: u64, params: Value, tasks: &mut JoinSet<()>) -> Result<AbortHandle, Refusal> {
        let rpc = &self.t.rpc;
        let Some(logs) = &self.server.logs else {
            return Err((ErrorCode::UnknownTopic, (rpc.unknown_topic)(topic::LOG)));
        };
        let params: LogParams = if params.is_null() {
            LogParams::default()
        } else {
            serde_json::from_value(params).map_err(|error| (ErrorCode::BadRequest, (rpc.bad_request)(&error.to_string())))?
        };
        let level = params.level.as_deref().unwrap_or("info");
        let Some(finest) = log::rank(level) else {
            return Err((ErrorCode::BadRequest, (rpc.log_level)(level)));
        };
        if !self.claim(id) {
            return Err((ErrorCode::BadRequest, (rpc.id_in_use)(id)));
        }
        tracing::info!(who = %self.who.display, level, "本机接口：订阅日志");
        let (backlog, live) = logs.subscribe(params.backlog.unwrap_or(0).min(LOG_BACKLOG_MAX));
        Ok(tasks.spawn(Arc::clone(self).push_log(id, finest, backlog, live)))
    }

    async fn push_status(self: Arc<Self>, id: u64, every: Duration) {
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            // 节点没有在运行时不推：客户端从 `state` 知道它在哪个阶段，回到 `running` 之后接着推。
            if let Some(status) = self.server.backend.status() {
                self.event(id, topic::STATUS, &status);
            }
        }
    }

    /// 先补发 `backlog`，然后推之后的每一条。客户端读得慢时在 [`Outbox::stream`] 上等着，落下的由广播丢掉，
    /// 丢了几条写在下一条里。
    async fn push_log(
        self: Arc<Self>,
        id: u64,
        finest: u8,
        backlog: Vec<Arc<LogLine>>,
        mut live: tokio::sync::broadcast::Receiver<Arc<LogLine>>,
    ) {
        let wanted = |line: &LogLine| log::rank(&line.level).is_some_and(|rank| rank <= finest);
        for line in backlog.iter().filter(|line| wanted(line)) {
            self.log_line(id, line, 0).await;
        }
        let mut dropped = 0;
        loop {
            match live.recv().await {
                Ok(line) if wanted(&line) => {
                    self.log_line(id, &line, std::mem::take(&mut dropped)).await;
                }
                Ok(_) => {}
                Err(RecvError::Lagged(missed)) => dropped += missed,
                Err(RecvError::Closed) => return,
            }
        }
    }

    async fn log_line(&self, id: u64, line: &LogLine, dropped: u64) {
        #[derive(Serialize)]
        #[serde(tag = "type", rename = "event")]
        struct Out<'a> {
            id: u64,
            topic: &'a str,
            value: LogLine,
        }
        let value = LogLine { dropped, ..line.clone() };
        // 写不成一帧的不推，也不记日志：记了又是一条要推的日志。
        if let Ok(frame) = frame::encode(&Out { id, topic: topic::LOG, value }, MAX_RESPONSE_LEN) {
            self.outbox.stream(id, frame).await;
        }
    }

    async fn push_state(self: Arc<Self>, id: u64) {
        let mut states = self.server.state.clone();
        loop {
            let state = states.borrow_and_update().clone();
            // 要告别的状态由 `farewell` 推，保证在 `bye` 之前、只推一次。
            if bye_reason(&state).is_some() {
                return;
            }
            self.event(id, topic::STATE, &state);
            if states.changed().await.is_err() {
                return;
            }
        }
    }

    /// 订阅 `id` 的最新一份。
    fn event<T: Serialize>(&self, id: u64, topic: &str, value: &T) {
        #[derive(Serialize)]
        #[serde(tag = "type", rename = "event")]
        struct Out<'a, T> {
            id: u64,
            topic: &'a str,
            value: &'a T,
        }
        match frame::encode(&Out { id, topic, value }, MAX_RESPONSE_LEN) {
            Ok(frame) => self.outbox.replace(id, frame),
            Err(error) => tracing::warn!(topic, %error, "本机接口：推送的内容无法写成一帧"),
        }
    }

    /// 告别：订阅了 `state` 的先收到新的状态，然后是 `bye`。
    fn farewell(&self, reason: ByeReason) {
        let state = self.server.state.borrow().clone();
        let subscribed: Vec<u64> = lock(&self.state_subscriptions).iter().copied().collect();
        for id in subscribed {
            self.event(id, topic::STATE, &state);
        }
        match frame::encode(&ToClient::Bye(Bye { reason }), MAX_RESPONSE_LEN) {
            Ok(bye) => self.outbox.close(bye),
            Err(error) => tracing::warn!(%error, "本机接口：告别无法写成一帧"),
        }
    }

    fn claim(&self, id: u64) -> bool {
        lock(&self.busy).insert(id)
    }

    fn release(&self, id: u64) {
        lock(&self.busy).remove(&id);
    }

    fn fail(&self, id: Option<u64>, (code, message): Refusal, permit: OwnedSemaphorePermit) {
        // 阶段不对时带上现在的阶段：客户端据此说清楚该先做什么。
        let state = (code == ErrorCode::WrongState).then(|| self.server.state.borrow().clone());
        self.send(&ToClient::Error(Failure { id, code, message, state }), permit);
    }

    fn send(&self, message: &ToClient, permit: OwnedSemaphorePermit) {
        match frame::encode(message, MAX_RESPONSE_LEN) {
            Ok(frame) => self.outbox.push(frame, permit),
            Err(error) => tracing::warn!(%error, "本机接口：应答无法写成一帧"),
        }
    }
}

/// 一条连接要写出去的东西。
#[derive(Default)]
struct Outbox {
    pending: Mutex<Pending>,
    wake: Notify,
    /// 一条一条推的订阅写出去一条时通知：等着排队的可以再放一条。
    room: Notify,
}

#[derive(Default)]
struct Pending {
    /// 应答和错误，按先后；各自占着一个名额，写出去之后还回去。
    queue: VecDeque<(Vec<u8>, OwnedSemaphorePermit)>,
    /// 每个订阅最新的一份推送。
    latest: BTreeMap<u64, Vec<u8>>,
    /// 一条一条推的订阅（日志）还没写出去的，每个订阅最多 [`STREAM_DEPTH`] 条。
    streams: BTreeMap<u64, VecDeque<Vec<u8>>>,
    /// 上一条是哪个订阅的：几个订阅轮流写，不总是先写编号小的。
    last_stream: u64,
    /// 告别；有了它之后不再收新的东西。
    bye: Option<Vec<u8>>,
    closed: bool,
}

/// 写的一侧下一步做什么。
enum Next {
    Frame(Vec<u8>, Option<OwnedSemaphorePermit>),
    /// 最后一帧：写完就关。
    Last(Vec<u8>),
    Wait,
}

impl Outbox {
    fn push(&self, frame: Vec<u8>, permit: OwnedSemaphorePermit) {
        let mut pending = lock(&self.pending);
        if !pending.closed {
            pending.queue.push_back((frame, permit));
        }
        drop(pending);
        self.wake.notify_one();
    }

    fn replace(&self, id: u64, frame: Vec<u8>) {
        let mut pending = lock(&self.pending);
        if !pending.closed {
            pending.latest.insert(id, frame);
        }
        drop(pending);
        self.wake.notify_one();
    }

    /// 给订阅 `id` 排上一条，一条也不丢：排满了就等写的一侧写出去。连接要结束时直接返回。
    async fn stream(&self, id: u64, frame: Vec<u8>) {
        let mut frame = Some(frame);
        loop {
            let room = self.room.notified();
            tokio::pin!(room);
            // 先登记再看：看完之后才腾出来的位置也会叫醒它。
            room.as_mut().enable();
            {
                let mut pending = lock(&self.pending);
                if pending.closed {
                    return;
                }
                let queue = pending.streams.entry(id).or_default();
                if queue.len() < STREAM_DEPTH {
                    queue.extend(frame.take());
                    drop(pending);
                    self.wake.notify_one();
                    return;
                }
            }
            room.await;
        }
    }

    fn forget(&self, id: u64) {
        let mut pending = lock(&self.pending);
        pending.latest.remove(&id);
        pending.streams.remove(&id);
    }

    fn close(&self, bye: Vec<u8>) {
        let mut pending = lock(&self.pending);
        pending.closed = true;
        // 还没写出去的日志不写了：告别只等一会儿，先写应答和最新的状态，再写告别。
        pending.streams.clear();
        pending.bye = Some(bye);
        drop(pending);
        self.wake.notify_one();
        self.room.notify_waiters();
    }

    fn next(&self) -> Next {
        let mut pending = lock(&self.pending);
        if let Some((frame, permit)) = pending.queue.pop_front() {
            return Next::Frame(frame, Some(permit));
        }
        if let Some((_, frame)) = pending.latest.pop_first() {
            return Next::Frame(frame, None);
        }
        let last = pending.last_stream;
        let waiting = |(&id, queue): (&u64, &VecDeque<Vec<u8>>)| (!queue.is_empty()).then_some(id);
        let turn = pending.streams.range(last.saturating_add(1)..).find_map(waiting).or_else(|| pending.streams.iter().find_map(waiting));
        if let Some(id) = turn
            && let Some(frame) = pending.streams.get_mut(&id).and_then(VecDeque::pop_front)
        {
            pending.last_stream = id;
            drop(pending);
            self.room.notify_waiters();
            return Next::Frame(frame, None);
        }
        match pending.bye.take() {
            Some(bye) => Next::Last(bye),
            None => Next::Wait,
        }
    }
}

/// 写的一侧：从发件箱里取，写到客户端，直到写完告别或者写失败。
async fn write_out<W: AsyncWrite + Unpin>(mut writer: W, outbox: &Outbox) -> io::Result<()> {
    loop {
        match outbox.next() {
            Next::Frame(frame, permit) => {
                frame::write(&mut writer, &frame).await?;
                drop(permit);
            }
            Next::Last(frame) => {
                frame::write(&mut writer, &frame).await?;
                return writer.shutdown().await;
            }
            // 只有一个取的人：`notify_one` 在没有人等的时候留下一个许可，检查完再等也不会错过。
            Next::Wait => outbox.wake.notified().await,
        }
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
