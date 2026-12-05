//! 菜单栏图标（Windows 上是通知区域的图标）和它的菜单，照 Tailscale 的样子：第一行是连没连上，然后是连接开关、
//! 本机和网络里的设备（点一下复制地址），再是打开窗口和退出。
//!
//! 菜单由系统画（`tray-icon`），和 GPUI 共用主线程的事件循环；点了哪一项经一个通道交回 GPUI。只在菜单的内容变了时
//! 重建它，延迟这种一直在变的数不放进菜单：菜单开着的时候换掉它会闪。

use std::sync::Arc;

use gpui_kit::{App, ClipboardItem, Entity};
use i3t_model::local::CoreState;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::core::{Action, Link, Path};
use crate::desk::{Desk, Tone, headline};
use crate::icon;
use crate::texts::texts;

/// 菜单里有什么。一样的不重建。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    headline: &'static str,
    connected: bool,
    /// 连接开关：现在是不是开着、点不点得了。没加入网络时没有。
    toggle: Option<(bool, bool)>,
    /// 本机：名字和地址。
    this_device: Option<(String, String)>,
    /// 网络里的设备：名字和地址（没有地址的点不了）。
    devices: Vec<(String, Option<String>)>,
}

impl Shown {
    fn of(desk: &Desk) -> Self {
        let (headline, tone) = headline(&desk.link);
        let mut shown = Self { headline, connected: tone == Tone::Good, toggle: None, this_device: None, devices: Vec::new() };
        if let Link::Connected(node) = &desk.link {
            let operate = node.can_operate() && desk.busy.is_none();
            shown.toggle = match node.state {
                _ if !node.joined() => None,
                CoreState::Down => Some((false, operate)),
                CoreState::Running | CoreState::Backoff { .. } => Some((true, operate)),
                _ => None,
            };
            if node.state == CoreState::Running {
                shown.this_device =
                    node.identity.virtual_ip.map(|address| (node.identity.node.clone().unwrap_or_default(), address.to_string()));
                shown.devices = node
                    .peers
                    .iter()
                    .map(|peer| (peer.name.clone(), peer.address.filter(|_| peer.path != Path::None).map(|address| address.to_string())))
                    .collect();
            }
        }
        shown
    }

    fn menu(&self) -> Menu {
        let (t, menu_t) = (&texts().tray, &texts().menu);
        let menu = Menu::new();
        // 出错只可能是同一个菜单项加了两次，这里不会。
        let _ = menu.append(&MenuItem::with_id("status", format!("ice3tier · {}", self.headline), false, None));
        if let Some((on, enabled)) = self.toggle {
            let (id, label) = if on { ("down", t.disconnect) } else { ("up", menu_t.connect) };
            let _ = menu.append(&MenuItem::with_id(id, label, enabled, None));
        }
        if self.this_device.is_some() || !self.devices.is_empty() {
            let _ = menu.append(&PredefinedMenuItem::separator());
        }
        if let Some((name, address)) = &self.this_device {
            let _ = menu.append(&MenuItem::with_id(copy_id(address), (t.this_device)(name, address), true, None));
        }
        if !self.devices.is_empty() {
            let devices = Submenu::new(t.network_devices, true);
            for (name, address) in &self.devices {
                let item = match address {
                    Some(address) => MenuItem::with_id(copy_id(address), format!("{name}    {address}"), true, None),
                    None => MenuItem::new(name, false, None),
                };
                let _ = devices.append(&item);
            }
            let _ = menu.append(&devices);
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id("open", t.open, true, None));
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id("quit", t.quit, true, None));
        menu
    }
}

fn copy_id(address: &str) -> String {
    format!("copy:{address}")
}

/// 图标：macOS 上是模板图（系统按菜单栏的深浅上色），Windows 上是彩色的。
fn icon(connected: bool) -> Option<Icon> {
    let color = if cfg!(target_os = "macos") {
        [0, 0, 0]
    } else if connected {
        [0x3b, 0x9e, 0xe8]
    } else {
        [0x9a, 0x9a, 0x9a]
    };
    Icon::from_rgba(icon::rgba(connected, color), icon::SIZE, icon::SIZE).ok()
}

/// 放上菜单栏图标，跟着 `desk` 更新。放不上（比如 Windows 上没有通知区域）时只有窗口。
pub fn install(desk: &Entity<Desk>, cx: &mut App) {
    let (clicked, clicks) = smol::channel::unbounded::<MenuId>();
    let handler: Arc<dyn Fn(MenuEvent) + Send + Sync> = Arc::new(move |event: MenuEvent| {
        let _ = clicked.try_send(event.id);
    });
    MenuEvent::set_event_handler(Some(handler));
    let mut shown = Shown::of(desk.read(cx));
    let mut builder = TrayIconBuilder::new().with_tooltip("ice3tier").with_menu(Box::new(shown.menu()));
    if let Some(icon) = icon(shown.connected) {
        #[cfg(target_os = "macos")]
        let with = builder.with_icon_templated(icon);
        #[cfg(not(target_os = "macos"))]
        let with = builder.with_icon(icon);
        builder = with;
    }
    let tray: TrayIcon = match builder.build() {
        Ok(tray) => tray,
        Err(error) => {
            eprintln!("放不上菜单栏图标：{error}");
            return;
        }
    };
    cx.observe(desk, move |desk, cx| {
        let now = Shown::of(desk.read(cx));
        if now == shown {
            return;
        }
        if now.connected != shown.connected {
            #[cfg(target_os = "macos")]
            let _ = tray.set_icon_templated(icon(now.connected));
            #[cfg(not(target_os = "macos"))]
            let _ = tray.set_icon(icon(now.connected));
        }
        tray.set_menu(Some(Box::new(now.menu())));
        shown = now;
    })
    .detach();
    let desk = desk.clone();
    cx.spawn(async move |cx| {
        while let Ok(id) = clicks.recv().await {
            cx.update(|cx| clicked_on(&id, &desk, cx));
        }
    })
    .detach();
}

fn clicked_on(id: &MenuId, desk: &Entity<Desk>, cx: &mut App) {
    match id.as_ref() {
        "open" => crate::window::open(desk.clone(), cx),
        "quit" => cx.quit(),
        "up" => desk.update(cx, |desk, cx| desk.act(Action::Up, cx)),
        "down" => desk.update(cx, |desk, cx| desk.act(Action::Down, cx)),
        other => {
            if let Some(address) = other.strip_prefix("copy:") {
                cx.write_to_clipboard(ClipboardItem::new_string(address.to_owned()));
            }
        }
    }
}
