//! 节点在进程内重启很多次之后，这个进程打开的文件和线程不越来越多。
//!
//! 单独一个测试程序、只有这一个测试：数的是整个进程的，别的测试同时在跑的话数不准。

// clippy.toml 里的 allow-unwrap-in-tests 只管 #[test] 函数，管不到集成测试里的辅助函数。这里 unwrap 失败就是测试失败。
#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use i3t_agent::daemon::{Setup, run};
use i3t_agent::node::{Outcome, Source};
use i3t_agent::program::Program;
use i3t_agent::state::StateDir;
use i3t_local::{Client, Endpoint, Greeting};
use i3t_model::local::{CoreState, LiveStatus, method};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

/// 重启多少次。一次要一两秒（大头是关掉连接层的端口），平时跑 20 次；环境变量 `I3T_TEST_RESTARTS` 可以给别的数，
/// 比如验收时的 100 次。
fn restarts() -> usize {
    std::env::var("I3T_TEST_RESTARTS").ok().and_then(|count| count.parse().ok()).unwrap_or(20)
}

fn node_runtime(threads: usize) -> std::io::Result<tokio::runtime::Runtime> {
    // 和 `i3t run` 一样：多个工作线程时每次重启都要建、要丢一整个多线程的运行时。
    tokio::runtime::Builder::new_multi_thread().worker_threads(threads.max(2)).enable_all().build()
}

/// 这个进程现在打开着多少个文件。数不了的系统上是 `None`。
fn open_files() -> Option<usize> {
    std::fs::read_dir("/dev/fd").ok().map(Iterator::count)
}

/// 这个进程现在有多少个线程。数不了的系统上是 `None`。
fn threads() -> Option<usize> {
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        return Some(tasks.count());
    }
    if cfg!(target_os = "macos") {
        let listed = std::process::Command::new("ps").args(["-M", "-p", &std::process::id().to_string()]).output().ok()?;
        return Some(String::from_utf8_lossy(&listed.stdout).lines().count().saturating_sub(1));
    }
    None
}

async fn running(client: &mut Client) {
    let deadline = Instant::now() + WAIT;
    loop {
        let state: CoreState = client.call(method::STATE, Value::Null, WAIT).await.unwrap();
        if state == CoreState::Running {
            return;
        }
        assert!(Instant::now() < deadline, "节点没有回到运行，现在是 {state:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn restart(client: &mut Client) {
    let _: Value = client.call(method::RESTART, Value::Null, WAIT).await.unwrap();
    running(client).await;
}

#[tokio::test]
async fn restarting_the_node_inside_the_process_does_not_pile_up_files_or_threads() {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    let config = format!("port = {port}\n\n[network]\nenabled = false\n\n[metrics]\nlisten = \"off\"\n");
    std::fs::write(dir.path().join("config.toml"), config).unwrap();
    let netmap = json!({
        "version": 1,
        "network": { "name": "home", "domain": "home.i3t", "cidr": "10.66.0.0/16" },
        "me": { "id": 1, "name": "laptop", "virtual_ip": "10.66.0.1" }
    });
    let file = dir.path().join("static.json");
    std::fs::write(&file, netmap.to_string()).unwrap();

    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let setup = Setup {
        state: StateDir::open(dir.path()).unwrap(),
        source: Source::Static(file),
        program: Program { version: "0.9.9".parse().unwrap(), path: "/opt/i3t/i3t".into(), blocker: None },
        supervisor: None,
        join_token: None,
        runtime: node_runtime,
        on_config: Box::new(|_| {}),
        logs: None,
    };
    let core = tokio::spawn(run(setup, async {
        let _ = stopped.await;
    }));

    let endpoint = Endpoint::of(dir.path());
    let greeting = Greeting { client: "test/0".into(), lang: None };
    let deadline = Instant::now() + WAIT;
    let mut client = loop {
        match Client::open(&endpoint, &greeting).await {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "连不上 Core：{error}"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    running(&mut client).await;

    // 先重启几次：第一次用到才建的东西（运行时的线程池、各种只初始化一次的）都建好了再数。
    for _ in 0..5 {
        restart(&mut client).await;
    }
    let before = (open_files(), threads());
    let restarts = restarts();
    for _ in 0..restarts {
        restart(&mut client).await;
    }
    let status: LiveStatus = client.call(method::STATUS, Value::Null, WAIT).await.unwrap();
    assert_eq!(status.name, "laptop");
    let after = (open_files(), threads());
    println!("打开的文件 {:?} → {:?}，线程 {:?} → {:?}", before.0, after.0, before.1, after.1);
    if let (Some(before), Some(after)) = (before.0, after.0) {
        assert!(after <= before + 2, "重启 {restarts} 次之后打开的文件从 {before} 个变成了 {after} 个");
    }
    if let (Some(before), Some(after)) = (before.1, after.1) {
        assert!(after <= before + 2, "重启 {restarts} 次之后线程从 {before} 个变成了 {after} 个");
    }

    drop(client);
    stop.send(()).unwrap();
    assert_eq!(tokio::time::timeout(WAIT, core).await.unwrap().unwrap().unwrap(), Outcome::Stopped);
}
