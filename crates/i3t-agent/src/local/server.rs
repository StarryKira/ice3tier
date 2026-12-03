//! 本机 RPC 的服务端（Core 一侧）：握手、授权、分发调用、推送订阅、告别。消息见 [`i3t_model::local`]。
//!
//! 和平台无关：监听和取对端身份在 `unix`、`windows` 里，这里只要一条能读能写的连接。每条连接：
//!
//! - 读的一侧按顺序读请求，调用交给各自的任务去做（`ping` 要几秒），应答做完就排进发件箱，可以不按顺序回。
//! - 写的一侧只有一个，从发件箱里取。应答和错误按先后排队；订阅推送的每个订阅只留最新的一份，客户端读得慢时
//!   旧的直接换成新的，不排队。
//! - 还没写出去的应答（含正在做的调用）到了 [`MAX_PENDING`] 就先不读新的请求：只发不读的客户端撑不大 Core 的内存。
//! - Core 停止或者要重启时，订阅了 `state` 的先收到新的状态，然后每条连接收到 `bye`，最多等 [`BYE_TIMEOUT`] 写出去。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use i3t_lang::Lang;
use i3t_local::frame;
use i3t_model::local::{
    API, Bye, ByeReason, Call, CoreState, ErrorCode, Failure, HELLO_TIMEOUT_SECS, LiveStatus, MAX_REQUEST_LEN, MAX_RESPONSE_LEN,
    PING_MAX_COUNT, PingParams, PingReport, Refused, Role, STATUS_DEFAULT_INTERVAL_MS, STATUS_INTERVAL_MS, StatusParams, Subscribe,
    Supervisor, ToClient, ToCore, Unsubscribe, Welcome, cap, method, topic,
};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{AbortHandle, JoinSet};

use super::access::{Access, Identity};
use crate::texts::{Texts, texts_in};

/// 同时最多这么多条连接（含还在握手的）。
pub(crate) const MAX_CONNECTIONS: usize = 64;
/// 同一个账户最多这么多条。
pub(crate) const MAX_PER_ACCOUNT: usize = 16;
/// 一条连接上最多这么多个还没写出去的应答（含正在做的调用）。
const MAX_PENDING: usize = 32;
/// 一条连接上最多这么多个订阅。
const MAX_SUBSCRIPTIONS: usize = 16;
/// `ping` 的节点最长这么多字节：节点名、全名、虚拟 IP 都远远短于它。
const MAX_PEER_LEN: usize = 255;
/// 告别（和拒绝）最多等这么久写出去，客户端还不读就断开。
pub(crate) const BYE_TIMEOUT: Duration = Duration::from_secs(1);

/// 取对端身份：拿着连接同步地取出系统给的编号，再（可能要查账户数据库）异步地查清是谁。参数说要不要查所在的组。
pub(crate) type Identify<S> = Box<dyn FnOnce(&S, bool) -> Pin<Box<dyn Future<Output = io::Result<Identity>> + Send>> + Send>;

/// Core 能回答的问题。运行着的节点是一种，测试里是假的。
pub(crate) trait Backend: Send + Sync + 'static {
    fn status(&self) -> LiveStatus;
    fn ping(&self, peer: String, count: u32) -> impl Future<Output = PingReport> + Send + 'static;
}

/// 一个 Core 的本机 RPC。
pub(crate) struct Server<B> {
    backend: B,
    access: Access,
    version: String,
    supervisor: Option<Supervisor>,
    state: watch::Receiver<CoreState>,
    counts: Arc<Counts>,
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
}

/// 一条连接占着的名额，丢弃时还回去。
pub(crate) struct Slot {
    counts: Arc<Counts>,
    account: Option<String>,
}

impl Slot {
    /// 记到 `account` 名下；这个账户已经有 [`MAX_PER_ACCOUNT`] 条时不行。
    fn enter(&mut self, account: &str) -> bool {
        let mut open = lock(&self.counts.open);
        let count = open.per_account.entry(account.to_owned()).or_default();
        if *count >= MAX_PER_ACCOUNT {
            return false;
        }
        *count += 1;
        self.account = Some(account.to_owned());
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.counts.open);
        open.total -= 1;
        if let Some(account) = &self.account
            && let Some(count) = open.per_account.get_mut(account)
        {
            *count -= 1;
            if *count == 0 {
                open.per_account.remove(account);
            }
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
        Self { backend, access, version, supervisor, state, counts: Arc::default() }
    }

    /// 刚接受的连接占一个名额；已经有 [`MAX_CONNECTIONS`] 条时是 `None`。
    pub(crate) fn admit(&self) -> Option<Slot> {
        let mut open = lock(&self.counts.open);
        if open.total >= MAX_CONNECTIONS {
            return None;
        }
        open.total += 1;
        Some(Slot { counts: Arc::clone(&self.counts), account: None })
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
        self.access.has_groups()
    }
}

/// 服务一条连接，直到任何一方断开或者 Core 告别。`slot` 是 [`Server::admit`] 给的名额，没有时回 `busy` 后断开。
pub(crate) async fn serve<B, S>(server: Arc<Server<B>>, mut stream: S, slot: Option<Slot>, identify: Identify<S>)
where
    B: Backend,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let system = texts_in(i3t_lang::current());
    let Some(mut slot) = slot else {
        tracing::debug!("本机接口：连接数已到上限 {MAX_CONNECTIONS}，拒绝新连接");
        refuse(&mut stream, ErrorCode::Busy, system.rpc.busy.to_owned(), None).await;
        return;
    };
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
    let wants_groups = server.wants_groups();
    let who = match identify(&stream, wants_groups).await {
        Ok(who) => who,
        // 发完握手就断开的客户端：系统已经说不出它是谁了。
        Err(error) if error.kind() == io::ErrorKind::NotConnected => return,
        Err(error) => {
            tracing::warn!(%error, client = %hello.client, "本机接口：取不到对端的身份，拒绝连接");
            refuse(&mut stream, ErrorCode::Internal, t.rpc.identity.to_owned(), None).await;
            return;
        }
    };
    let Some(role) = server.access.role(&who) else {
        tracing::warn!(who = %who.display, client = %hello.client, "本机接口：拒绝了没有获准的账户（可用 i3t local allow 授权）");
        refuse(&mut stream, ErrorCode::Unauthorized, (t.rpc.unauthorized)(&who.display), None).await;
        return;
    };
    if hello.api != API {
        tracing::info!(who = %who.display, client = %hello.client, api = hello.api, "本机接口：客户端的接口版本不兼容");
        refuse(&mut stream, ErrorCode::ApiMismatch, (t.rpc.api_mismatch)(hello.api, API), Some(API)).await;
        return;
    }
    if !slot.enter(&who.key) {
        tracing::info!(who = %who.display, "本机接口：这个账户的连接数已到上限 {MAX_PER_ACCOUNT}");
        refuse(&mut stream, ErrorCode::Busy, t.rpc.busy.to_owned(), None).await;
        return;
    }
    let state = *server.state.borrow();
    let welcome = ToClient::Welcome(Welcome {
        api: API,
        version: server.version.clone(),
        caps: vec![cap::SUBSCRIBE.to_owned()],
        role,
        state,
        supervisor: server.supervisor,
    });
    let Ok(welcome) = frame::encode(&welcome, MAX_RESPONSE_LEN) else { return };
    if frame::write(&mut stream, &welcome).await.is_err() {
        return;
    }
    tracing::debug!(who = %who.display, ?role, client = %hello.client, "本机接口：已连接");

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
            if let Some(reason) = bye_reason(*states.borrow_and_update()) {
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

/// 这个状态要不要向客户端告别。
fn bye_reason(state: CoreState) -> Option<ByeReason> {
    match state {
        CoreState::Stopping => Some(ByeReason::Stopping),
        CoreState::Restarting { .. } => Some(ByeReason::Restarting),
        CoreState::Running | CoreState::Unjoined | CoreState::Revoked | CoreState::Rejected | CoreState::Unknown => None,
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

/// 一个出错的请求：代码和说明。
type Refusal = (ErrorCode, String);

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
                Ok(None) => return,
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
        let bad_frame = || Failure { id: None, code: ErrorCode::BadFrame, message: rpc.bad_frame.to_owned() };
        let value: Value = serde_json::from_slice(frame).map_err(|_| bad_frame())?;
        let Some(kind) = value.get("type").and_then(Value::as_str).map(str::to_owned) else { return Err(bad_frame()) };
        let id = value.get("id").and_then(Value::as_u64);
        if !ToCore::TYPES.contains(&kind.as_str()) {
            return Err(Failure { id, code: ErrorCode::UnknownMessage, message: (rpc.unknown_message)(&kind) });
        }
        serde_json::from_value(value).map_err(|error| Failure {
            id,
            code: ErrorCode::BadRequest,
            message: (rpc.bad_request)(&error.to_string()),
        })
    }

    fn call(self: &Arc<Self>, call: Call, permit: OwnedSemaphorePermit, tasks: &mut JoinSet<()>) {
        let Call { id, method, params } = call;
        let rpc = &self.t.rpc;
        let needed = match method.as_str() {
            method::STATUS | method::PING | method::STATE => Role::Reader,
            _ => return self.fail(Some(id), (ErrorCode::UnknownMethod, (rpc.unknown_method)(&method)), permit),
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
            method::STATUS => self.result(id, &self.server.backend.status()),
            method::STATE => {
                let state = *self.server.state.borrow();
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
                let report = self.server.backend.ping(params.peer, params.count).await;
                self.result(id, &report)
            }
            other => Err((ErrorCode::UnknownMethod, (rpc.unknown_method)(other))),
        }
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
        let needed = match topic.as_str() {
            topic::STATUS | topic::STATE => Role::Reader,
            _ => return Err((ErrorCode::UnknownTopic, (rpc.unknown_topic)(&topic))),
        };
        if !self.role.allows(needed) {
            return Err((ErrorCode::Unauthorized, (rpc.forbidden)(&topic)));
        }
        if open >= MAX_SUBSCRIPTIONS {
            return Err((ErrorCode::BadRequest, (rpc.too_many_subscriptions)(MAX_SUBSCRIPTIONS)));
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

    async fn push_status(self: Arc<Self>, id: u64, every: Duration) {
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let status = self.server.backend.status();
            self.event(id, topic::STATUS, &status);
        }
    }

    async fn push_state(self: Arc<Self>, id: u64) {
        let mut states = self.server.state.clone();
        loop {
            let state = *states.borrow_and_update();
            // 要告别的状态由 `farewell` 推，保证在 `bye` 之前、只推一次。
            if bye_reason(state).is_some() {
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
        let state = *self.server.state.borrow();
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
        self.send(&ToClient::Error(Failure { id, code, message }), permit);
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
}

#[derive(Default)]
struct Pending {
    /// 应答和错误，按先后；各自占着一个名额，写出去之后还回去。
    queue: VecDeque<(Vec<u8>, OwnedSemaphorePermit)>,
    /// 每个订阅最新的一份推送。
    latest: BTreeMap<u64, Vec<u8>>,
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

    fn forget(&self, id: u64) {
        lock(&self.pending).latest.remove(&id);
    }

    fn close(&self, bye: Vec<u8>) {
        let mut pending = lock(&self.pending);
        pending.closed = true;
        pending.bye = Some(bye);
        drop(pending);
        self.wake.notify_one();
    }

    fn next(&self) -> Next {
        let mut pending = lock(&self.pending);
        if let Some((frame, permit)) = pending.queue.pop_front() {
            return Next::Frame(frame, Some(permit));
        }
        if let Some((_, frame)) = pending.latest.pop_first() {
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
