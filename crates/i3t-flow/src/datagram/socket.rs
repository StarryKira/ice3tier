//! 替别人往外发 UDP 用的 socket。

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, OnceCell};

/// 一个出站用的 UDP 端口：IPv4 绑在系统挑的端口上，IPv6 绑在同一个端口号上（这个号在 IPv6 上被别人占了时才另挑）。
///
/// 一个数据报上下文（或者一个就地出站的 UDP 关联）只用一个这样的端口，发往不同目标的报文都从它出去，
/// 所以每个目标看到的来源端口是同一个（与目的地址无关的映射），IPv4 和 IPv6 的目标也一样。
///
/// 不做成双栈的 IPv6 socket（`[::]:0` 加 `IPV6_V6ONLY = false`）：macOS 的内核在给这种 socket 挑临时端口时，
/// 不查已经绑在 IPv4 地址上的端口，会分到和本机已有 IPv4 UDP socket（比如本机客户端或中继端口）相同的端口号；
/// 目标发回的 IPv4 报文随后被内核交给那个更具体的 IPv4 socket，这边永远收不到。改成 IPv4 和仅 IPv6 两个独立 socket，
/// 仅 IPv6 的那一个等到真的要发往 IPv6 目标时再绑，平时只占一个文件描述符。
#[derive(Debug)]
pub struct OutboundSocket {
    v4: UdpSocket,
    /// 等到第一次往 IPv6 地址发报文时再绑，免得只发 IPv4 的上下文多占一个文件描述符。
    v6: OnceCell<UdpSocket>,
    /// `v6` 刚绑好时叫醒正在只等 `v4` 的 [`recv_from`](Self::recv_from)。
    v6_ready: Notify,
}

impl OutboundSocket {
    /// 绑一个新的端口。要在 tokio 运行时里调用。
    ///
    /// # Errors
    ///
    /// 系统不给 socket（比如文件描述符用完了）。
    pub fn bind() -> io::Result<Self> {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self { v4: UdpSocket::from_std(socket)?, v6: OnceCell::new(), v6_ready: Notify::new() })
    }

    /// 绑仅 IPv6 的 socket，先试 IPv4 那边的端口号 `port`：两族的目标看到的还是同一个来源端口，和原来一个双栈 socket
    /// 时一样。仅 IPv6 的 socket 不进 IPv4 的端口表，所以不会和 IPv4 那一个冲突。这个号在 IPv6 上被别人占了
    /// （或者系统不让用）时，退回让系统挑：IPv6 的目标看到的来源端口就和 IPv4 的不同，但照样收发。
    fn bind_v6_only(port: u16) -> io::Result<UdpSocket> {
        let bind = |port: u16| -> io::Result<Socket> {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            // 只收发 IPv6，不碰 IPv4 端口表。
            socket.set_only_v6(true)?;
            socket.set_nonblocking(true)?;
            socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
            Ok(socket)
        };
        let socket = match bind(port) {
            Ok(socket) => socket,
            Err(error) => {
                tracing::debug!(%error, port, "IPv6 绑不上和 IPv4 相同的端口号，改由系统挑一个");
                bind(0)?
            }
        };
        UdpSocket::from_std(socket.into())
    }

    async fn v6_socket(&self) -> io::Result<&UdpSocket> {
        let mut created = false;
        let socket = self
            .v6
            .get_or_try_init(|| async {
                let socket = Self::bind_v6_only(self.port()?)?;
                created = true;
                Ok::<_, io::Error>(socket)
            })
            .await?;
        if created {
            self.v6_ready.notify_waiters();
        }
        Ok(socket)
    }

    /// 系统为 IPv4 挑的端口号。IPv6 一般也用它（见 [`bind_v6_only`](Self::bind_v6_only)）。
    ///
    /// # Errors
    ///
    /// 系统不给（不应该发生）。
    pub fn port(&self) -> io::Result<u16> {
        self.v4.local_addr().map(|addr| addr.port())
    }

    /// 发一个报文到 `addr`。
    ///
    /// # Errors
    ///
    /// 系统拒绝发送，如地址族不可用、网络不可达或报文过长等。
    pub async fn send_to(&self, payload: &[u8], addr: SocketAddr) -> io::Result<()> {
        match addr.ip().to_canonical() {
            IpAddr::V4(ip) => self.v4.send_to(payload, SocketAddr::new(IpAddr::V4(ip), addr.port())).await.map(drop),
            IpAddr::V6(ip) => self.v6_socket().await?.send_to(payload, SocketAddr::new(IpAddr::V6(ip), addr.port())).await.map(drop),
        }
    }

    /// 收一个报文，返回它的长度和来源。IPv4 的来源给的是 IPv4 地址，不是映射地址。
    /// 比 `buf` 长的报文被截断。可以放在 `select!` 里：被取消时不会丢报文。
    ///
    /// # Errors
    ///
    /// 系统报错。有的系统会把上一次发送引起的"端口不可达"报在这里。
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        loop {
            if let Some(v6) = self.v6.get() {
                let received = tokio::select! {
                    ready = self.v4.readable() => {
                        ready?;
                        self.v4.try_recv_from(buf)
                    }
                    ready = v6.readable() => {
                        ready?;
                        v6.try_recv_from(buf)
                    }
                };
                match received {
                    Ok((len, from)) => return Ok((len, SocketAddr::new(from.ip().to_canonical(), from.port()))),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => return Err(error),
                }
            }
            let notified = self.v6_ready.notified();
            tokio::pin!(notified);
            // 先把等待登记上，再看一次 `v6` 有没有在登记之前刚绑好，免得错过唤醒。
            notified.as_mut().enable();
            if self.v6.get().is_some() {
                continue;
            }
            tokio::select! {
                received = self.v4.recv_from(buf) => {
                    let (len, from) = received?;
                    return Ok((len, SocketAddr::new(from.ip().to_canonical(), from.port())));
                }
                () = &mut notified => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;

    use super::*;

    async fn echo_once(server: &UdpSocket) {
        let mut buf = [0; 64];
        let (len, from) = server.recv_from(&mut buf).await.unwrap();
        server.send_to(&buf[..len], from).await.unwrap();
    }

    #[tokio::test]
    async fn one_port_reaches_ipv4_targets_and_reports_their_addresses_as_ipv4() {
        let socket = OutboundSocket::bind().unwrap();
        let (first, second) = (UdpSocket::bind("127.0.0.1:0").await.unwrap(), UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut seen_ports = Vec::new();
        for server in [&first, &second] {
            let target = server.local_addr().unwrap();
            socket.send_to(b"ping", target).await.unwrap();
            let mut buf = [0; 64];
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            seen_ports.push(from.port());
            server.send_to(&buf[..len], from).await.unwrap();

            let (len, from) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await.unwrap().unwrap();
            assert_eq!((&buf[..len], from), (&b"ping"[..], target), "来源是 IPv4 地址，不是映射地址");
        }
        // 两个目标看到的是同一个来源端口。
        assert_eq!(seen_ports, [socket.port().unwrap(); 2]);
    }

    #[tokio::test]
    async fn the_same_port_reaches_ipv6_targets_when_the_machine_has_ipv6() {
        let Ok(server) = UdpSocket::bind("[::1]:0").await else {
            eprintln!("跳过：这台机器没有 IPv6 的回环地址");
            return;
        };
        let socket = OutboundSocket::bind().unwrap();
        let v4_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut seen_ports = Vec::new();
        // 先发 IPv4 再发 IPv6：IPv6 的 socket 这时才绑，要用和 IPv4 相同的端口号。
        for server in [&v4_server, &server] {
            let target = server.local_addr().unwrap();
            socket.send_to(b"ping", target).await.unwrap();
            let mut buf = [0; 64];
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            seen_ports.push(from.port());
            server.send_to(&buf[..len], from).await.unwrap();

            let (len, from) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await.unwrap().unwrap();
            assert_eq!((&buf[..len], from), (&b"ping"[..], target));
        }
        assert_eq!(seen_ports, [socket.port().unwrap(); 2], "IPv4 和 IPv6 的目标看到的是同一个来源端口");
    }

    #[tokio::test]
    async fn ipv6_takes_another_port_when_the_ipv4_port_number_is_taken_on_ipv6() {
        let Ok(server) = UdpSocket::bind("[::1]:0").await else {
            eprintln!("跳过：这台机器没有 IPv6 的回环地址");
            return;
        };
        let socket = OutboundSocket::bind().unwrap();
        let port = socket.port().unwrap();
        // 别人先在 IPv6 上占了这个端口号。
        let taken = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        taken.set_only_v6(true).unwrap();
        taken.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into()).unwrap();

        let target = server.local_addr().unwrap();
        socket.send_to(b"ping", target).await.unwrap();
        let mut buf = [0; 64];
        let (len, from) = server.recv_from(&mut buf).await.unwrap();
        assert_ne!(from.port(), port, "IPv6 换了一个端口");
        server.send_to(&buf[..len], from).await.unwrap();
        let (len, from) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await.unwrap().unwrap();
        assert_eq!((&buf[..len], from), (&b"ping"[..], target));
        drop(taken);
    }

    #[tokio::test]
    async fn a_waiting_recv_picks_up_the_ipv6_socket_when_the_first_ipv6_send_opens_it() {
        let Ok(server) = UdpSocket::bind("[::1]:0").await else {
            eprintln!("跳过：这台机器没有 IPv6 的回环地址");
            return;
        };
        let socket = Arc::new(OutboundSocket::bind().unwrap());
        let target = server.local_addr().unwrap();
        let reader = Arc::clone(&socket);
        let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();
        let receiving = tokio::spawn(async move {
            let mut buf = [0; 64];
            let (len, from) = {
                let recv = reader.recv_from(&mut buf);
                tokio::pin!(recv);
                // 先显式轮询一次并确认返回 Pending，保证 `recv_from` 已经挂在只等 v4 和 `v6_ready` 的分支上。
                assert!(std::future::poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx))).await.is_pending());
                let _ = waiting_tx.send(());
                tokio::time::timeout(Duration::from_secs(5), recv).await.unwrap().unwrap()
            };
            (buf[..len].to_vec(), from)
        });
        waiting_rx.await.unwrap();
        socket.send_to(b"wake-v6", target).await.unwrap();
        echo_once(&server).await;
        assert_eq!(receiving.await.unwrap(), (b"wake-v6".to_vec(), target));
    }

    #[tokio::test]
    async fn an_outbound_socket_never_shares_an_ipv4_port_with_existing_loopback_sockets() {
        let mut held = Vec::new();
        let mut ports = HashSet::new();
        for _ in 0..64 {
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            ports.insert(socket.local_addr().unwrap().port());
            held.push(socket);
        }
        for _ in 0..512 {
            let outbound = OutboundSocket::bind().unwrap();
            let port = outbound.port().unwrap();
            assert!(!ports.contains(&port), "出站端口 {port} 和已有的回环 IPv4 socket 撞了");
        }
        drop(held);
    }
}
