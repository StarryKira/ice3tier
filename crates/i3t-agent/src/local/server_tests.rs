use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use i3t_local::{CallError, Client, Greeting, OpenError};
use i3t_model::local::{PingOutcome, PingPeer};
use serde_json::json;
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;

use super::*;

/// 假的 Core：状态里的 `uptime_secs` 每问一次加一，`ping` 照着参数回；`down` 时节点算作没有在运行。
/// 别的方法把问的原样回去，只有 `restart` 说阶段不对。
#[derive(Default)]
struct Fake {
    asked: AtomicU64,
    down: AtomicBool,
}

impl Backend for Fake {
    fn status(&self) -> Option<LiveStatus> {
        let up = !self.down.load(Ordering::Relaxed);
        up.then(|| LiveStatus {
            version: "test".into(),
            uptime_secs: self.asked.fetch_add(1, Ordering::Relaxed) + 1,
            ..LiveStatus::default()
        })
    }

    fn ping(&self, peer: String, count: u32) -> impl Future<Output = Option<PingReport>> + Send + 'static {
        let up = !self.down.load(Ordering::Relaxed);
        std::future::ready(up.then(|| PingReport {
            peer: Some(PingPeer { id: 2, name: peer, virtual_ip: "10.66.0.2".parse().unwrap() }),
            outcome: PingOutcome::Done,
            sent: count,
            received: count,
            ..PingReport::default()
        }))
    }

    fn ask(&self, asked: Asked) -> impl Future<Output = Result<Value, Refusal>> + Send + 'static {
        // `join` 要做一会儿。
        let slow = asked.method == method::JOIN;
        let result = match asked.method.as_str() {
            method::RESTART => Err((ErrorCode::WrongState, "not now".to_owned())),
            _ => Ok(json!({"method": asked.method, "params": asked.params, "who": asked.who})),
        };
        async move {
            if slow {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            result
        }
    }
}

fn server(access: Access) -> (Arc<Server<Fake>>, watch::Sender<CoreState>) {
    let (state, states) = watch::channel(CoreState::Running);
    (Arc::new(Server::new(Fake::default(), access, "0.1.99".into(), Some(Supervisor::Systemd), states)), state)
}

fn operator() -> Identity {
    someone(&["u:1002", "g:100"], false)
}

fn someone(principals: &[&str], admin: bool) -> Identity {
    Identity {
        key: principals[0].to_owned(),
        display: format!("test {}", principals[0]),
        principals: principals.iter().map(|&principal| principal.to_owned()).collect(),
        admin,
    }
}

/// 像 `unix`、`windows` 接受连接时那样交给服务端：给名额就服务它，满了回 `busy` 或者断开。
fn spawn_served(
    server: &Arc<Server<Fake>>,
    stream: DuplexStream,
    caller: Option<&Caller>,
    identify: Identify<DuplexStream>,
) -> JoinHandle<()> {
    match server.admit(caller) {
        Admission::Admitted(slot) => tokio::spawn(serve(Arc::clone(server), stream, slot, identify)),
        Admission::Busy(permit) => tokio::spawn(refuse_busy(stream, permit)),
        Admission::Dropped => tokio::spawn(async move { drop(stream) }),
    }
}

/// 以 `who` 连上，不握手。接受时不知道对端是谁（像 Windows）。
fn connect(server: &Arc<Server<Fake>>, who: Identity, buffer: usize) -> (DuplexStream, JoinHandle<()>) {
    let (client, core) = tokio::io::duplex(buffer);
    let identify: Identify<DuplexStream> = Box::new(move |_, _| Box::pin(async move { Ok(who) }));
    (client, spawn_served(server, core, None, identify))
}

/// 给了名额的话是它。
fn admitted(admission: Admission) -> Option<Slot> {
    match admission {
        Admission::Admitted(slot) => Some(slot),
        Admission::Busy(_) | Admission::Dropped => None,
    }
}

fn caller(uid: u32, admin: bool) -> Caller {
    Caller { key: format!("u:{uid}"), admin }
}

async fn send(stream: &mut DuplexStream, message: &Value) {
    frame::write(stream, &frame::encode(message, usize::MAX).unwrap()).await.unwrap();
}

/// 读一条消息；对面关了时是 `None`。
async fn recv(stream: &mut DuplexStream) -> Option<Value> {
    let frame = tokio::time::timeout(Duration::from_secs(30), frame::read(stream, MAX_RESPONSE_LEN)).await.expect("应该有回答");
    frame.unwrap().map(|frame| serde_json::from_slice(&frame).unwrap())
}

/// 连上并握手，返回 Core 的回答（`welcome` 或者 `refused`）和服务这条连接的任务。
async fn greet(server: &Arc<Server<Fake>>, who: Identity) -> (DuplexStream, Value, JoinHandle<()>) {
    let (mut client, task) = connect(server, who, 1 << 20);
    send(&mut client, &json!({"type": "hello", "api": API, "client": "test/1", "lang": "en"})).await;
    let welcome = recv(&mut client).await.unwrap();
    (client, welcome, task)
}

async fn greeted(server: &Arc<Server<Fake>>, who: Identity) -> (DuplexStream, Value) {
    let (client, welcome, _) = greet(server, who).await;
    (client, welcome)
}

fn greeting() -> Greeting {
    Greeting { client: "test/0".into(), lang: None }
}

fn reader() -> Identity {
    someone(&["u:1001", "g:100"], false)
}

fn readers() -> Access {
    Access::of(&["u:1001"], &[])
}

#[tokio::test]
async fn a_listed_reader_is_welcomed_and_can_ask_for_the_status() {
    let (server, _state) = server(readers());
    let (mut client, welcome) = greeted(&server, reader()).await;
    assert_eq!(
        welcome,
        json!({"type": "welcome", "api": 1, "version": "0.1.99", "caps": ["subscribe", "set", "join", "local"], "role": "reader",
               "state": {"state": "running"}, "supervisor": "systemd"})
    );
    send(&mut client, &json!({"type": "call", "id": 7, "method": "status"})).await;
    let result = recv(&mut client).await.unwrap();
    assert_eq!((result["type"].as_str(), result["id"].as_u64()), (Some("result"), Some(7)));
    let status: LiveStatus = serde_json::from_value(result["value"].clone()).unwrap();
    assert_eq!(status.version, "test");
    send(&mut client, &json!({"type": "call", "id": 8, "method": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap(), json!({"type": "result", "id": 8, "value": {"state": "running"}}));
}

#[tokio::test]
async fn somebody_not_listed_is_refused_and_disconnected_and_admins_need_no_listing() {
    let (server, _state) = server(readers());
    let (mut client, refused) = greeted(&server, someone(&["u:1002", "g:100"], false)).await;
    assert_eq!((refused["type"].as_str(), refused["code"].as_str()), (Some("refused"), Some("unauthorized")));
    assert!(refused["message"].as_str().unwrap().contains("test u:1002"), "{refused}");
    assert_eq!(recv(&mut client).await, None, "拒绝之后断开");

    let (_, welcome) = greeted(&server, someone(&["u:0"], true)).await;
    assert_eq!(welcome["role"], "admin");
    let (_, welcome) = greeted(&server, someone(&["u:1003", "g:100"], false)).await;
    assert_eq!(welcome["type"], "refused");
    let (server, _state) = super::tests::server(Access::of(&[], &["g:100"]));
    let (_, welcome) = greeted(&server, someone(&["u:1003", "g:100"], false)).await;
    assert_eq!(welcome["role"], "operator", "按组授权");
}

#[tokio::test]
async fn the_handshake_must_come_first_and_speak_a_known_version() {
    let (server, _state) = server(readers());
    let (mut client, _) = connect(&server, reader(), 1 << 20);
    send(&mut client, &json!({"type": "call", "id": 1, "method": "status"})).await;
    let refused = recv(&mut client).await.unwrap();
    assert_eq!((refused["type"].as_str(), refused["code"].as_str()), (Some("refused"), Some("bad_request")));
    assert_eq!(recv(&mut client).await, None);

    let (mut client, _) = connect(&server, reader(), 1 << 20);
    send(&mut client, &json!({"type": "hello", "api": API + 1, "client": "gui/9"})).await;
    let refused = recv(&mut client).await.unwrap();
    assert_eq!((refused["code"].as_str(), refused["api"].as_u64()), (Some("api_mismatch"), Some(u64::from(API))));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_never_says_hello_is_dropped() {
    let (server, _state) = server(readers());
    let (mut client, task) = connect(&server, reader(), 1 << 20);
    tokio::time::sleep(Duration::from_secs(HELLO_TIMEOUT_SECS + 1)).await;
    assert!(task.is_finished());
    assert_eq!(recv(&mut client).await, None);
}

#[tokio::test]
async fn bad_frames_and_unknown_things_are_answered_and_the_connection_stays_usable() {
    let (server, _state) = server(readers());
    let (mut client, _) = greeted(&server, reader()).await;
    for (message, code, id) in [
        (json!([1, 2, 3]), "bad_frame", None),
        (json!({"id": 3}), "bad_frame", None),
        (json!({"type": "teleport", "id": 4}), "unknown_message", Some(4)),
        (json!({"type": "call", "id": 5, "method": "reboot_the_moon"}), "unknown_method", Some(5)),
        (json!({"type": "subscribe", "id": 6, "topic": "weather"}), "unknown_topic", Some(6)),
        (json!({"type": "call", "id": "seven", "method": "status"}), "bad_request", None),
        (json!({"type": "call", "id": 8, "method": "ping", "params": {"peer": "nas", "count": 0}}), "bad_request", Some(8)),
        (json!({"type": "call", "id": 9, "method": "ping", "params": {"count": 2}}), "bad_request", Some(9)),
        (json!({"type": "subscribe", "id": 10, "topic": "status", "params": {"interval_ms": 10}}), "bad_request", Some(10)),
        (json!({"type": "hello", "api": 1}), "bad_request", None),
    ] {
        send(&mut client, &message).await;
        let error = recv(&mut client).await.unwrap();
        assert_eq!((error["type"].as_str(), error["code"].as_str(), error["id"].as_u64()), (Some("error"), Some(code), id), "{message}");
        assert!(!error["message"].as_str().unwrap().is_empty());
    }
    // 不是 JSON 的一帧。
    frame::write(&mut client, &[0, 0, 0, 3, b'{', b'{', b'{']).await.unwrap();
    assert_eq!(recv(&mut client).await.unwrap()["code"], "bad_frame");
    send(&mut client, &json!({"type": "call", "id": 11, "method": "ping", "params": {"peer": "nas", "count": 3}})).await;
    let result = recv(&mut client).await.unwrap();
    assert_eq!((result["id"].as_u64(), result["value"]["sent"].as_u64()), (Some(11), Some(3)), "{result}");
}

#[tokio::test]
async fn an_oversized_frame_ends_the_connection() {
    let (server, _state) = server(readers());
    let (mut client, _) = greeted(&server, reader()).await;
    let too_long = u32::try_from(MAX_REQUEST_LEN + 1).unwrap();
    client.write_all(&too_long.to_be_bytes()).await.unwrap();
    assert_eq!(recv(&mut client).await, None);
}

#[tokio::test]
async fn an_id_in_use_is_refused_until_its_request_ends() {
    let (server, _state) = server(readers());
    let (mut client, _) = greeted(&server, reader()).await;
    send(&mut client, &json!({"type": "subscribe", "id": 1, "topic": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap(), json!({"type": "event", "id": 1, "topic": "state", "value": {"state": "running"}}));
    send(&mut client, &json!({"type": "call", "id": 1, "method": "status"})).await;
    let error = recv(&mut client).await.unwrap();
    assert_eq!((error["code"].as_str(), error["id"].as_u64()), (Some("bad_request"), Some(1)));
    send(&mut client, &json!({"type": "unsubscribe", "id": 1})).await;
    send(&mut client, &json!({"type": "call", "id": 1, "method": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap()["type"], "result", "取消之后可以再用");
    send(&mut client, &json!({"type": "call", "id": 1, "method": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap()["type"], "result", "结果回来之后可以再用");
}

#[tokio::test(start_paused = true)]
async fn a_slow_reader_gets_the_latest_status_not_a_backlog() {
    let (server, _state) = server(readers());
    // 缓冲很小：第一份推送就写不完，之后的都积在发件箱里。
    let (mut client, _) = connect(&server, reader(), 64);
    send(&mut client, &json!({"type": "hello", "api": API})).await;
    let mut client_buffered = client;
    assert_eq!(recv(&mut client_buffered).await.unwrap()["type"], "welcome");
    send(&mut client_buffered, &json!({"type": "subscribe", "id": 1, "topic": "status", "params": {"interval_ms": 500}})).await;
    // 不读，过 60 秒：推了 120 次。
    tokio::time::sleep(Duration::from_secs(60)).await;
    let first = recv(&mut client_buffered).await.unwrap();
    let second = recv(&mut client_buffered).await.unwrap();
    assert_eq!(first["value"]["uptime_secs"], 1, "第一份当时就开始写了");
    let latest = second["value"]["uptime_secs"].as_u64().unwrap();
    assert!(latest >= 100, "第二份就是最新的，中间的都换掉了：{latest}");
}

#[tokio::test]
async fn many_calls_sent_without_reading_are_all_answered() {
    let (server, _state) = server(readers());
    let (client, _) = connect(&server, reader(), 256);
    let (mut read, mut write) = tokio::io::split(client);
    let writer = tokio::spawn(async move {
        frame::write(&mut write, &frame::encode(&json!({"type": "hello", "api": API}), usize::MAX).unwrap()).await.unwrap();
        for id in 1..=200u64 {
            let call = json!({"type": "call", "id": id, "method": "status"});
            frame::write(&mut write, &frame::encode(&call, usize::MAX).unwrap()).await.unwrap();
        }
        write
    });
    let mut ids = Vec::new();
    while ids.len() < 201 {
        let frame = frame::read(&mut read, MAX_RESPONSE_LEN).await.unwrap().unwrap();
        let message: Value = serde_json::from_slice(&frame).unwrap();
        ids.push(message["id"].as_u64().unwrap_or(0));
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..=200).collect::<Vec<_>>(), "握手（没有 id）加上每一个调用");
    writer.await.unwrap();
}

#[tokio::test]
async fn stopping_pushes_the_new_state_then_says_bye_and_closes() {
    let (server, state) = server(readers());
    let (mut watching, _) = greeted(&server, reader()).await;
    send(&mut watching, &json!({"type": "subscribe", "id": 1, "topic": "state"})).await;
    assert_eq!(recv(&mut watching).await.unwrap()["value"], json!({"state": "running"}));
    let (mut idle, _) = greeted(&server, reader()).await;

    state.send_replace(CoreState::Restarting { reason: i3t_model::local::RestartReason::Update });
    assert_eq!(recv(&mut watching).await.unwrap()["value"], json!({"state": "restarting", "reason": "update"}));
    assert_eq!(recv(&mut watching).await.unwrap(), json!({"type": "bye", "reason": "restarting"}));
    assert_eq!(recv(&mut watching).await, None);
    assert_eq!(recv(&mut idle).await.unwrap(), json!({"type": "bye", "reason": "restarting"}));
    assert_eq!(recv(&mut idle).await, None);
    tokio::time::timeout(Duration::from_secs(5), server.drained(Duration::from_secs(5))).await.unwrap();
    assert_eq!(lock(&server.counts.open).total, 0);
}

#[tokio::test]
async fn connections_are_limited_in_total_and_per_account() {
    let (server, _state) = server(Access::of(&["u:1001", "u:1003"], &[]));
    let mut open = Vec::new();
    for _ in 0..MAX_PER_ACCOUNT {
        let (client, welcome) = greeted(&server, reader()).await;
        assert_eq!(welcome["type"], "welcome");
        open.push(client);
    }
    let (_, refused, task) = greet(&server, reader()).await;
    assert_eq!((refused["type"].as_str(), refused["code"].as_str()), (Some("refused"), Some("busy")));
    task.await.unwrap();
    let (client, welcome) = greeted(&server, someone(&["u:0"], true)).await;
    assert_eq!(welcome["type"], "welcome", "别的账户不受影响");
    open.push(client);

    // 别的账户（接受时就知道是谁）把总数占到只剩留给 admin 的。
    let mut slots: Vec<Slot> = (0..).map_while(|n| admitted(server.admit(Some(&caller(2000 + n, false))))).collect();
    assert_eq!(slots.len(), MAX_CONNECTIONS - RESERVED_FOR_ADMIN - open.len());
    let (_, refused, task) = greet(&server, someone(&["u:1003", "g:100"], false)).await;
    assert_eq!(refused["code"], "busy", "握手之后才认出来的普通账户也用不了留给 admin 的");
    task.await.unwrap();
    let (client, welcome) = greeted(&server, someone(&["u:0"], true)).await;
    assert_eq!(welcome["type"], "welcome", "admin 用留给它的");
    open.push(client);
    slots.extend((0..).map_while(|n| admitted(server.admit(Some(&caller(3000 + n, true))))));
    assert_eq!(slots.len() + open.len(), MAX_CONNECTIONS);
    let (mut client, task) = connect(&server, someone(&["u:0"], true), 1 << 20);
    assert_eq!(recv(&mut client).await.unwrap()["code"], "busy", "总数到了上限：握手之前就拒绝");
    task.await.unwrap();
    slots.pop();
    let (_, welcome) = greeted(&server, someone(&["u:0"], true)).await;
    assert_eq!(welcome["type"], "welcome");
}

#[tokio::test]
async fn connections_that_never_say_hello_cannot_crowd_out_the_others() {
    let (server, _state) = server(readers());
    // 接受时就知道是谁（Unix）：同一个账户不握手也只占得了它那一份。
    let mine: Vec<Slot> = (0..).map_while(|_| admitted(server.admit(Some(&caller(2000, false))))).collect();
    assert_eq!(mine.len(), MAX_PER_ACCOUNT);
    assert!(admitted(server.admit(Some(&caller(0, true)))).is_some(), "别的账户照样连得上");
    // 不知道是谁的（Windows 上读到握手之前）：占满了它们的那一份，知道是谁的照样连得上。
    let unknown: Vec<Slot> = (0..).map_while(|_| admitted(server.admit(None))).collect();
    assert_eq!(unknown.len(), MAX_UNIDENTIFIED);
    assert!(admitted(server.admit(Some(&caller(2001, false)))).is_some());
    // 满了要回 `busy` 的也有上限：再多的直接断开，不为它们开任务。
    let refusing: Vec<Admission> = (0..MAX_REFUSING).map(|_| server.admit(None)).collect();
    assert!(refusing.iter().all(|admission| matches!(admission, Admission::Busy(_))));
    assert!(matches!(server.admit(None), Admission::Dropped));
    drop(refusing);
    assert!(matches!(server.admit(None), Admission::Busy(_)));
    drop((mine, unknown));
    let open = lock(&server.counts.open);
    assert_eq!((open.total, open.unidentified, open.per_account.len()), (0, 0, 0), "名额都还回去了");
}

#[test]
fn what_a_client_calls_itself_is_logged_on_one_line() {
    assert_eq!(printable("i3t/0.1.35"), "i3t/0.1.35");
    assert_eq!(printable("evil\nINFO forged\u{1b}[2J"), "evil\\nINFO forged\\u{1b}[2J");
    let long = "x".repeat(1000);
    assert_eq!(printable(&long).chars().count(), MAX_CLIENT_NAME + 1);
}

#[tokio::test]
async fn messages_follow_the_language_of_the_hello() {
    let (server, _state) = server(readers());
    let (mut client, _) = connect(&server, reader(), 1 << 20);
    send(&mut client, &json!({"type": "hello", "api": 1, "lang": "zh-CN"})).await;
    recv(&mut client).await.unwrap();
    send(&mut client, &json!({"type": "call", "id": 1, "method": "nope"})).await;
    let error = recv(&mut client).await.unwrap();
    assert!(i3t_lang::cli::has_chinese(error["message"].as_str().unwrap()), "{error}");
    let (mut client, _) = greeted(&server, reader()).await;
    send(&mut client, &json!({"type": "call", "id": 1, "method": "nope"})).await;
    let error = recv(&mut client).await.unwrap();
    assert!(!i3t_lang::cli::has_chinese(error["message"].as_str().unwrap()), "{error}");
}

#[tokio::test]
async fn the_client_side_talks_to_the_server_side() {
    let (server, state) = server(readers());
    let (stream, core) = tokio::io::duplex(1 << 20);
    let identify: Identify<DuplexStream> = Box::new(|_, _| Box::pin(async { Ok(reader()) }));
    spawn_served(&server, core, None, identify);
    let mut client = Client::handshake(stream, &greeting()).await.unwrap();
    assert_eq!(client.welcome().role, Role::Reader);
    let status: LiveStatus = client.call(method::STATUS, Value::Null, Duration::from_secs(5)).await.unwrap();
    assert_eq!(status.version, "test");
    let params = serde_json::to_value(PingParams { peer: "nas".into(), count: 2 }).unwrap();
    let report: PingReport = client.call(method::PING, params, Duration::from_secs(5)).await.unwrap();
    assert_eq!((report.sent, report.peer.unwrap().name.as_str()), (2, "nas"));
    let error = client.call::<Value>("nope", Value::Null, Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::UnknownMethod), "{error}");
    state.send_replace(CoreState::Stopping);
    let error = client.call::<Value>(method::STATUS, Value::Null, Duration::from_secs(5)).await.unwrap_err();
    assert!(matches!(error, CallError::Bye(ByeReason::Stopping)), "{error}");
}

#[tokio::test]
async fn the_client_explains_a_refusal() {
    let (server, _state) = server(readers());
    let (stream, core) = tokio::io::duplex(1 << 20);
    let identify: Identify<DuplexStream> = Box::new(|_, _| Box::pin(async { Ok(someone(&["u:1234"], false)) }));
    spawn_served(&server, core, None, identify);
    let error = Client::handshake(stream, &greeting()).await.err().unwrap();
    let OpenError::Refused(refused) = &error else { panic!("{error}") };
    assert_eq!(refused.code, ErrorCode::Unauthorized);
    assert!(refused.message.contains("u:1234"), "{error}");
}

#[tokio::test]
async fn methods_need_their_role_and_the_rest_go_to_the_core() {
    let (server, _state) = server(Access::of(&["u:1001"], &["u:1002"]));
    let (mut reader_side, _) = greeted(&server, reader()).await;
    send(&mut reader_side, &json!({"type": "call", "id": 1, "method": "identity"})).await;
    assert_eq!(recv(&mut reader_side).await.unwrap()["value"]["method"], "identity");
    for (id, operators_only) in ["set", "restart", "down", "up", "join", "leave"].into_iter().enumerate() {
        send(&mut reader_side, &json!({"type": "call", "id": id + 2, "method": operators_only})).await;
        assert_eq!(recv(&mut reader_side).await.unwrap()["code"], "unauthorized", "{operators_only}");
    }

    let (mut operator_side, welcome) = greeted(&server, operator()).await;
    assert_eq!(welcome["role"], "operator");
    let changes = json!({"changes": [{"setting": "mtu", "value": "1400"}]});
    send(&mut operator_side, &json!({"type": "call", "id": 1, "method": "set", "params": changes})).await;
    let answer = recv(&mut operator_side).await.unwrap();
    assert_eq!(answer["value"], json!({"method": "set", "params": changes, "who": "test u:1002"}), "原样交给 Core，带着是谁");
    for (id, admins_only) in ["local.list", "local.allow", "local.deny"].into_iter().enumerate() {
        send(&mut operator_side, &json!({"type": "call", "id": id + 2, "method": admins_only})).await;
        assert_eq!(recv(&mut operator_side).await.unwrap()["code"], "unauthorized", "{admins_only}");
    }

    let (mut admin_side, _) = greeted(&server, someone(&["u:0"], true)).await;
    send(&mut admin_side, &json!({"type": "call", "id": 1, "method": "local.allow", "params": {"account": "alice", "role": "reader"}}))
        .await;
    assert_eq!(recv(&mut admin_side).await.unwrap()["value"]["method"], "local.allow");
}

#[tokio::test]
async fn a_method_that_cannot_be_used_now_is_answered_with_the_state() {
    let (server, state) = server(Access::of(&[], &["u:1002"]));
    let (mut client, _) = greeted(&server, operator()).await;
    send(&mut client, &json!({"type": "call", "id": 1, "method": "restart"})).await;
    assert_eq!(
        recv(&mut client).await.unwrap(),
        json!({"type": "error", "id": 1, "code": "wrong_state", "message": "not now", "state": {"state": "running"}})
    );

    // 节点停着：状态和 ping 问不到，说出现在的阶段；Core 在哪个阶段照样问得到。
    server.backend.down.store(true, Ordering::Relaxed);
    state.send_replace(CoreState::Unjoined);
    for (id, method) in [(2, json!({"method": "status"})), (3, json!({"method": "ping", "params": {"peer": "nas"}}))] {
        let mut call = json!({"type": "call", "id": id});
        call.as_object_mut().unwrap().extend(method.as_object().unwrap().clone());
        send(&mut client, &call).await;
        let error = recv(&mut client).await.unwrap();
        assert_eq!((error["code"].as_str(), &error["state"]), (Some("wrong_state"), &json!({"state": "unjoined"})), "{error}");
        assert!(error["message"].as_str().unwrap().contains("unjoined"), "{error}");
    }
    send(&mut client, &json!({"type": "call", "id": 4, "method": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap()["value"], json!({"state": "unjoined"}));
}

#[tokio::test]
async fn a_restart_inside_the_process_keeps_connections_and_shows_every_state() {
    let (server, state) = server(readers());
    let (mut client, _) = greeted(&server, reader()).await;
    send(&mut client, &json!({"type": "subscribe", "id": 1, "topic": "state"})).await;
    assert_eq!(recv(&mut client).await.unwrap()["value"], json!({"state": "running"}));
    send(&mut client, &json!({"type": "subscribe", "id": 2, "topic": "status", "params": {"interval_ms": 500}})).await;
    assert_eq!(recv(&mut client).await.unwrap()["topic"], "status");

    // 改了设置：节点在进程内重启，连接留着。节点停着的这一段不推状态。
    server.backend.down.store(true, Ordering::Relaxed);
    for (next, written) in [
        (CoreState::Restarting { reason: RestartReason::Settings }, json!({"state": "restarting", "reason": "settings"})),
        (CoreState::Starting, json!({"state": "starting"})),
    ] {
        state.send_replace(next);
        assert_eq!(recv(&mut client).await.unwrap(), json!({"type": "event", "id": 1, "topic": "state", "value": written}));
    }
    server.backend.down.store(false, Ordering::Relaxed);
    state.send_replace(CoreState::Running);
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let event = recv(&mut client).await.unwrap();
        seen.push(event["topic"].as_str().unwrap().to_owned());
    }
    seen.sort();
    assert_eq!(seen, ["state", "status"], "回到 running 之后接着推状态");
    send(&mut client, &json!({"type": "call", "id": 3, "method": "state"})).await;
    let mut answer = recv(&mut client).await.unwrap();
    while answer["type"] == "event" {
        answer = recv(&mut client).await.unwrap();
    }
    assert_eq!(answer, json!({"type": "result", "id": 3, "value": {"state": "running"}}), "连接还在");
}

#[tokio::test]
async fn logs_go_to_operators_with_a_backlog_and_a_count_of_what_a_slow_reader_missed() {
    let hub = LogHub::new();
    let (_state, states) = watch::channel(CoreState::Running);
    let access = Access::of(&["u:1001"], &["u:1002"]);
    let server = Arc::new(Server::new(Fake::default(), access, "0.1.99".into(), None, states).with_logs(Some(Arc::clone(&hub))));
    // 同一个测试程序里并行跑着不装订阅者的测试：多登记一个静默订阅者，避免 tracing-core 走单订阅者快路径把调用点缓存成没人要。
    let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let log = |level: &str, message: String| {
        tracing::subscriber::with_default(
            tracing_subscriber::layer::SubscriberExt::with(tracing_subscriber::registry(), hub.layer()),
            || match level {
                "warn" => tracing::warn!("{message}"),
                "debug" => tracing::debug!("{message}"),
                _ => tracing::info!("{message}"),
            },
        );
    };

    let (mut reader_side, welcome) = greeted(&server, reader()).await;
    assert!(welcome["caps"].as_array().unwrap().contains(&json!("log")), "{welcome}");
    send(&mut reader_side, &json!({"type": "subscribe", "id": 1, "topic": "log"})).await;
    assert_eq!(recv(&mut reader_side).await.unwrap()["code"], "unauthorized", "日志里有出口替别人连的目标地址");

    log("info", "before one".into());
    log("warn", "before two".into());
    let (mut client, _) = greeted(&server, operator()).await;
    send(&mut client, &json!({"type": "subscribe", "id": 2, "topic": "log", "params": {"level": "loud"}})).await;
    assert_eq!(recv(&mut client).await.unwrap()["code"], "bad_request");
    send(&mut client, &json!({"type": "subscribe", "id": 2, "topic": "log", "params": {"level": "warn", "backlog": 10}})).await;
    let line = recv(&mut client).await.unwrap();
    assert_eq!((line["topic"].as_str(), line["value"]["message"].as_str()), (Some("log"), Some("before two")), "只要 warn 以上的");
    assert_eq!(line["value"]["level"], "warn");
    assert!(line["value"].get("dropped").is_none(), "{line}");
    log("info", "skipped".into());
    log("warn", "after".into());
    assert_eq!(recv(&mut client).await.unwrap()["value"]["message"], "after");

    // 读得慢：排满之后推它的任务等着，落下的由广播丢掉，丢了几条写在下一条里。
    let (mut slow, _) = connect(&server, operator(), 256);
    send(&mut slow, &json!({"type": "hello", "api": API, "client": "test/1"})).await;
    recv(&mut slow).await.unwrap();
    // 订阅时要上一条：收到它就说明订阅已经登记好了，后面的每一条都算得上，不靠睡一会儿。
    log("debug", "ready".into());
    send(&mut slow, &json!({"type": "subscribe", "id": 1, "topic": "log", "params": {"level": "debug", "backlog": 1}})).await;
    assert_eq!(recv(&mut slow).await.unwrap()["value"]["message"], "ready");
    for index in 0..4000 {
        log("debug", format!("burst {index}"));
        if index % 500 == 0 {
            tokio::task::yield_now().await;
        }
    }
    log("warn", "last".into());
    let (mut received, mut dropped) = (0u64, 0u64);
    loop {
        let event = recv(&mut slow).await.unwrap();
        received += 1;
        dropped += event["value"]["dropped"].as_u64().unwrap_or(0);
        if event["value"]["message"] == "last" {
            break;
        }
    }
    assert!(dropped > 0, "读得慢的丢了一些");
    assert_eq!(received + dropped, 4001, "收到的加上丢的就是全部");

    send(&mut slow, &json!({"type": "unsubscribe", "id": 1})).await;
    log("warn", "after unsubscribe".into());
    send(&mut slow, &json!({"type": "call", "id": 9, "method": "state"})).await;
    assert_eq!(recv(&mut slow).await.unwrap()["id"], 9, "取消之后不再推");
}

#[tokio::test]
async fn log_subscriptions_take_turns_and_a_farewell_does_not_wait_behind_them() {
    let outbox = Outbox::default();
    for n in 0..3u8 {
        outbox.stream(1, vec![b'a', n]).await;
        outbox.stream(2, vec![b'b', n]).await;
    }
    let mut order = Vec::new();
    for _ in 0..4 {
        let Next::Frame(frame, _) = outbox.next() else { panic!("还有要写的") };
        order.push(frame);
    }
    assert_eq!(order, [vec![b'a', 0], vec![b'b', 0], vec![b'a', 1], vec![b'b', 1]], "轮流写");
    outbox.close(b"bye".to_vec());
    assert!(matches!(outbox.next(), Next::Last(bye) if bye == b"bye"), "没写出去的日志不再挡在告别前面");
}

#[tokio::test]
async fn a_client_that_stops_writing_still_gets_its_answers() {
    let (server, _state) = server(Access::default());
    let (mut client, _) = greeted(&server, someone(&["u:0"], true)).await;
    send(&mut client, &json!({"type": "call", "id": 1, "method": "join", "params": {"token": "x"}})).await;
    send(&mut client, &json!({"type": "call", "id": 2, "method": "state"})).await;
    send(&mut client, &json!({"type": "subscribe", "id": 3, "topic": "status"})).await;
    // 发完就关了写的一侧（`printf … | socat - UNIX:…` 这样的脚本）。
    client.shutdown().await.unwrap();
    let mut answered = Vec::new();
    while let Some(message) = recv(&mut client).await {
        if message["type"] == "result" {
            answered.push(message["id"].as_u64().unwrap());
        }
    }
    answered.sort_unstable();
    assert_eq!(answered, [1, 2], "做完的调用都回了，然后连接结束");
}
