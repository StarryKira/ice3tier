//! Core 的日志给订阅了 `log` 的客户端看（桌面程序的日志页）。
//!
//! 一个 `tracing` 的层（[`LogHub::layer`]）把每条日志写成 [`LogLine`]，留在最近的 [`LOG_BACKLOG_MAX`] 条里，再广播给
//! 正在订阅的连接。客户端读得慢时广播的那一圈会被新的盖掉，丢了几条写在它收到的下一条里（[`LogLine::dropped`]）。
//!
//! 这一层挂在日志级别的过滤后面：Core 自己没有记下来的级别（比如配置是 `info` 时的 `debug`），订阅的人也要不到。
//! 没有人订阅时，比 `info` 更细的日志不留：它们多，留着只是白白格式化。

use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use i3t_model::local::{LOG_BACKLOG_MAX, LogLine, timestamp};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// 广播的那一圈留多少条。读得慢的连接落后超过它就丢。
const LIVE_CAPACITY: usize = 1024;

/// 日志的集散处。进程里一个。
#[derive(Debug)]
pub struct LogHub {
    recent: Mutex<VecDeque<Arc<LogLine>>>,
    live: broadcast::Sender<Arc<LogLine>>,
}

impl LogHub {
    #[must_use]
    pub fn new() -> Arc<Self> {
        let (live, _) = broadcast::channel(LIVE_CAPACITY);
        Arc::new(Self { recent: Mutex::new(VecDeque::with_capacity(LOG_BACKLOG_MAX)), live })
    }

    /// 把日志送到这里的层，加进这个进程的 `tracing` 订阅者里。
    #[must_use]
    pub fn layer<S: Subscriber>(self: &Arc<Self>) -> impl Layer<S> + use<S> {
        Tap(Arc::clone(self))
    }

    /// 订阅：最近的记录里最后 `backlog` 条，和之后的每一条。两者不重不漏。
    pub(crate) fn subscribe(&self, backlog: usize) -> (Vec<Arc<LogLine>>, broadcast::Receiver<Arc<LogLine>>) {
        // 和 `publish` 用同一把锁：一条日志要么已经在最近的记录里，要么之后从广播里来。
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let live = self.live.subscribe();
        let skip = recent.len().saturating_sub(backlog);
        (recent.iter().skip(skip).cloned().collect(), live)
    }

    fn publish(&self, line: LogLine) {
        let line = Arc::new(line);
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        if recent.len() == LOG_BACKLOG_MAX {
            recent.pop_front();
        }
        recent.push_back(Arc::clone(&line));
        // 没有人订阅时发不出去，不算错。
        let _ = self.live.send(line);
    }
}

/// 级别写成小写的名字。
fn spelling(level: Level) -> &'static str {
    match level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// 级别有多细：`error` 是 1，`trace` 是 5。不认识的名字没有。
pub(crate) fn rank(level: &str) -> Option<u8> {
    ["error", "warn", "info", "debug", "trace"].iter().position(|&name| name == level).and_then(|at| u8::try_from(at + 1).ok())
}

struct Tap(Arc<LogHub>);

impl<S: Subscriber> Layer<S> for Tap {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() > Level::INFO && self.0.live.receiver_count() == 0 {
            return;
        }
        let mut text = Text::default();
        event.record(&mut text);
        self.0.publish(LogLine {
            at: timestamp(SystemTime::now(), true),
            level: spelling(*meta.level()).to_owned(),
            target: meta.target().to_owned(),
            message: text.finish(),
            dropped: 0,
        });
    }
}

/// 一条日志的文字：说明，后面跟着各个字段（`名字=值`），和标准错误上看到的一样。
#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl Text {
    fn finish(mut self) -> String {
        if self.message.is_empty() {
            return self.fields.trim_start().to_owned();
        }
        self.message.push_str(&self.fields);
        self.message
    }
}

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // 往 String 里写不会失败。
        let _ =
            if field.name() == "message" { write!(self.message, "{value:?}") } else { write!(self.fields, " {}={value:?}", field.name()) };
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn lines_are_kept_for_latecomers_and_sent_to_subscribers_without_gaps_or_repeats() {
        let hub = LogHub::new();
        // 同一个测试程序里并行跑着不装订阅者的测试：多登记一个静默订阅者，避免 tracing-core 走单订阅者快路径把调用点缓存成没人要。
        let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let subscriber = tracing_subscriber::registry().with(hub.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(peer = "nas", count = 2, "连上了");
            tracing::debug!("没有人订阅时，细的不留");
            let (backlog, mut live) = hub.subscribe(10);
            assert_eq!(backlog.len(), 1);
            let first = &backlog[0];
            assert_eq!((first.level.as_str(), first.message.as_str()), ("info", "连上了 peer=\"nas\" count=2"));
            assert!(first.target.contains("log"), "{}", first.target);
            assert!(i3t_model::local::parse_timestamp(&first.at).is_some(), "{}", first.at);

            tracing::debug!("有人订阅了");
            tracing::warn!(error = %"端口被占", "起不来");
            assert_eq!(live.try_recv().unwrap().message, "有人订阅了");
            let warned = live.try_recv().unwrap();
            assert_eq!((warned.level.as_str(), warned.message.as_str()), ("warn", "起不来 error=端口被占"));
            assert!(live.try_recv().is_err());

            let (backlog, _) = hub.subscribe(2);
            assert_eq!(backlog.iter().map(|line| line.level.as_str()).collect::<Vec<_>>(), ["debug", "warn"], "只要最后两条");
            assert!(hub.subscribe(0).0.is_empty());
        });
    }

    #[test]
    fn only_the_latest_lines_are_kept() {
        let hub = LogHub::new();
        for index in 0..LOG_BACKLOG_MAX + 5 {
            hub.publish(LogLine { message: index.to_string(), ..LogLine::default() });
        }
        let (backlog, _) = hub.subscribe(usize::MAX);
        assert_eq!(backlog.len(), LOG_BACKLOG_MAX);
        assert_eq!(backlog[0].message, "5");
    }

    #[test]
    fn levels_are_ranked_from_error_to_trace() {
        assert_eq!((rank("error"), rank("info"), rank("trace")), (Some(1), Some(3), Some(5)));
        assert_eq!(rank("loud"), None);
        assert_eq!(rank(spelling(Level::DEBUG)), Some(4));
    }
}
