//! `i3t` 命令行的前端：经本机 RPC 问节点程序（Core）、请它做事，把结果写成给人看的样子。
//!
//! - [`Target`]、[`Session`]：连上 Core。连不上时说清楚是哪一种情况、下一步做什么。
//! - [`commands`]：`status`、`routes`、`ping`、`join`、`set`、`key`、`restart`、`down`、`up`、`leave`、`local`、`hosts`。
//! - [`show`]：状态、路由、往返的样子。
//! - [`texts`]：`i3t` 的全部文字，两种语言各一份。
//!
//! 这里不依赖节点的实现（`i3t-agent`），打不开状态目录：对节点的操作只能请 Core 去做。连不上 Core 时报错，不绕过它。
//! 不经 Core 的命令（`run` 本身、装卸服务、写 hosts 文件、改内核参数、清理残留）在程序 `i3t` 里，它们改的是这台机器。

pub mod commands;
mod legacy;
mod session;
pub mod show;
pub mod texts;

pub use session::{INSTALL_SERVICE, SERVICE_LOGS, START_SERVICE, Service, Session, Target, describe};
