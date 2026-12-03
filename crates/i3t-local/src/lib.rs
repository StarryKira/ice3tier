//! 节点本机 RPC 的客户端一侧。命令行（`i3t status`、`i3t join`……）和桌面程序都经它和正在运行的节点（Core）说话。
//!
//! - [`Endpoint`]：端点在哪里。Core 和客户端按同一个规则从状态目录推出来。
//! - [`frame`]：帧。4 字节大端长度加一个 JSON 对象，消息的样子见 [`i3t_model::local`]。
//! - [`Client`]：连上、确认对面是 Core、握手，然后一问一答。出的错是带类型的（[`OpenError`]、[`CallError`]），
//!   用哪种语言说给人听由调用方定：这个 crate 里没有界面文字。
//!
//! 这里不碰状态目录里的任何文件，也不依赖节点的实现（`i3t-agent`）：依赖它的程序读写不了节点的状态，只能请 Core 去做。
//! Core 一侧（监听、取对端身份、授权、分发）在 `i3t-agent` 里，它用这里的端点规则和帧。
//!
//! [`unix`] 和 [`windows`] 里是两端都要用的几个系统调用。

mod client;
mod endpoint;
pub mod frame;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

pub use client::{CallError, Client, ConnectError, Greeting, OpenError, connect};
pub use endpoint::{Endpoint, system_state_dir};
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

/// 连上 Core 之后的那条连接：Unix 上是 Unix 域套接字，Windows 上是命名管道的客户端一头。
pub type Stream = platform::Stream;
