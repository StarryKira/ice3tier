//! 桌面程序的文字，两种语言各一份，跟着系统的语言走（[`i3t_lang::current`]）。少写一项编译不过。
//!
//! Core 回的错误说明已经是握手时要的那种语言（[`crate::core`] 告诉它），原样显示，不在这里。

use i3t_lang::Lang;

#[derive(Debug)]
pub struct Texts {
    /// Core 和节点在哪个阶段，一个短语：窗口顶上、菜单栏菜单的第一行。
    pub status: Status,
    pub page: Page,
    pub device: Device,
    pub menu: Menu,
    #[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
    pub tray: Tray,
    pub error: Error,
}

pub fn texts() -> &'static Texts {
    texts_in(i3t_lang::current())
}

pub const fn texts_in(lang: Lang) -> &'static Texts {
    match lang {
        Lang::ZhCn => &ZH,
        Lang::English => &EN,
    }
}

#[derive(Debug)]
pub struct Status {
    pub connecting: &'static str,
    pub not_installed: &'static str,
    pub stopped: &'static str,
    pub unreachable: &'static str,
    pub not_allowed: &'static str,
    pub running: &'static str,
    pub down: &'static str,
    pub unjoined: &'static str,
    pub revoked: &'static str,
    pub rejected: &'static str,
    pub joining: &'static str,
    pub starting: &'static str,
    pub restarting: &'static str,
    pub stopping: &'static str,
    pub config_error: &'static str,
    pub backoff: &'static str,
    pub unknown: &'static str,
}

/// 窗口里节点不在运行时的那一页。
#[derive(Debug)]
pub struct Page {
    pub connecting: &'static str,
    pub install_title: &'static str,
    pub install_body: &'static str,
    pub install: &'static str,
    pub start_title: &'static str,
    pub start_body: &'static str,
    pub start: &'static str,
    pub unreachable_title: &'static str,
    /// 服务在运行，端点却没有人在听。参数是看日志的命令。
    pub no_endpoint: fn(&str) -> String,
    /// 不是系统服务的状态目录（`--state-dir`），那里没有节点在运行。参数是端点。
    pub not_found: fn(&str) -> String,
    pub retry: &'static str,
    pub allow_title: &'static str,
    pub allow_me: &'static str,
    pub join_title: &'static str,
    pub join_body: &'static str,
    pub token: &'static str,
    pub join: &'static str,
    pub revoked_body: &'static str,
    pub rejected_body: &'static str,
    pub config_error_title: &'static str,
    pub config_path: fn(&str) -> String,
    pub reload: &'static str,
    pub backoff_title: &'static str,
    /// 还有几秒再试。
    pub retry_in: fn(u64) -> String,
    pub retry_now: &'static str,
    pub down_body: &'static str,
    pub read_only: &'static str,
}

/// 节点在运行时：本机和网络里的设备。
#[derive(Debug)]
pub struct Device {
    pub this_device: &'static str,
    pub devices: fn(usize) -> String,
    pub no_devices: &'static str,
    pub direct: &'static str,
    pub relay: &'static str,
    pub unreachable: &'static str,
    pub copied: fn(&str) -> String,
}

/// 菜单、按钮和确认框。
#[derive(Debug)]
pub struct Menu {
    pub connect: &'static str,
    pub leave: &'static str,
    pub leave_question: &'static str,
    pub leave_detail: &'static str,
    pub leave_confirm: &'static str,
    pub uninstall: &'static str,
    pub uninstall_question: &'static str,
    pub uninstall_detail: &'static str,
    pub uninstall_confirm: &'static str,
    pub cancel: &'static str,
    /// 提权时系统的对话框上写的为什么（macOS）。
    pub why_install: &'static str,
    pub why_start: &'static str,
    pub why_allow: &'static str,
    pub why_uninstall: &'static str,
    /// 窗口底下的版本：桌面程序的，连上了时还有 Core 的。
    pub version: fn(&str, Option<&str>) -> String,
}

/// 菜单栏菜单里才有的（Linux 上没有菜单栏图标）。
#[derive(Debug)]
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub struct Tray {
    pub disconnect: &'static str,
    /// 本机：名字和地址。
    pub this_device: fn(&str, &str) -> String,
    pub network_devices: &'static str,
    pub open: &'static str,
    pub quit: &'static str,
}

/// 做不成的时候。
#[derive(Debug)]
pub struct Error {
    pub not_connected: &'static str,
    pub closed: &'static str,
    pub timeout: &'static str,
    pub restarting: &'static str,
    pub stopping: &'static str,
    pub unreadable: &'static str,
    pub unreachable: fn(&str, &str) -> String,
    pub impostor: fn(&str, &str) -> String,
    pub core_older: &'static str,
    pub core_newer: &'static str,
    pub refused: fn(&str) -> String,
    pub internal: fn(&str, &str) -> String,
    /// 找不到随附的 `i3t`。
    pub no_seed: fn(&str) -> String,
    /// Windows 上种子旁边没有虚拟网卡的驱动（`wintun.dll`）。
    pub no_driver: fn(&str) -> String,
    /// 提权执行的命令失败了：退出码和它说的。
    pub elevated_failed: fn(Option<i32>, &str) -> String,
    /// Linux 上没有 pkexec：把命令给人去终端执行。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub no_pkexec: fn(&str) -> String,
    pub no_account: fn(&str) -> String,
}

const ZH: Texts = Texts {
    status: Status {
        connecting: "正在连接…",
        not_installed: "服务未安装",
        stopped: "服务已停止",
        unreachable: "连不上服务",
        not_allowed: "没有权限",
        running: "已连接",
        down: "已断开",
        unjoined: "未加入网络",
        revoked: "已被吊销",
        rejected: "网络不认识这个节点",
        joining: "正在加入…",
        starting: "正在启动…",
        restarting: "正在重启…",
        stopping: "正在停止…",
        config_error: "配置有误",
        backoff: "没能启动，稍后重试",
        unknown: "未知状态",
    },
    page: Page {
        connecting: "正在连接 ice3tier 服务…",
        install_title: "安装 ice3tier 服务",
        install_body: "节点作为系统服务在后台运行，开机自动启动。安装要管理员授权一次，之后这个账户不用再提权就能管理它。",
        install: "安装服务",
        start_title: "ice3tier 服务已停止",
        start_body: "启动它要管理员授权。",
        start: "启动服务",
        unreachable_title: "连不上 ice3tier 服务",
        no_endpoint: |logs| format!("服务在运行，可是本机接口没有打开。用管理员终端执行 {logs} 看看原因。"),
        not_found: |endpoint| format!("没有节点在 {endpoint} 上运行。"),
        retry: "重试",
        allow_title: "这个账户还不能使用 ice3tier",
        allow_me: "用管理员权限把我加进来",
        join_title: "加入网络",
        join_body: "粘贴网络管理员在 WebUI 里生成的注册令牌。",
        token: "注册令牌",
        join: "加入",
        revoked_body: "这个节点被网络管理员吊销了。可以用新的令牌重新加入，或者离开网络。",
        rejected_body: "网络不认识这个节点，它可能被管理员删掉了。可以用新的令牌重新加入，或者离开网络。",
        config_error_title: "配置文件有误",
        config_path: |path| format!("配置文件：{path}"),
        reload: "重新读取配置",
        backoff_title: "节点没能启动",
        retry_in: |seconds| format!("{seconds} 秒后自动重试。"),
        retry_now: "立即重试",
        down_body: "节点停下了，网络里的设备连不到这台电脑。",
        read_only: "这个账户只能查看，不能更改。",
    },
    device: Device {
        this_device: "本机",
        devices: |count| format!("设备 · {count}"),
        no_devices: "网络里还没有别的设备。",
        direct: "直连",
        relay: "中继",
        unreachable: "不通",
        copied: |address| format!("已复制 {address}"),
    },
    menu: Menu {
        connect: "连接",
        leave: "离开网络…",
        leave_question: "离开这个网络？",
        leave_detail: "节点会断开，删掉加入网络的记录，密钥留着。重新加入要新的注册令牌。",
        leave_confirm: "离开",
        uninstall: "卸载服务…",
        uninstall_question: "卸载 ice3tier 服务？",
        uninstall_detail: "节点会停下，程序和服务的定义从这台电脑上删掉。身份和设置留在状态目录里，重新安装之后还在。",
        uninstall_confirm: "卸载",
        cancel: "取消",
        why_install: "ice3tier 要安装系统服务。",
        why_start: "ice3tier 要启动系统服务。",
        why_allow: "ice3tier 要允许这个账户使用本机的节点。",
        why_uninstall: "ice3tier 要卸载系统服务。",
        version: |desktop, core| match core {
            Some(core) => format!("桌面程序 {desktop} · 节点 {core}"),
            None => format!("桌面程序 {desktop}"),
        },
    },
    tray: Tray {
        disconnect: "断开",
        this_device: |name, address| format!("本机：{name}（{address}）"),
        network_devices: "网络设备",
        open: "打开 ice3tier…",
        quit: "退出 ice3tier",
    },
    error: Error {
        not_connected: "还没有连上 ice3tier 服务。",
        closed: "和 ice3tier 服务的连接断开了。",
        timeout: "ice3tier 服务没有回答。",
        restarting: "ice3tier 服务正在重启，稍后再试。",
        stopping: "ice3tier 服务正在停止。",
        unreadable: "ice3tier 服务返回的内容读不懂。",
        unreachable: |endpoint, error| format!("连不上本机接口 {endpoint}：{error}"),
        impostor: |endpoint, who| format!("本机接口 {endpoint} 的另一端不是 ice3tier 服务（属于 {who}），没有和它说话。"),
        core_older: "ice3tier 服务比桌面程序旧，重新安装服务就会更新它。",
        core_newer: "ice3tier 服务比桌面程序新，请更新桌面程序。",
        refused: |message| format!("ice3tier 服务拒绝了连接：{message}"),
        internal: |code, message| format!("ice3tier 服务出错（{code}）：{message}"),
        no_seed: |path| format!("找不到随桌面程序附带的 i3t：{path}"),
        no_driver: |path| {
            format!(
                "找不到虚拟网卡的驱动：{path}。没有它，装好的节点建不起虚拟网卡。请把发布包里的 wintun.dll 放到桌面程序和 i3t.exe 旁边，再安装。"
            )
        },
        elevated_failed: |code, said| {
            let code = code.map_or_else(String::new, |code| format!("（退出码 {code}）"));
            if said.is_empty() { format!("没有做成{code}。") } else { format!("没有做成{code}：{said}") }
        },
        no_pkexec: |command| format!("这台电脑上没有 pkexec。请在终端里执行：{command}"),
        no_account: |error| format!("不知道当前是哪个账户：{error}"),
    },
};

const EN: Texts = Texts {
    status: Status {
        connecting: "Connecting…",
        not_installed: "Service not installed",
        stopped: "Service stopped",
        unreachable: "Cannot reach the service",
        not_allowed: "Not allowed",
        running: "Connected",
        down: "Disconnected",
        unjoined: "Not in a network",
        revoked: "Revoked",
        rejected: "Unknown to the network",
        joining: "Joining…",
        starting: "Starting…",
        restarting: "Restarting…",
        stopping: "Stopping…",
        config_error: "Configuration error",
        backoff: "Failed to start, retrying",
        unknown: "Unknown state",
    },
    page: Page {
        connecting: "Connecting to the ice3tier service…",
        install_title: "Install the ice3tier service",
        install_body: "The node runs in the background as a system service and starts with the computer. Installing needs an \
                       administrator once; after that this account can manage it without elevating.",
        install: "Install service",
        start_title: "The ice3tier service is stopped",
        start_body: "Starting it needs an administrator.",
        start: "Start service",
        unreachable_title: "Cannot reach the ice3tier service",
        no_endpoint: |logs| {
            format!("The service is running but its local interface is not open. Run {logs} as an administrator to see why.")
        },
        not_found: |endpoint| format!("No node is running on {endpoint}."),
        retry: "Retry",
        allow_title: "This account cannot use ice3tier yet",
        allow_me: "Add me with administrator rights",
        join_title: "Join a network",
        join_body: "Paste the enrollment token your network admin created in the WebUI.",
        token: "Enrollment token",
        join: "Join",
        revoked_body: "A network admin revoked this node. Join again with a new token, or leave the network.",
        rejected_body: "The network does not know this node; an admin may have deleted it. Join again with a new token, or leave the network.",
        config_error_title: "The configuration file has an error",
        config_path: |path| format!("Configuration file: {path}"),
        reload: "Read configuration again",
        backoff_title: "The node failed to start",
        retry_in: |seconds| format!("Retrying in {seconds} s."),
        retry_now: "Retry now",
        down_body: "The node is stopped; devices in the network cannot reach this computer.",
        read_only: "This account can look but not change anything.",
    },
    device: Device {
        this_device: "This device",
        devices: |count| format!("Devices · {count}"),
        no_devices: "No other devices in the network yet.",
        direct: "Direct",
        relay: "Relayed",
        unreachable: "Unreachable",
        copied: |address| format!("Copied {address}"),
    },
    menu: Menu {
        connect: "Connect",
        leave: "Leave network…",
        leave_question: "Leave this network?",
        leave_detail: "The node disconnects and forgets the network; its key stays. Joining again needs a new enrollment token.",
        leave_confirm: "Leave",
        uninstall: "Uninstall service…",
        uninstall_question: "Uninstall the ice3tier service?",
        uninstall_detail: "The node stops, and its program and service definition are removed from this computer. Its identity and \
                           settings stay in the state directory for a later install.",
        uninstall_confirm: "Uninstall",
        cancel: "Cancel",
        why_install: "ice3tier wants to install its system service.",
        why_start: "ice3tier wants to start its system service.",
        why_allow: "ice3tier wants to let this account use the node on this computer.",
        why_uninstall: "ice3tier wants to uninstall its system service.",
        version: |desktop, core| match core {
            Some(core) => format!("Desktop {desktop} · Node {core}"),
            None => format!("Desktop {desktop}"),
        },
    },
    tray: Tray {
        disconnect: "Disconnect",
        this_device: |name, address| format!("This device: {name} ({address})"),
        network_devices: "Network devices",
        open: "Open ice3tier…",
        quit: "Quit ice3tier",
    },
    error: Error {
        not_connected: "Not connected to the ice3tier service yet.",
        closed: "The connection to the ice3tier service closed.",
        timeout: "The ice3tier service did not answer.",
        restarting: "The ice3tier service is restarting; try again in a moment.",
        stopping: "The ice3tier service is stopping.",
        unreadable: "Could not read the answer of the ice3tier service.",
        unreachable: |endpoint, error| format!("Cannot connect to the local interface {endpoint}: {error}"),
        impostor: |endpoint, who| {
            format!("The other end of {endpoint} is not the ice3tier service (it belongs to {who}); nothing was sent.")
        },
        core_older: "The ice3tier service is older than this app. Installing the service again updates it.",
        core_newer: "The ice3tier service is newer than this app. Please update the app.",
        refused: |message| format!("The ice3tier service refused the connection: {message}"),
        internal: |code, message| format!("The ice3tier service failed ({code}): {message}"),
        no_seed: |path| format!("The i3t program that comes with this app is missing: {path}"),
        no_driver: |path| {
            format!(
                "The virtual network adapter driver is missing: {path}. Without it the node cannot create its virtual adapter. Put wintun.dll from the release package next to this app and i3t.exe, then install again."
            )
        },
        elevated_failed: |code, said| {
            let code = code.map_or_else(String::new, |code| format!(" (exit code {code})"));
            if said.is_empty() { format!("It did not work{code}.") } else { format!("It did not work{code}: {said}") }
        },
        no_pkexec: |command| format!("pkexec is not installed. Run this in a terminal: {command}"),
        no_account: |error| format!("Cannot tell which account this is: {error}"),
    },
};
