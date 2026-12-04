//! 连上节点程序（Core），调它的方法；连不上、调不成时把原因按当前语言说清楚。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::anyhow;
use i3t_local::{CallError, Client, Endpoint, Greeting, OpenError};
use i3t_model::local::{ByeReason, CoreState, ErrorCode, Welcome, parse_timestamp};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::texts::texts;

/// 启动系统服务的命令，写在"服务已停止"的报错里。Windows 上要在以管理员身份运行的终端里执行。
pub const START_SERVICE: &str = if cfg!(windows) { "i3t service start" } else { "sudo i3t service start" };
/// 安装系统服务的命令。
pub const INSTALL_SERVICE: &str = if cfg!(windows) { "i3t service install" } else { "sudo i3t service install" };
/// 看系统服务日志的命令。
pub const SERVICE_LOGS: &str = if cfg!(windows) { "i3t service logs" } else { "sudo i3t service logs" };

/// 系统的服务管理器说 ice3tier 的服务怎么样。连不上系统服务的端点时靠它说清楚是哪一种情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// 没有安装。
    NotInstalled,
    /// 装了，停着。
    Stopped,
    /// 在运行。
    Running,
    /// 问不到：没有服务管理器，或者它说不清。
    Unknown,
}

/// 问哪一个节点程序：状态目录定端点，`i3t --state-dir X status` 问的就是 X 那个。
#[derive(Debug, Clone)]
pub struct Target {
    state_dir: PathBuf,
    endpoint: Endpoint,
    greeting: Greeting,
    probe: fn() -> Service,
    /// 状态目录是没有指定时的默认目录，不是 `--state-dir` 给的。
    default_dir: bool,
}

impl Target {
    /// 状态目录 `state_dir` 里的节点程序。`version` 是这个命令行程序的版本，握手时告诉 Core；`probe` 问服务管理器
    /// 系统服务的情况，只在连不上系统服务的端点时调用。
    #[must_use]
    pub fn new(state_dir: &Path, version: &str, probe: fn() -> Service) -> Self {
        let greeting = Greeting { client: format!("i3t/{version}"), lang: Some(i3t_lang::current().code().to_owned()) };
        Self { state_dir: state_dir.to_path_buf(), endpoint: Endpoint::of(state_dir), greeting, probe, default_dir: false }
    }

    /// 状态目录是没有用 `--state-dir` 指定时的默认目录。系统服务的状态目录不在（没装过，或者 `--purge` 卸载了）时，
    /// 默认目录是当前账户自己的：那里也没有人在听，就照样问服务管理器，说得出"服务没装"。
    #[must_use]
    pub fn by_default(mut self, default_dir: bool) -> Self {
        self.default_dir = default_dir;
        self
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 连上 Core。没有人在听时是 `None`：调用方可以再试老的状态接口，或者用 [`Target::absent`] 报错。
    ///
    /// # Errors
    ///
    /// 有人在听，可是连不上、对面不是 Core、被拒绝或者接口版本不兼容。说明已经按当前语言写好。
    pub async fn connect(&self) -> anyhow::Result<Option<Session>> {
        let t = &texts().core;
        let endpoint = self.endpoint.to_string();
        match Client::open(&self.endpoint, &self.greeting).await {
            Ok(client) => Ok(Some(Session { client })),
            Err(OpenError::NotRunning) => Ok(None),
            Err(OpenError::Unreachable(error) | OpenError::Io(error)) => Err(anyhow!((t.unreachable)(&endpoint, &error.to_string()))),
            Err(OpenError::Impostor(who)) => Err(anyhow!((t.impostor)(&endpoint, &who))),
            Err(OpenError::Timeout) => Err(anyhow!(t.timeout)),
            Err(OpenError::Closed) => Err(anyhow!(t.closed)),
            // Core 的说明已经是这个语言的，里面有下一步怎么做（请管理员授权）。
            Err(OpenError::Refused(refused)) if refused.code == ErrorCode::Unauthorized => Err(anyhow!(refused.message)),
            Err(OpenError::Refused(refused)) => Err(anyhow!((t.refused)(&refused.message))),
            Err(OpenError::CoreOlder(api)) => Err(anyhow!((t.core_older)(api))),
            Err(OpenError::CoreNewer(api)) => Err(anyhow!((t.core_newer)(api))),
        }
    }

    /// 连上 Core；没有人在听时报错，说清楚是哪一种情况。
    ///
    /// # Errors
    ///
    /// 同 [`Target::connect`]，以及没有人在听（[`Target::absent`]）。
    pub async fn open(&self) -> anyhow::Result<Session> {
        self.connect().await?.ok_or_else(|| self.absent())
    }

    /// 端点上没有人在听：服务没装、停着、在运行却没有开出端点，或者根本不是系统服务。
    #[must_use]
    pub fn absent(&self) -> anyhow::Error {
        let t = &texts().core;
        let endpoint = self.endpoint.to_string();
        #[cfg(unix)]
        if i3t_local::unix::too_long(self.endpoint.path()) {
            return anyhow!((t.endpoint_too_long)(&endpoint));
        }
        // 系统服务的端点，或者没有指定状态目录时才去问服务管理器：指定了的状态目录是有人在终端里自己运行的。
        let system = self.endpoint.is_system();
        let service = if system || self.default_dir { (self.probe)() } else { Service::Unknown };
        anyhow!(match service {
            Service::NotInstalled => (t.not_installed)(INSTALL_SERVICE),
            Service::Stopped => (t.service_stopped)(START_SERVICE),
            Service::Running if system => (t.no_endpoint)(&endpoint, SERVICE_LOGS),
            Service::Running | Service::Unknown => (t.not_found)(&endpoint),
        })
    }
}

/// 和 Core 的一条连接。
#[derive(Debug)]
pub struct Session {
    client: Client,
}

impl Session {
    /// 握手时 Core 说的：版本、这条连接的角色、它在哪个阶段。
    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        self.client.welcome()
    }

    /// 调一个方法。
    ///
    /// # Errors
    ///
    /// 调不成，原因已经按当前语言写好（[`explain`]）。
    pub async fn call<T: DeserializeOwned>(&mut self, method: &str, params: impl Serialize, wait: Duration) -> anyhow::Result<T> {
        self.try_call(method, params, wait).await.map_err(explain)
    }

    /// 调一个方法，出的错原样给调用方：它要按错误的种类分开处理时用。
    ///
    /// # Errors
    ///
    /// 见 [`CallError`]。
    pub async fn try_call<T: DeserializeOwned>(&mut self, method: &str, params: impl Serialize, wait: Duration) -> Result<T, CallError> {
        let params = serde_json::to_value(params).map_err(|error| CallError::Io(std::io::Error::other(error)))?;
        self.client.call(method, params, wait).await
    }
}

/// 一次调用为什么没成，按当前语言说。
#[must_use]
pub fn explain(error: CallError) -> anyhow::Error {
    let t = &texts().core;
    match error {
        CallError::Failed(failure) => match (failure.code, &failure.state) {
            // 阶段不对：说节点现在怎么了、下一步做什么，比"用不了这个方法"有用。
            (ErrorCode::WrongState, Some(state)) if !matches!(state, CoreState::Running | CoreState::Unknown) => anyhow!(describe(state)),
            (ErrorCode::Internal | ErrorCode::Unknown, _) => anyhow!((t.failed)(failure.code.spelling(), &failure.message)),
            // 别的都是 Core 按这个语言写好的、给人看的说明。
            _ => anyhow!(failure.message),
        },
        CallError::Bye(ByeReason::Restarting) => anyhow!(t.restarting),
        CallError::Bye(_) => anyhow!(t.stopping),
        CallError::Closed => anyhow!(t.closed),
        CallError::Timeout => anyhow!(t.timeout),
        CallError::Io(error) => anyhow::Error::new(error),
        CallError::Unreadable(error) => anyhow::Error::new(error).context(t.unreadable),
    }
}

/// 节点不在运行时，它现在怎么了、下一步做什么。
#[must_use]
pub fn describe(state: &CoreState) -> String {
    let t = &texts().core;
    match state {
        CoreState::Starting | CoreState::Running => t.starting.to_owned(),
        CoreState::Down => t.down.to_owned(),
        CoreState::Unjoined => texts().ui.not_joined.to_owned(),
        CoreState::Revoked => t.revoked.to_owned(),
        CoreState::Rejected => t.rejected.to_owned(),
        CoreState::Joining => t.joining.to_owned(),
        CoreState::ConfigError { message, path } => (t.config_error)(path, message),
        CoreState::Backoff { message, retry_at } => {
            let left = parse_timestamp(retry_at).and_then(|at| at.duration_since(SystemTime::now()).ok());
            (t.backoff)(message, left.map(|left| left.as_secs().max(1)))
        }
        CoreState::Restarting { .. } => t.restarting.to_owned(),
        CoreState::Stopping => t.stopping.to_owned(),
        CoreState::Unknown => t.unknown_state.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use i3t_model::local::{Failure, timestamp};

    use super::*;

    #[test]
    fn nobody_listening_in_the_default_directory_asks_the_service_manager() {
        fn not_installed() -> Service {
            Service::NotInstalled
        }
        fn running() -> Service {
            Service::Running
        }
        let dir = tempfile::tempdir().unwrap();
        let t = &texts().core;
        let endpoint = Endpoint::of(dir.path()).to_string();
        let chosen = Target::new(dir.path(), "0.0.0", not_installed);
        assert_eq!(chosen.absent().to_string(), (t.not_found)(&endpoint), "--state-dir 给的目录：有人自己运行");
        let default = chosen.by_default(true);
        assert_eq!(default.absent().to_string(), (t.not_installed)(INSTALL_SERVICE), "服务没装、系统的状态目录也不在");
        let default = Target::new(dir.path(), "0.0.0", running).by_default(true);
        assert_eq!(default.absent().to_string(), (t.not_found)(&endpoint), "服务在跑，问的却不是它的端点");
    }

    #[test]
    fn every_state_has_something_to_say_and_a_retry_counts_down() {
        let later = timestamp(SystemTime::now() + Duration::from_secs(30), false);
        let states = [
            CoreState::Starting,
            CoreState::Down,
            CoreState::Unjoined,
            CoreState::Revoked,
            CoreState::Rejected,
            CoreState::Joining,
            CoreState::ConfigError { message: "mtu".into(), path: "/c.toml".into() },
            CoreState::Backoff { message: "port".into(), retry_at: later },
            CoreState::Backoff { message: "port".into(), retry_at: "?".into() },
            CoreState::Restarting { reason: i3t_model::local::RestartReason::Settings },
            CoreState::Stopping,
            CoreState::Unknown,
        ];
        let said: Vec<String> = states.iter().map(describe).collect();
        assert!(said.iter().all(|line| !line.is_empty()));
        assert!(said[6].contains("/c.toml") && said[6].contains("mtu"), "{}", said[6]);
        assert!(said[7].contains("port") && said[7].chars().any(|c| c.is_ascii_digit()), "{}", said[7]);
        assert!(!said[8].chars().any(|c| c.is_ascii_digit()), "读不出时刻就不说几秒：{}", said[8]);
    }

    #[test]
    fn a_wrong_state_is_explained_by_what_the_node_is_doing() {
        let failed =
            |code, state| explain(CallError::Failed(Failure { id: Some(1), code, message: "core says".into(), state })).to_string();
        assert_eq!(failed(ErrorCode::WrongState, Some(CoreState::Unjoined)), texts().ui.not_joined);
        assert_eq!(failed(ErrorCode::WrongState, None), "core says");
        assert_eq!(failed(ErrorCode::BadRequest, None), "core says");
        assert!(failed(ErrorCode::Internal, None).contains("internal"));
        assert_eq!(explain(CallError::Bye(ByeReason::Stopping)).to_string(), texts().core.stopping);
    }

    #[test]
    fn nobody_listening_is_told_apart_by_what_the_service_manager_says() {
        let dir = tempfile::tempdir().unwrap();
        // 不是系统服务的状态目录：不问服务管理器。
        let target = Target::new(dir.path(), "0.0.0", || panic!("不该问服务管理器"));
        let said = target.absent().to_string();
        assert!(said.contains(&target.endpoint().to_string()), "{said}");
        assert!(said.contains("i3t run"), "{said}");
    }

    #[tokio::test]
    async fn an_endpoint_nobody_serves_is_no_session_and_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::new(dir.path(), "0.0.0", || Service::Unknown);
        assert!(target.connect().await.unwrap().is_none());
        assert!(target.open().await.is_err());
    }
}
