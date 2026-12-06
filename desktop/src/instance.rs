//! Windows 上只开一个桌面程序。关掉窗口之后程序还在通知区域里，用户再从开始菜单、快捷方式打开它时，系统会再起一个
//! 进程：多出第二个图标、第二条问 Core 的连接。macOS 上不会，LaunchServices 把"再打开"交给已经在运行的那个
//! （`main.rs` 里的 `on_reopen`）；Linux 上关掉窗口程序就退出了。
//!
//! 先起来的那个建一个有名字的事件，等它；后起来的发现事件已经在了，就触发它，叫先起来的那个打开窗口，自己退出。

use std::ffi::OsStr;

use i3t_local::Endpoint;
use i3t_local::windows::wide;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

/// 事件的名字。`Local\` 下的名字只在这个登录会话里，别的账户碰不到。名字里带着端点：`--state-dir` 问别的节点的
/// （开发时用）是另一个，可以同时开着。
pub fn name(endpoint: &Endpoint) -> String {
    // `Local\` 之后不能再有反斜杠，命名管道的端点里有。
    format!(r"Local\com.github.fuqiuluo.ice3tier.desktop {}", endpoint.to_string().replace('\\', "/"))
}

/// 这是第一个：返回"又被打开了"的通知。已经有一个在运行：叫醒它，返回 `None`，调用的人该退出了。
/// 建不了事件时也当作第一个：宁可多开一个，也不能打不开。
pub fn claim(name: &str) -> Option<smol::channel::Receiver<()>> {
    let (woken, wakes) = smol::channel::unbounded();
    let Ok(name) = wide(OsStr::new(name)) else { return Some(wakes) };
    // SAFETY: 不给安全描述符（用默认的）；自动复位，开始时没有信号；名字以 0 结尾，在调用期间有效。
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if event.is_null() {
        return Some(wakes);
    }
    // SAFETY: 紧跟在成功的 CreateEventW 之后读这个线程的错误码：它说名字是不是已经有了。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: 参数都是整数和刚打开的句柄；叫醒之后关掉句柄，不再用它。
        unsafe {
            // 前台的权限在刚被用户打开的这个进程手里：让先起来的那个能把窗口放到最前面。
            AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(event);
            CloseHandle(event);
        }
        return None;
    }
    let event = Event(event);
    let waiting = std::thread::Builder::new().name("i3t-reopen".into()).spawn(move || {
        // 整个拿进来：只拿 `event.0` 的话，闭包里是一个不能跨线程的裸指针。
        let event = event;
        // SAFETY: 句柄一直开着（程序退出时由系统关掉），这个线程只等它。
        while unsafe { WaitForSingleObject(event.0, INFINITE) } == WAIT_OBJECT_0 {
            if woken.send_blocking(()).is_err() {
                break;
            }
        }
    });
    if let Err(error) = waiting {
        eprintln!("等不了再次打开：{error}");
    }
    Some(wakes)
}

/// 事件的句柄，交给等它的线程。
struct Event(HANDLE);

// SAFETY: 内核对象的句柄在哪个线程上用都一样。
unsafe impl Send for Event {}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_second_start_wakes_the_first_and_steps_aside() {
        let name = format!(r"Local\i3t-desktop-test {}", std::process::id());
        let wakes = claim(&name).expect("第一个");
        assert!(claim(&name).is_none(), "第二个让开");
        let woken = smol::block_on(smol::future::or(async { wakes.recv().await.ok() }, async {
            smol::Timer::after(Duration::from_secs(10)).await;
            None
        }));
        assert_eq!(woken, Some(()), "第一个被叫醒了");
        assert!(claim(&format!("{name} other")).is_some(), "问别的节点的不受影响");
    }

    #[test]
    fn the_name_is_one_kernel_object_name() {
        let name = name(&Endpoint::of(std::path::Path::new(r"C:\ProgramData\ice3tier")));
        let (namespace, rest) = name.split_once('\\').expect("有命名空间");
        assert_eq!(namespace, "Local");
        assert!(!rest.contains('\\'), "{name}");
    }
}
