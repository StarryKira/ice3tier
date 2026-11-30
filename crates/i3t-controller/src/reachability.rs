//! 启用 relay 时从 controller 这边试连它的地址（地址是 controller 找出来的，见 `crate::node_addresses`）。
//!
//! 探测结果仅供参考，不会阻止启用 relay，也不代表 relay 故障：relay 的可用性取决于各节点自身到它的连通性。
//! controller 与其他节点处于不同网络位置，controller 可达不代表其他节点可达，反之亦然（例如 relay 仅在特定局域网内可达，而 controller 不在该局域网中）。
//!
//! - UDP：向那个地址发一次地址查询（`i3t_proto::addr`），收到带着同一个随机数的应答就算通。节点的 UDP 端口总在回答地址查询，
//!   不用等它把 relay 开起来。
//! - TCP：建连成功后立即关闭。relay 的 TCP 监听在节点收到新 netmap 后才启动，因此在超时时限内定期重试。

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use i3t_model::admin::{ReachCause, Reachability, Transport};
use i3t_proto::addr::{Query, Reply};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time;

/// 每个地址最多试这么久。
pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
/// UDP 的查询每隔这么久重发一次：一个包丢了不能就算不通。
const UDP_RESEND: Duration = Duration::from_millis(500);
/// TCP 连接失败后的重试间隔：节点可能尚未开启监听。
const TCP_RETRY: Duration = Duration::from_millis(200);
/// TCP 到了 [`CHECK_TIMEOUT`]，最后那一次连接最多再等这么久，见 [`connect_until`]。
const TCP_GRACE: Duration = Duration::from_millis(500);

/// 同时试 `udp` 和 `tcp` 里的每个地址，每个地址一项结果，顺序和给的一样（先 UDP 后 TCP）。
/// 最多等 [`CHECK_TIMEOUT`] 多一点（TCP 最后那一次连接的 [`TCP_GRACE`]）。
pub(crate) async fn check(udp: &[SocketAddr], tcp: &[SocketAddr]) -> Vec<Reachability> {
    let udp = udp.iter().map(|&addr| (Transport::Udp, addr, tokio::spawn(check_udp(addr))));
    let tcp = tcp.iter().map(|&addr| (Transport::Tcp, addr, tokio::spawn(check_tcp(addr))));
    let checks: Vec<_> = udp.chain(tcp).collect();
    let mut results = Vec::with_capacity(checks.len());
    // 它们是同时在跑的，挨个等的总时间也就是最慢的那一个。
    for (protocol, addr, check) in checks {
        let unfinished = |error| failed(protocol, addr, format!("探测任务未完成：{error}"), ReachCause::Local);
        results.push(check.await.unwrap_or_else(unfinished));
    }
    results
}

async fn check_udp(addr: SocketAddr) -> Reachability {
    let started = Instant::now();
    let outcome = time::timeout(CHECK_TIMEOUT, ask_address(addr)).await;
    let rtt = started.elapsed();
    match outcome {
        Ok(Ok(())) => reached(Transport::Udp, addr, rtt),
        Ok(Err((error, cause))) => failed(Transport::Udp, addr, error, cause),
        Err(_) => failed(Transport::Udp, addr, format!("{} 秒内未收到地址查询应答", CHECK_TIMEOUT.as_secs()), ReachCause::Timeout),
    }
}

/// 向 `addr` 发送地址查询，直至收到匹配的应答。
async fn ask_address(addr: SocketAddr) -> Result<(), (String, ReachCause)> {
    let bind: SocketAddr = if addr.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
    let socket = UdpSocket::bind(bind).await.map_err(|error| (format!("绑定 UDP 端口失败：{error}"), ReachCause::Local))?;
    let mut nonce = [0; 8];
    SystemRandom::new().fill(&mut nonce).map_err(|_| ("系统的随机数源不可用".to_owned(), ReachCause::Local))?;
    let query = Query { nonce }.to_bytes();
    let mut buf = [0; 64];
    loop {
        socket.send_to(&query, addr).await.map_err(|error| (format!("发送地址查询失败：{error}"), cause_of(&error)))?;
        let deadline = time::sleep(UDP_RESEND);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => break,
                received = socket.recv_from(&mut buf) => {
                    // 部分系统会在此处上报 ICMP「端口不可达」错误：忽略并继续等待，直至超时才判定不可达。
                    let Ok((len, from)) = received else { continue };
                    if from == addr && Reply::parse(&buf[..len]).is_some_and(|reply| reply.nonce == nonce) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

async fn check_tcp(addr: SocketAddr) -> Reachability {
    connect_until(addr, TcpStream::connect).await
}

/// 用 `connect` 连 `addr`，失败了隔 [`TCP_RETRY`] 再连，直到连上或者到了 [`CHECK_TIMEOUT`]。
///
/// 时限到时正在连的那一次接着等，正等着重试的话马上再连一次，都最多再等 [`TCP_GRACE`]：节点可能正好在时限前后才开始监听，
/// 握手丢了一个包时重发的那个也可能落在时限之后，这时连上了就算通。
///
/// 连不上时报最近一次失败的原因。最后那一次在宽限里还没有结果的话不算数：Windows 上被拒绝的连接要两秒左右才报出来，
/// 拿它的"超时"盖掉前面已经知道的"被拒绝"就说错了。一次失败都没有等到，就是连接一直没有回音。
async fn connect_until<C, F, S>(addr: SocketAddr, mut connect: C) -> Reachability
where
    C: FnMut(SocketAddr) -> F,
    F: Future<Output = io::Result<S>>,
{
    let deadline = time::Instant::now() + CHECK_TIMEOUT;
    let mut last_error = None;
    loop {
        let tried = time::Instant::now();
        match time::timeout_at(deadline + TCP_GRACE, connect(addr)).await {
            Ok(Ok(_stream)) => return reached(Transport::Tcp, addr, tried.elapsed()),
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => break,
        }
        if time::Instant::now() >= deadline {
            break;
        }
        time::sleep_until(deadline.min(time::Instant::now() + TCP_RETRY)).await;
    }
    match last_error {
        Some(error) => failed(Transport::Tcp, addr, error.to_string(), cause_of(&error)),
        None => failed(Transport::Tcp, addr, "连接超时".to_owned(), ReachCause::Timeout),
    }
}

fn reached(protocol: Transport, addr: SocketAddr, rtt: Duration) -> Reachability {
    let rtt_ms = u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX);
    Reachability { protocol, addr, reachable: true, rtt_ms: Some(rtt_ms), error: None, cause: None }
}

fn failed(protocol: Transport, addr: SocketAddr, error: String, cause: ReachCause) -> Reachability {
    tracing::info!(?protocol, %addr, %error, "controller 无法连接该 relay 地址。探测结果仅反映 controller 到该地址的连通性。");
    Reachability { protocol, addr, reachable: false, rtt_ms: None, error: Some(error), cause: Some(cause) }
}

/// 系统给的连接错误归到哪一类。
fn cause_of(error: &io::Error) -> ReachCause {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => ReachCause::Refused,
        io::ErrorKind::TimedOut => ReachCause::Timeout,
        io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable => ReachCause::Unreachable,
        _ => ReachCause::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一次握手来回要多久。
    const RTT: Duration = Duration::from_millis(20);

    fn relay() -> SocketAddr {
        "198.51.100.7:4443".parse().unwrap()
    }

    /// 用 `connect` 检查一个地址：结果和花了多久。
    async fn check_with<C, F>(connect: C) -> (Reachability, Duration)
    where
        C: FnMut(SocketAddr) -> F,
        F: Future<Output = io::Result<()>>,
    {
        let started = time::Instant::now();
        let result = connect_until(relay(), connect).await;
        (result, started.elapsed())
    }

    /// 从开始检查算起，`up` 之后端口上才有程序在听；在那之前连过去，一个来回之后被拒绝。
    fn listening_from(up: Duration) -> impl FnMut(SocketAddr) -> std::pin::Pin<Box<dyn Future<Output = io::Result<()>>>> {
        let up = time::Instant::now() + up;
        move |_| {
            Box::pin(async move {
                let listening = time::Instant::now() >= up;
                time::sleep(RTT).await;
                if listening { Ok(()) } else { Err(io::ErrorKind::ConnectionRefused.into()) }
            })
        }
    }

    /// 节点在时限前一点才开始监听：时限到时那一次连接还在路上，等它连上，不拿前一次的"被拒绝"当结论。
    #[tokio::test(start_paused = true)]
    async fn a_listener_that_appears_just_before_the_deadline_is_reached() {
        let (result, took) = check_with(listening_from(CHECK_TIMEOUT - Duration::from_millis(50))).await;
        assert!(result.reachable, "{result:?}");
        assert_eq!(result.rtt_ms, Some(20));
        assert!(took <= CHECK_TIMEOUT + TCP_GRACE, "{took:?}");
    }

    /// 端口已经开了，但那一次握手丢了一个包，重发的那个在时限之后才到：照样算通。
    #[tokio::test(start_paused = true)]
    async fn a_handshake_retransmitted_after_the_deadline_still_counts() {
        let up = time::Instant::now() + Duration::from_secs(2);
        let mut lost_once = false;
        let connect = move |_| {
            let lose = time::Instant::now() >= up && !std::mem::replace(&mut lost_once, true);
            async move {
                let listening = time::Instant::now() >= up;
                // 第一个 SYN 丢了，一秒之后重发。
                if lose {
                    time::sleep(Duration::from_secs(1)).await;
                }
                time::sleep(RTT).await;
                if listening { Ok(()) } else { Err(io::Error::from(io::ErrorKind::ConnectionRefused)) }
            }
        };
        let (result, took) = check_with(connect).await;
        assert!(result.reachable, "{result:?}");
        assert!(took > CHECK_TIMEOUT && took <= CHECK_TIMEOUT + TCP_GRACE, "{took:?}");
    }

    /// Windows 上关着的端口要两秒左右才报"被拒绝"：时限到时还在等的那一次没有结果，报的是前一次的"被拒绝"，不是超时。
    #[tokio::test(start_paused = true)]
    async fn a_slow_refusal_is_not_overwritten_by_an_attempt_cut_short_at_the_deadline() {
        let connect = |_| async {
            time::sleep(Duration::from_secs(2)).await;
            Err(io::Error::from(io::ErrorKind::ConnectionRefused))
        };
        let (result, took) = check_with(connect).await;
        assert_eq!(result.cause, Some(ReachCause::Refused), "{result:?}");
        assert_eq!(took, CHECK_TIMEOUT + TCP_GRACE);
    }

    /// 端口一直关着：最后那次也被拒绝；一直没有回音：超时。都不超过时限加上宽限。
    #[tokio::test(start_paused = true)]
    async fn a_closed_port_is_refused_and_a_silent_one_times_out() {
        let (result, took) = check_with(listening_from(Duration::from_secs(3600))).await;
        assert_eq!(result.cause, Some(ReachCause::Refused), "{result:?}");
        assert!(took <= CHECK_TIMEOUT + TCP_GRACE, "{took:?}");

        let (result, took) = check_with(|_| std::future::pending()).await;
        assert_eq!(result.cause, Some(ReachCause::Timeout), "{result:?}");
        assert_eq!(took, CHECK_TIMEOUT + TCP_GRACE);
    }
}
