//! 那个小窗口：顶上是节点连没连上和连接开关；中间是本机和网络里的设备，或者节点不在运行时下一步该做什么
//! （安装服务、启动服务、把我加进来、加入网络……）；底下是版本和不常用的两件事（离开网络、卸载服务）。

use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, ClipboardItem, Context, Entity, FontWeight, Global, Hsla, InteractiveElement,
    IntoElement, ParentElement, PromptLevel, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, actions, div, px, size,
};
use i3t_model::local::CoreState;

use crate::core::{Action, Kind, Link, Node, Path};
use crate::desk::{Desk, Joined, Notice, Tone, headline, node_headline};
use crate::service::{Elevated, Service};
use crate::texts::texts;

actions!(ice3tier, [CloseWindow]);

/// 退避页上的倒计时多久重画一次：不到一秒，每个秒数都显示得到。
const COUNTDOWN: std::time::Duration = std::time::Duration::from_millis(500);

/// 看系统服务日志的命令，写在"服务在运行，接口没有打开"里。
const SERVICE_LOGS: &str = if cfg!(windows) { "i3t service logs" } else { "sudo i3t service logs" };

/// 开着的那个窗口。
struct Opened(AnyWindowHandle);

impl Global for Opened {}

/// 打开窗口；已经开着时把它拿到前面来。
pub fn open(desk: Entity<Desk>, cx: &mut App) {
    if let Some(Opened(handle)) = cx.try_global::<Opened>().map(|opened| Opened(opened.0))
        && handle.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        cx.activate(true);
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(360.), px(540.)), cx))),
        titlebar: Some(TitlebarOptions { title: Some("ice3tier".into()), ..TitlebarOptions::default() }),
        app_id: Some("com.github.fuqiuluo.ice3tier.desktop".into()),
        ..WindowOptions::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Panel::new(desk, window, cx))) {
        Ok((handle, _)) => {
            cx.set_global(Opened(handle));
            cx.activate(true);
            #[cfg(feature = "snapshot")]
            snapshots(handle, cx);
        }
        Err(error) => eprintln!("打不开窗口：{error:#}"),
    }
}

/// 开发用：每秒把窗口渲染进 `I3T_DESKTOP_SNAPSHOT` 指的 PNG。
#[cfg(feature = "snapshot")]
fn snapshots(handle: AnyWindowHandle, cx: &mut App) {
    let Some(path) = std::env::var_os("I3T_DESKTOP_SNAPSHOT") else { return };
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
            let rendered = handle.update(cx, |_, window, _| window.render_to_image());
            match rendered {
                Ok(Ok(image)) => {
                    if let Err(error) = image.save(&path) {
                        eprintln!("截图写不进去：{error}");
                    }
                }
                Ok(Err(error)) => eprintln!("截不了图：{error:#}"),
                Err(_) => break,
            }
        }
    })
    .detach();
}

pub struct Panel {
    desk: Entity<Desk>,
    token: Entity<InputState>,
    /// 节点在退避时，按时重画倒计时：后台只在 Core 的回答变了时才交来更新，退避时它每次都一样。
    countdown: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Panel {
    fn new(desk: Entity<Desk>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let token = cx.new(|cx| InputState::new(window, cx).placeholder(texts().page.token));
        let subscriptions = vec![
            cx.observe(&desk, |_, _, cx| cx.notify()),
            // 加入成功了才清掉令牌：它只能用一次，已经用掉了。没成时留着，改一改再试。
            // 不按"加入过网络"来清：被吊销、被拒绝的节点还记着原来的网络，那时清掉就把刚贴进去的令牌丢了。
            cx.subscribe_in(&desk, window, |this, _, _: &Joined, window, cx| {
                this.token.update(cx, |state, cx| state.set_value("", window, cx));
            }),
            cx.subscribe_in(&token, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.join(cx);
                }
            }),
        ];
        Self { desk, token, countdown: None, _subscriptions: subscriptions }
    }

    fn act(&self, action: Action, cx: &mut Context<Self>) {
        self.desk.update(cx, |desk, cx| desk.act(action, cx));
    }

    /// 加入按钮和输入框里的回车都走这里：按钮置灰时（只能看的账户）回车也不发。
    fn join(&self, cx: &mut Context<Self>) {
        let allowed = matches!(&self.desk.read(cx).link, Link::Connected(node) if node.can_operate());
        let token = self.token.read(cx).value().trim().to_owned();
        if allowed && !token.is_empty() {
            self.act(Action::Join(token), cx);
        }
    }

    /// 节点在退避时开着倒计时的定时重画，不在了就停。
    fn count_down(&mut self, link: &Link, cx: &mut Context<Self>) {
        let backoff = matches!(link, Link::Connected(node) if matches!(node.state, CoreState::Backoff { .. }));
        if !backoff {
            self.countdown = None;
        } else if self.countdown.is_none() {
            self.countdown = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(COUNTDOWN).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn copy(&self, address: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(address.to_owned()));
        self.desk.update(cx, |desk, cx| desk.note((texts().device.copied)(address), cx));
    }

    /// 先问一句，确定了才做。
    fn confirm(&self, question: &str, detail: &str, yes: &str, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(PromptLevel::Warning, question, Some(detail), &[yes, texts().menu.cancel], cx);
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| this.act(action, cx));
            }
        })
        .detach();
    }

    fn header(&self, link: &Link, busy: Option<Kind>, cx: &mut Context<Self>) -> AnyElement {
        let (said, tone) = headline(link);
        let network = match link {
            Link::Connected(node) => node.identity.network.clone(),
            _ => None,
        };
        let subtitle = network.map_or_else(|| said.to_owned(), |network| format!("{said} · {network}"));
        // 加入过网络、不在等人处理的阶段时才有开关；转圈的阶段里置灰。
        let switch = match link {
            Link::Connected(node) if node.joined() => match node.state {
                CoreState::Unjoined | CoreState::Revoked | CoreState::Rejected | CoreState::ConfigError { .. } | CoreState::Unknown => None,
                CoreState::Down => Some((false, true)),
                CoreState::Running | CoreState::Backoff { .. } => Some((true, true)),
                CoreState::Starting | CoreState::Joining | CoreState::Restarting { .. } | CoreState::Stopping => Some((true, false)),
            }
            .map(|(on, settled)| (on, settled && node.can_operate() && busy.is_none())),
            _ => None,
        };
        let theme = cx.theme();
        h_flex()
            .px_4()
            .py_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(dot(tone_color(tone, cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("ice3tier"))
                    .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(subtitle)),
            )
            .when_some(switch, |this, (on, enabled)| {
                this.child(
                    Switch::new("connect")
                        .checked(on)
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, on: &bool, _, cx| this.act(if *on { Action::Up } else { Action::Down }, cx))),
                )
            })
            .into_any_element()
    }

    fn notice(&self, notice: &Notice, cx: &mut Context<Self>) -> AnyElement {
        let alert = match notice {
            Notice::Error(said) => Alert::error("notice", said.clone()),
            Notice::Note(said) => Alert::success("notice", said.clone()),
        };
        div()
            .px_4()
            .pt_3()
            .child(alert.on_close(cx.listener(|this, _, _, cx| this.desk.update(cx, |desk, cx| desk.dismiss(cx)))))
            .into_any_element()
    }

    fn body(&self, link: &Link, busy: Option<Kind>, system: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = &texts().page;
        let elevated = |id: &'static str, label: &'static str, elevated: Elevated, cx: &mut Context<Self>| {
            Button::new(id)
                .primary()
                .label(label)
                .loading(busy == Some(Kind::Elevated(elevated)))
                .disabled(busy.is_some())
                .on_click(cx.listener(move |this, _, _, cx| this.act(Action::Elevated(elevated), cx)))
        };
        let retry = |cx: &mut Context<Self>| {
            Button::new("retry").label(t.retry).on_click(cx.listener(|this, _, _, cx| this.desk.update(cx, |desk, cx| desk.refresh(cx))))
        };
        match link {
            Link::Connecting => waiting(t.connecting),
            Link::Absent(Service::NotInstalled | Service::Unknown) => {
                page(t.install_title, t.install_body, Some(elevated("install", t.install, Elevated::Install, cx)), cx)
            }
            Link::Absent(Service::Stopped) => page(t.start_title, t.start_body, Some(elevated("start", t.start, Elevated::Start, cx)), cx),
            Link::Absent(Service::Running) => page(t.unreachable_title, (t.no_endpoint)(SERVICE_LOGS), Some(retry(cx)), cx),
            Link::Missing(endpoint) => page(t.unreachable_title, (t.not_found)(endpoint), Some(retry(cx)), cx),
            Link::Failed(said) => page(t.unreachable_title, said.clone(), Some(retry(cx)), cx),
            // 只有系统服务才替人提权加进去；`--state-dir` 指定的节点是自己在终端里运行的。
            Link::Unauthorized(said) => {
                let allow = system.then(|| elevated("allow", t.allow_me, Elevated::AllowMe, cx));
                page(t.allow_title, said.clone(), allow, cx)
            }
            Link::Connected(node) => self.node(node, busy, cx),
        }
    }

    /// 连上了：按节点的阶段。
    fn node(&self, node: &Node, busy: Option<Kind>, cx: &mut Context<Self>) -> AnyElement {
        let t = &texts().page;
        let operate = node.can_operate() && busy.is_none();
        let restart = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
            Button::new(id)
                .primary()
                .label(label)
                .loading(busy == Some(Kind::Restart))
                .disabled(!operate)
                .on_click(cx.listener(|this, _, _, cx| this.act(Action::Restart, cx)))
        };
        let page = match &node.state {
            CoreState::Running => return self.devices(node, cx),
            CoreState::Unjoined => self.join_form(t.join_title, t.join_body, node, busy, cx),
            CoreState::Revoked => self.join_form(texts().status.revoked, t.revoked_body, node, busy, cx),
            CoreState::Rejected => self.join_form(texts().status.rejected, t.rejected_body, node, busy, cx),
            CoreState::Down => {
                let up = Button::new("up")
                    .primary()
                    .label(texts().menu.connect)
                    .loading(busy == Some(Kind::Up))
                    .disabled(!operate)
                    .on_click(cx.listener(|this, _, _, cx| this.act(Action::Up, cx)));
                page(texts().status.down, t.down_body, Some(up), cx)
            }
            CoreState::ConfigError { message, path } => {
                // Core 的说明里一般已经写了是哪个文件。
                let said =
                    if message.contains(path.as_str()) { message.clone() } else { format!("{message}\n\n{}", (t.config_path)(path)) };
                page(t.config_error_title, said, Some(restart("reload", t.reload, cx)), cx)
            }
            CoreState::Backoff { message, retry_at } => {
                let left = i3t_model::local::parse_timestamp(retry_at)
                    .and_then(|at| at.duration_since(std::time::SystemTime::now()).ok())
                    .map(|left| (t.retry_in)(left.as_secs().max(1)));
                let said = left.map_or_else(|| message.clone(), |left| format!("{message}\n\n{left}"));
                page(t.backoff_title, said, Some(restart("retry-now", t.retry_now, cx)), cx)
            }
            CoreState::Starting | CoreState::Joining | CoreState::Restarting { .. } | CoreState::Stopping | CoreState::Unknown => {
                return waiting(node_headline(node).0);
            }
        };
        if node.can_operate() {
            page
        } else {
            v_flex().child(page).child(div().px_4().text_xs().text_color(cx.theme().muted_foreground).child(t.read_only)).into_any_element()
        }
    }

    fn join_form(&self, title: &str, body: &str, node: &Node, busy: Option<Kind>, cx: &mut Context<Self>) -> AnyElement {
        let t = &texts().page;
        let button = Button::new("join")
            .primary()
            .label(t.join)
            .loading(busy == Some(Kind::Join))
            .disabled(!node.can_operate() || busy.is_some())
            .on_click(cx.listener(|this, _, _, cx| this.join(cx)));
        v_flex()
            .gap_3()
            .p_4()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title.to_owned()))
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(body.to_owned()))
            .child(Input::new(&self.token))
            .child(h_flex().justify_end().child(button))
            .into_any_element()
    }

    /// 节点在运行：本机，和网络里的设备。点一行复制它的地址。
    fn devices(&self, node: &Node, cx: &mut Context<Self>) -> AnyElement {
        let t = &texts().device;
        let name = node.identity.node.clone().unwrap_or_default();
        let this_device = node.identity.virtual_ip.map(|address| {
            let detail = node.identity.fqdn.clone().unwrap_or_default();
            self.row("self", 0, &name, &detail, address.to_string(), Some(Path::Direct), cx)
        });
        let rows: Vec<AnyElement> = node
            .peers
            .iter()
            .enumerate()
            .map(|(index, peer)| {
                let route = match (peer.path, peer.rtt_ms) {
                    (Path::Direct, Some(rtt)) => format!("{} · {rtt} ms", t.direct),
                    (Path::Relay, Some(rtt)) => format!("{} · {rtt} ms", t.relay),
                    (Path::Direct, None) => t.direct.to_owned(),
                    (Path::Relay, None) => t.relay.to_owned(),
                    (Path::None, _) => t.unreachable.to_owned(),
                };
                let address = peer.address.map(|address| address.to_string()).unwrap_or_default();
                self.row("peer", index, &peer.name, &route, address, Some(peer.path), cx)
            })
            .collect();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .p_2()
            .child(section(t.this_device, muted))
            .children(this_device)
            .child(section(&(t.devices)(rows.len()), muted))
            .when(rows.is_empty(), |this| this.child(div().px_2().py_1().text_sm().text_color(muted).child(t.no_devices)))
            .children(rows)
            .into_any_element()
    }

    #[expect(clippy::too_many_arguments, reason = "一行的各个部分")]
    fn row(
        &self,
        id: &'static str,
        index: usize,
        name: &str,
        detail: &str,
        address: String,
        path: Option<Path>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let color = match path {
            Some(Path::Direct) => theme.success,
            Some(Path::Relay) => theme.warning,
            _ => theme.muted_foreground,
        };
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let copyable = !address.is_empty();
        h_flex()
            .id((id, index))
            .px_2()
            .py_1p5()
            .gap_3()
            .rounded_md()
            .child(dot(color))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().truncate().child(name.to_owned()))
                    .child(div().text_xs().text_color(muted).truncate().child(detail.to_owned())),
            )
            .child(div().text_sm().text_color(muted).child(address.clone()))
            .when(copyable, |this| {
                this.cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.copy(&address, cx)))
            })
            .into_any_element()
    }

    fn footer(&self, link: &Link, busy: Option<Kind>, system: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = &texts().menu;
        let core = match link {
            Link::Connected(node) => Some(node.version.as_str()),
            _ => None,
        };
        let version = (t.version)(env!("CARGO_PKG_VERSION"), core);
        let leave = matches!(link, Link::Connected(node) if node.can_leave());
        // 服务装着（连得上，或者服务管理器说它在）时才谈得上卸载。
        let installed =
            system && matches!(link, Link::Connected(_) | Link::Unauthorized(_) | Link::Absent(Service::Stopped | Service::Running));
        let theme = cx.theme();
        h_flex()
            .px_4()
            .py_2()
            .gap_1()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(version))
            .when(leave, |this| {
                this.child(Button::new("leave").ghost().xsmall().label(t.leave).disabled(busy.is_some()).on_click(cx.listener(
                    |this, _, window, cx| this.confirm(t.leave_question, t.leave_detail, t.leave_confirm, Action::Leave, window, cx),
                )))
            })
            .when(installed, |this| {
                this.child(Button::new("uninstall").ghost().xsmall().label(t.uninstall).disabled(busy.is_some()).on_click(cx.listener(
                    |this, _, window, cx| {
                        let action = Action::Elevated(Elevated::Uninstall);
                        this.confirm(t.uninstall_question, t.uninstall_detail, t.uninstall_confirm, action, window, cx);
                    },
                )))
            })
            .into_any_element()
    }
}

impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (link, busy, notice, system) = {
            let desk = self.desk.read(cx);
            (desk.link.clone(), desk.busy, desk.notice.clone(), desk.system)
        };
        self.count_down(&link, cx);
        let header = self.header(&link, busy, cx);
        let notice = notice.map(|notice| self.notice(&notice, cx));
        let body = self.body(&link, busy, system, cx);
        let footer = self.footer(&link, busy, system, cx);
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|_, _: &CloseWindow, window, _| window.remove_window()))
            .child(header)
            .children(notice)
            .child(div().id("body").flex_1().min_h_0().overflow_y_scroll().child(body))
            .child(footer)
    }
}

/// 一页说明：标题、一段话、一个按钮。
fn page(title: &str, body: impl Into<SharedString>, button: Option<Button>, cx: &App) -> AnyElement {
    v_flex()
        .gap_3()
        .p_4()
        .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title.to_owned()))
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(body.into()))
        .when_some(button, |this, button| this.child(h_flex().justify_end().child(button)))
        .into_any_element()
}

fn waiting(said: &str) -> AnyElement {
    h_flex().gap_2().p_4().child(Spinner::new()).child(div().text_sm().child(said.to_owned())).into_any_element()
}

fn section(title: &str, color: Hsla) -> impl IntoElement {
    div().px_2().pt_3().pb_1().text_xs().font_weight(FontWeight::MEDIUM).text_color(color).child(title.to_owned())
}

fn dot(color: Hsla) -> impl IntoElement {
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Good => theme.success,
        Tone::Busy => theme.warning,
        Tone::Bad => theme.danger,
        Tone::Quiet => theme.muted_foreground,
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{TestAppContext, VisualTestContext};
    use i3t_model::local::{Identity, Role};
    use tokio::sync::mpsc;

    use super::*;
    use crate::core::{Request, Update};

    fn node(state: CoreState, role: Role) -> Node {
        let joined = state != CoreState::Unjoined;
        let identity = Identity {
            network: joined.then(|| "corp".to_owned()),
            controller: joined.then(|| "https://controller.example".to_owned()),
            node: joined.then(|| "mac-mini".to_owned()),
            virtual_ip: joined.then(|| std::net::Ipv4Addr::new(10, 66, 0, 1)),
            ..Identity::default()
        };
        Node { version: "0.1.34".into(), role, state, identity, peers: Vec::new() }
    }

    /// 开一个窗口，界面看到的是 `link`。返回窗口、窗口里的界面，和界面发给后台的请求。
    fn open(cx: &mut TestAppContext, link: Link) -> (Entity<Panel>, &mut VisualTestContext, mpsc::UnboundedReceiver<Request>) {
        let (panel, window, sent, _) = open_live(cx, link);
        (panel, window, sent)
    }

    /// 同 [`open`]，另外给出往界面送更新的一头。
    fn open_live(
        cx: &mut TestAppContext,
        link: Link,
    ) -> (Entity<Panel>, &mut VisualTestContext, mpsc::UnboundedReceiver<Request>, smol::channel::Sender<Update>) {
        cx.update(gpui_kit::init);
        let (requests, sent) = mpsc::unbounded_channel();
        let (updates, received) = smol::channel::unbounded();
        let desk = cx.update(|cx| Desk::new(requests, received, true, cx));
        updates.try_send(Update::Link(link)).unwrap();
        let (panel, window) = cx.add_window_view(|window, cx| Panel::new(desk, window, cx));
        window.run_until_parked();
        (panel, window, sent, updates)
    }

    fn click(window: &mut VisualTestContext, id: &'static str) {
        window.update(|window, cx| window.click(id, cx));
        window.run_until_parked();
    }

    fn acted(sent: &mut mpsc::UnboundedReceiver<Request>) -> Option<Action> {
        match sent.try_recv() {
            Ok(Request::Act(action)) => Some(action),
            _ => None,
        }
    }

    fn connected(state: CoreState, role: Role) -> Link {
        Link::Connected(Box::new(node(state, role)))
    }

    /// 往输入框里填令牌，返回输入框。
    fn type_token(panel: &Entity<Panel>, window: &mut VisualTestContext, text: &str) -> Entity<InputState> {
        let token = window.read(|cx| panel.read(cx).token.clone());
        window.update(|window, cx| token.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx)));
        token
    }

    fn token_text(window: &mut VisualTestContext, token: &Entity<InputState>) -> String {
        window.read(|cx| token.read(cx).value().to_string())
    }

    /// 在输入框里按回车。
    fn press_enter(window: &mut VisualTestContext, token: &Entity<InputState>) {
        window.update(|window, cx| token.update(cx, |state, cx| state.focus(window, cx)));
        window.simulate_keystrokes("enter");
        window.run_until_parked();
    }

    #[gpui_kit::test]
    fn without_the_service_the_one_thing_to_do_is_install_it(cx: &mut TestAppContext) {
        let (_, window, mut sent) = open(cx, Link::Absent(Service::NotInstalled));
        click(window, "install");
        assert_eq!(acted(&mut sent), Some(Action::Elevated(Elevated::Install)));
        // 在做的时候再点不再发。
        click(window, "install");
        assert_eq!(acted(&mut sent), None);
    }

    #[gpui_kit::test]
    fn a_stopped_service_is_started_and_a_refused_account_asks_to_be_let_in(cx: &mut TestAppContext) {
        let (_, window, mut sent) = open(cx, Link::Absent(Service::Stopped));
        click(window, "start");
        assert_eq!(acted(&mut sent), Some(Action::Elevated(Elevated::Start)));

        let (_, window, mut sent) = open(cx, Link::Unauthorized("ask an admin".into()));
        click(window, "allow");
        assert_eq!(acted(&mut sent), Some(Action::Elevated(Elevated::AllowMe)));
    }

    #[gpui_kit::test]
    fn the_token_typed_in_is_what_join_sends(cx: &mut TestAppContext) {
        let (panel, window, mut sent, updates) = open_live(cx, connected(CoreState::Unjoined, Role::Operator));
        let token = type_token(&panel, window, "  i3t-token  ");
        click(window, "join");
        assert_eq!(acted(&mut sent), Some(Action::Join("i3t-token".into())));
        // 加入了：输入框里的令牌清掉。
        updates.try_send(Update::Done(Kind::Join, Ok(()))).unwrap();
        updates.try_send(Update::Link(connected(CoreState::Running, Role::Operator))).unwrap();
        window.run_until_parked();
        assert_eq!(token_text(window, &token), "");
    }

    #[gpui_kit::test]
    fn a_revoked_node_keeps_the_new_token_until_the_join_works(cx: &mut TestAppContext) {
        // 被吊销的节点还记着原来的网络。
        let (panel, window, mut sent, updates) = open_live(cx, connected(CoreState::Revoked, Role::Operator));
        let token = type_token(&panel, window, "i3t-new");
        click(window, "join");
        assert_eq!(acted(&mut sent), Some(Action::Join("i3t-new".into())));
        assert_eq!(token_text(window, &token), "i3t-new", "等 Core 回答时还在");
        updates.try_send(Update::Done(Kind::Join, Err("expired".into()))).unwrap();
        window.run_until_parked();
        assert_eq!(token_text(window, &token), "i3t-new", "没加入成，留着再试");
        click(window, "join");
        assert_eq!(acted(&mut sent), Some(Action::Join("i3t-new".into())));
        updates.try_send(Update::Done(Kind::Join, Ok(()))).unwrap();
        window.run_until_parked();
        assert_eq!(token_text(window, &token), "");
    }

    #[gpui_kit::test]
    fn enter_joins_like_the_button_and_not_for_a_reader(cx: &mut TestAppContext) {
        let (panel, window, mut sent) = open(cx, connected(CoreState::Unjoined, Role::Operator));
        let token = type_token(&panel, window, "i3t-token");
        press_enter(window, &token);
        assert_eq!(acted(&mut sent), Some(Action::Join("i3t-token".into())));

        let (panel, window, mut sent) = open(cx, connected(CoreState::Unjoined, Role::Reader));
        let token = type_token(&panel, window, "i3t-token");
        press_enter(window, &token);
        assert_eq!(acted(&mut sent), None, "只能看的账户按回车也不发令牌");
    }

    #[gpui_kit::test]
    fn the_retry_countdown_ticks_only_while_backing_off(cx: &mut TestAppContext) {
        let retry_at = i3t_model::local::timestamp(std::time::SystemTime::now() + std::time::Duration::from_secs(30), false);
        let backoff = CoreState::Backoff { message: "port taken".into(), retry_at };
        let (panel, window, _, updates) = open_live(cx, connected(backoff, Role::Operator));
        // 后台没有再交来更新，窗口也每隔一会儿重画。
        let redrawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = redrawn.clone();
        let _watch = window.update(|_, cx| cx.observe(&panel, move |_, _| counted.set(counted.get() + 1)));
        let after_a_second = |window: &mut VisualTestContext| {
            let before = redrawn.get();
            window.executor().advance_clock(std::time::Duration::from_secs(1));
            window.run_until_parked();
            redrawn.get() - before
        };
        assert!(after_a_second(window) >= 2);
        updates.try_send(Update::Link(connected(CoreState::Running, Role::Operator))).unwrap();
        window.run_until_parked();
        assert!(window.read(|cx| panel.read(cx).countdown.is_none()));
        assert_eq!(after_a_second(window), 0, "不在退避了就不再重画");
    }

    #[gpui_kit::test]
    fn the_switch_disconnects_a_running_node_and_the_button_connects_a_stopped_one(cx: &mut TestAppContext) {
        let (_, window, mut sent) = open(cx, Link::Connected(Box::new(node(CoreState::Running, Role::Operator))));
        click(window, "connect");
        assert_eq!(acted(&mut sent), Some(Action::Down));

        let (_, window, mut sent) = open(cx, Link::Connected(Box::new(node(CoreState::Down, Role::Operator))));
        click(window, "up");
        assert_eq!(acted(&mut sent), Some(Action::Up));
    }

    #[gpui_kit::test]
    fn a_reader_can_look_but_not_change(cx: &mut TestAppContext) {
        let (_, window, mut sent) = open(cx, Link::Connected(Box::new(node(CoreState::Running, Role::Reader))));
        click(window, "connect");
        assert_eq!(acted(&mut sent), None);
        window.update(|window, _| assert!(window.try_find("leave").is_none(), "只能看的账户没有离开网络"));

        let (_, window, mut sent) = open(cx, Link::Connected(Box::new(node(CoreState::Unjoined, Role::Reader))));
        click(window, "join");
        assert_eq!(acted(&mut sent), None);
    }

    #[gpui_kit::test]
    fn a_static_node_cannot_leave(cx: &mut TestAppContext) {
        let mut running = node(CoreState::Running, Role::Operator);
        window_has_leave(cx, Link::Connected(Box::new(running.clone())), true);
        running.identity.controller = None;
        window_has_leave(cx, Link::Connected(Box::new(running)), false);
    }

    #[gpui_kit::test]
    fn leave_is_offered_only_where_the_core_takes_it(cx: &mut TestAppContext) {
        let backoff = CoreState::Backoff { message: "port taken".into(), retry_at: String::new() };
        for state in [CoreState::Running, CoreState::Down, backoff, CoreState::Revoked, CoreState::Rejected] {
            window_has_leave(cx, connected(state, Role::Operator), true);
        }
        // 已经加入过的节点在这些阶段也还有网络和 controller，Core 却一定拒绝 `leave`。
        let broken = CoreState::ConfigError { message: "bad port".into(), path: "/etc/i3t/config.toml".into() };
        let restarting = CoreState::Restarting { reason: i3t_model::local::RestartReason::Settings };
        for state in [broken, CoreState::Starting, restarting, CoreState::Joining, CoreState::Stopping, CoreState::Unknown] {
            window_has_leave(cx, connected(state, Role::Operator), false);
        }
    }

    fn window_has_leave(cx: &mut TestAppContext, link: Link, expected: bool) {
        let (_, window, _) = open(cx, link);
        window.update(|window, _| assert_eq!(window.try_find("leave").is_some(), expected));
    }
}
