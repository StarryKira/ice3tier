use std::sync::atomic::{AtomicU64, Ordering};

use i3t_model::local::{PingOutcome, PingPeer};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;

use super::*;

/// 假的 Core：状态里的 `uptime_secs` 每问一次加一，`ping` 照着参数回。
#[derive(Default)]
struct Fake {
    asked: AtomicU64,
}

impl Backend for Fake {
    fn status(&self) -> LiveStatus {
        LiveStatus { version: "test".into(), uptime_secs: self.asked.fetch_add(1, Ordering::Relaxed) + 1, ..LiveStatus::default() }
    }

    fn ping(&self, peer: String, count: u32) -> impl Future<Output = PingReport> + Send + 'static {
        std::future::ready(PingReport {
            peer: Some(PingPeer { id: 2, name: peer, virtual_ip: "10.66.0.2".parse().unwrap() }),
            outcome: PingOutcome::Done,
            sent: count,
            received: count,
            ..PingReport::default()
        })
    }
}

fn server(access: Access) -> (Arc<Server<Fake>>, watch::Sender<CoreState>) {
    let (state, states) = watch::channel(CoreState::Running);
    (Arc::new(Server::new(Fake::default(), access, "0.1.99".into(), Some(Supervisor::Systemd), states)), state)
}

fn someone(principals: &[&str], admin: bool) -> Identity {
    Identity {
        key: principals[0].to_owned(),
        display: format!("test {}", principals[0]),
        principals: principals.iter().map(|&principal| principal.to_owned()).collect(),
        admin,
    }
}

/// 以 `who` 连上，不握手。
fn connect(server: &Arc<Server<Fake>>, who: Identity, buffer: usize) -> (DuplexStream, JoinHandle<()>) {
    let (client, core) = tokio::io::duplex(buffer);
    let slot = server.admit();
    let identify: Identify<DuplexStream> = Box::new(move |_, _| Box::pin(async move { Ok(who) }));
    (client, tokio::spawn(serve(Arc::clone(server), core, slot, identify)))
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
        json!({"type": "welcome", "api": 1, "version": "0.1.99", "caps": ["subscribe"], "role": "reader",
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
    let (server, _state) = server(readers());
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

    let mut slots: Vec<Slot> = std::iter::from_fn(|| server.admit()).collect();
    assert_eq!(slots.len(), MAX_CONNECTIONS - open.len());
    let (mut client, task) = connect(&server, someone(&["u:0"], true), 1 << 20);
    assert_eq!(recv(&mut client).await.unwrap()["code"], "busy", "总数到了上限：握手之前就拒绝");
    task.await.unwrap();
    slots.pop();
    let (_, welcome) = greeted(&server, someone(&["u:0"], true)).await;
    assert_eq!(welcome["type"], "welcome");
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
    tokio::spawn(serve(Arc::clone(&server), core, server.admit(), identify));
    let mut client = super::super::client::Client::handshake(stream).await.unwrap();
    assert_eq!(client.welcome().role, Role::Reader);
    let status: LiveStatus = client.call(method::STATUS, Value::Null, Duration::from_secs(5)).await.unwrap();
    assert_eq!(status.version, "test");
    let params = serde_json::to_value(PingParams { peer: "nas".into(), count: 2 }).unwrap();
    let report: PingReport = client.call(method::PING, params, Duration::from_secs(5)).await.unwrap();
    assert_eq!((report.sent, report.peer.unwrap().name.as_str()), (2, "nas"));
    let error = client.call::<Value>("nope", Value::Null, Duration::from_secs(5)).await.unwrap_err();
    assert!(format!("{error:#}").contains("unknown_method"), "{error:#}");
    state.send_replace(CoreState::Stopping);
    let error = client.call::<Value>(method::STATUS, Value::Null, Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(format!("{error:#}"), crate::texts::texts().rpc.stopping);
}

#[tokio::test]
async fn the_client_explains_a_refusal() {
    let (server, _state) = server(readers());
    let (stream, core) = tokio::io::duplex(1 << 20);
    let identify: Identify<DuplexStream> = Box::new(|_, _| Box::pin(async { Ok(someone(&["u:1234"], false)) }));
    tokio::spawn(serve(Arc::clone(&server), core, server.admit(), identify));
    let error = super::super::client::Client::handshake(stream).await.err().unwrap();
    assert!(format!("{error:#}").contains("u:1234"), "{error:#}");
}

#[tokio::test]
async fn a_client_reads_past_bytes_it_does_not_understand() {
    // 更新的 Core 在 welcome 之前多发一条这个版本不认识的消息。
    let (mut core, stream) = tokio::io::duplex(1 << 20);
    let fake = tokio::spawn(async move {
        let _hello = frame::read(&mut core, MAX_REQUEST_LEN).await.unwrap().unwrap();
        send(&mut core, &json!({"type": "news", "x": 1})).await;
        send(&mut core, &json!({"type": "welcome", "api": API, "role": "operator", "future_field": true})).await;
        let mut rest = Vec::new();
        let _ = core.read_to_end(&mut rest).await;
    });
    let client = super::super::client::Client::handshake(stream).await.unwrap();
    assert_eq!(client.welcome().role, Role::Operator);
    drop(client);
    fake.await.unwrap();
}
