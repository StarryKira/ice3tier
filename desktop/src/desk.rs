//! 界面这一侧的状态：后台最新交来的 [`Link`]、哪件事正在做、要给人看的一句话。窗口和菜单栏图标都看着它。

use std::time::Duration;

use gpui_kit::{App, AppContext, Context, Entity, EventEmitter, Task};
use i3t_model::local::CoreState;
use tokio::sync::mpsc;

use crate::core::{Action, Kind, Link, Node, Request, Update};
use crate::service::Service;
use crate::texts::texts;

/// 一句"已复制"之类的话显示多久。
const NOTE: Duration = Duration::from_secs(2);

/// 给人看的一句话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// 没做成：留着，直到下一件事开始或者被关掉。
    Error(String),
    /// 做成了的小事（复制了地址）：过一会儿自己消失。
    Note(String),
}

/// 加入网络成功了（Core 回答了 `join`）：窗口据此清掉输入框里的令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Joined;

pub struct Desk {
    pub link: Link,
    /// 正在做的事：它的按钮转圈，别的按钮置灰。
    pub busy: Option<Kind>,
    pub notice: Option<Notice>,
    /// 端点是系统服务的：没人在听时才谈得上安装、启动服务。
    pub system: bool,
    requests: mpsc::UnboundedSender<Request>,
    fading: Option<Task<()>>,
}

impl Desk {
    /// 开始听后台交来的更新。
    pub fn new(
        requests: mpsc::UnboundedSender<Request>,
        updates: smol::channel::Receiver<Update>,
        system: bool,
        cx: &mut App,
    ) -> Entity<Self> {
        let desk = cx.new(|_| Self { link: Link::Connecting, busy: None, notice: None, system, requests, fading: None });
        let weak = desk.downgrade();
        cx.spawn(async move |cx| {
            while let Ok(update) = updates.recv().await {
                if weak.update(cx, |desk, cx| desk.apply(update, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        desk
    }

    fn apply(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Link(link) => self.link = link,
            Update::Done(kind, done) => {
                if self.busy == Some(kind) {
                    self.busy = None;
                }
                match done {
                    Ok(()) if kind == Kind::Join => cx.emit(Joined),
                    Ok(()) => {}
                    Err(said) => self.notice = Some(Notice::Error(said)),
                }
            }
        }
        cx.notify();
    }

    /// 做一件事。已经有一件在做时不做：按钮这时是灰的，菜单栏菜单里的可能还点得到。
    pub fn act(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(action.kind());
        self.notice = None;
        if self.requests.send(Request::Act(action)).is_err() {
            self.busy = None;
            self.notice = Some(Notice::Error(texts().error.not_connected.to_owned()));
        }
        cx.notify();
    }

    /// 马上重新问一次。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        let _ = self.requests.send(Request::Refresh);
        cx.notify();
    }

    /// 显示一句过一会儿就消失的话。
    pub fn note(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice = Some(Notice::Note(text.clone()));
        self.fading = Some(cx.spawn(async move |desk, cx| {
            cx.background_executor().timer(NOTE).await;
            let _ = desk.update(cx, |desk, cx| {
                if desk.notice == Some(Notice::Note(text)) {
                    desk.notice = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.notify();
    }
}

impl EventEmitter<Joined> for Desk {}

/// 状态的颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 连上了，节点在运行。
    Good,
    /// 正在变：连接、启动、加入。
    Busy,
    /// 要有人处理。
    Bad,
    /// 停着，等人去开。
    Quiet,
}

/// 一个短语说清现在怎么样：窗口顶上、菜单栏菜单的第一行。
pub fn headline(link: &Link) -> (&'static str, Tone) {
    let t = &texts().status;
    match link {
        Link::Connecting => (t.connecting, Tone::Busy),
        Link::Absent(Service::NotInstalled) => (t.not_installed, Tone::Quiet),
        Link::Absent(Service::Stopped) => (t.stopped, Tone::Quiet),
        Link::Absent(Service::Running | Service::Unknown) | Link::Missing(_) | Link::Failed(_) => (t.unreachable, Tone::Bad),
        Link::Unauthorized(_) => (t.not_allowed, Tone::Bad),
        Link::Connected(node) => node_headline(node),
    }
}

/// 连上了时，按节点的阶段。
pub fn node_headline(node: &Node) -> (&'static str, Tone) {
    let t = &texts().status;
    match &node.state {
        CoreState::Running => (t.running, Tone::Good),
        CoreState::Down => (t.down, Tone::Quiet),
        CoreState::Unjoined => (t.unjoined, Tone::Quiet),
        CoreState::Revoked => (t.revoked, Tone::Bad),
        CoreState::Rejected => (t.rejected, Tone::Bad),
        CoreState::Joining => (t.joining, Tone::Busy),
        CoreState::Starting => (t.starting, Tone::Busy),
        CoreState::Restarting { .. } => (t.restarting, Tone::Busy),
        CoreState::Stopping => (t.stopping, Tone::Busy),
        CoreState::ConfigError { .. } => (t.config_error, Tone::Bad),
        CoreState::Backoff { .. } => (t.backoff, Tone::Bad),
        CoreState::Unknown => (t.unknown, Tone::Quiet),
    }
}
