//! 内建重启（工单 #92）：以约定的退出码退出，由外层的进程管理器重新拉起。
//!
//! Python 在容器里用 `supervisorctl` 重启前后端，在 CLI 部署时启动脱离的辅助进程再给自己发 SIGTERM。这里两种情况都走
//! 同一条停机流程：结束在途请求、停止后台任务、关闭连接池，然后以 [`RESTART_EXIT_CODE`] 退出。不启动辅助进程，不向
//! 任何进程发信号，也不调用外部命令。
//!
//! 进程自己无法得知退出后会不会被拉起，所以只在下面两种情况下受理，否则接口返回不支持：
//!
//! - 设置了环境变量 [`MANAGED_VARIABLE`]，由部署者保证容器或服务会自动重启；
//! - 由 supervisord 启动（它给子进程设置 `SUPERVISOR_ENABLED` 与 `SUPERVISOR_PROCESS_NAME`），要求该程序的
//!   `autorestart` 为 `true` 或 `unexpected`。
//!
//! 退出码不为零，因此 Docker 的 `on-failure`、`always`、`unless-stopped` 与 systemd 的 `Restart=on-failure` 都适用；
//! 重启策略为 `no` 时不应设置 [`MANAGED_VARIABLE`]。

use std::future::Future;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use mp_api::operations::RestartControl;
use tokio::sync::watch;

/// 请求重启时的退出码（`EX_TEMPFAIL`），便于与启动失败的 1 区分。
pub(crate) const RESTART_EXIT_CODE: u8 = 75;
/// 声明本进程退出后会被重新拉起的环境变量。
const MANAGED_VARIABLE: &str = "MOVIEPILOT_RESTART_MANAGED";
/// 停机时等待在途请求的上限（Python uvicorn `timeout_graceful_shutdown=60`）；不再读取响应的客户端不能拖住停机。
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_mins(1);

/// 服务结束的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// 正常停止
    Stopped,
    /// 请求了重启
    Restart,
}

impl Exit {
    /// 进程退出码。
    pub(crate) fn code(self) -> ExitCode {
        match self {
            Self::Stopped => ExitCode::SUCCESS,
            Self::Restart => ExitCode::from(RESTART_EXIT_CODE),
        }
    }
}

/// 正式服务的重启控制：只登记请求，由主流程停机退出。
pub(crate) struct ManagedRestart {
    managed: bool,
    requested: watch::Sender<bool>,
}

impl ManagedRestart {
    /// 按环境变量判断是否受管。
    pub(crate) fn new(variable: impl Fn(&str) -> Option<String>) -> Self {
        let value = |name: &str| variable(name).map(|text| text.trim().to_lowercase());
        let declared =
            value(MANAGED_VARIABLE).is_some_and(|text| matches!(text.as_str(), "1" | "true"));
        let supervised = value("SUPERVISOR_ENABLED").as_deref() == Some("1")
            && value("SUPERVISOR_PROCESS_NAME").is_some_and(|name| !name.is_empty());
        Self {
            managed: declared || supervised,
            requested: watch::Sender::new(false),
        }
    }

    /// 等到有人请求重启。
    pub(crate) async fn requested(&self) {
        let mut requested = self.requested.subscribe();
        let _ = requested.wait_for(|requested| *requested).await;
    }

    /// 服务结束的原因。
    pub(crate) fn exit(&self) -> Exit {
        if *self.requested.borrow() {
            Exit::Restart
        } else {
            Exit::Stopped
        }
    }
}

impl RestartControl for ManagedRestart {
    fn can_restart(&self) -> bool {
        self.managed
    }

    fn restart(&self) -> (bool, String) {
        if !self.managed {
            return (false, "当前运行环境不支持重启操作！".to_owned());
        }
        if !self.requested.send_replace(true) {
            tracing::info!("收到重启请求，开始停机");
        }
        (true, String::new())
    }
}

/// 运行服务；`draining` 变为真之后最多再等 `limit`，到时放弃还没结束的连接。
pub(crate) async fn serve(
    server: impl Future<Output = io::Result<()>>,
    draining: Arc<watch::Sender<bool>>,
    limit: Duration,
) -> io::Result<()> {
    let expired = async {
        let mut draining = draining.subscribe();
        let _ = draining.wait_for(|draining| *draining).await;
        tokio::time::sleep(limit).await;
    };
    tokio::select! {
        result = server => result,
        () = expired => {
            tracing::warn!("在途请求未在 {limit:?} 内结束，不再等待");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(variables: &[(&str, &str)]) -> ManagedRestart {
        ManagedRestart::new(|name| {
            let found = variables.iter().find(|(known, _)| *known == name)?;
            Some(found.1.to_owned())
        })
    }

    #[test]
    fn only_managed_processes_can_restart() {
        for variables in [
            &[][..],
            &[(MANAGED_VARIABLE, "")],
            &[(MANAGED_VARIABLE, "0")],
            &[(MANAGED_VARIABLE, "no")],
            &[("SUPERVISOR_ENABLED", "1")],
            &[("SUPERVISOR_PROCESS_NAME", "moviepilot-backend")],
        ] {
            let control = control(variables);
            assert!(!control.can_restart(), "{variables:?}");
            assert!(!control.restart().0);
            assert_eq!(control.exit(), Exit::Stopped);
        }
        for variables in [
            &[(MANAGED_VARIABLE, " True ")][..],
            &[(MANAGED_VARIABLE, "1")],
            &[
                ("SUPERVISOR_ENABLED", "1"),
                ("SUPERVISOR_PROCESS_NAME", "moviepilot-backend"),
            ],
        ] {
            assert!(control(variables).can_restart(), "{variables:?}");
        }
    }

    /// 重启只是唤醒主流程并改变退出码；重复请求没有额外作用。
    #[tokio::test(start_paused = true)]
    async fn restart_wakes_the_main_flow_once() {
        let control = control(&[(MANAGED_VARIABLE, "1")]);
        let wait = Duration::from_hours(1);
        assert!(
            tokio::time::timeout(wait, control.requested())
                .await
                .is_err()
        );
        assert_eq!(control.restart(), (true, String::new()));
        assert_eq!(control.restart(), (true, String::new()));
        tokio::time::timeout(wait, control.requested())
            .await
            .unwrap();
        assert_eq!(control.exit(), Exit::Restart);
        assert_ne!(RESTART_EXIT_CODE, 0);
    }

    /// 停不下来的连接只能拖延到上限；没有开始停机时不受限制。
    #[tokio::test(start_paused = true)]
    async fn draining_is_bounded() {
        let limit = Duration::from_mins(1);
        let draining = Arc::new(watch::Sender::new(false));
        let started = tokio::time::Instant::now();
        let stuck = serve(std::future::pending(), Arc::clone(&draining), limit);
        let begin = async {
            tokio::time::sleep(Duration::from_hours(1)).await;
            draining.send_replace(true);
        };
        let (result, ()) = tokio::join!(stuck, begin);
        result.unwrap();
        assert_eq!(started.elapsed(), Duration::from_hours(1) + limit);

        let failed = async { Err(io::Error::other("坏")) };
        assert!(serve(failed, draining, limit).await.is_err());
    }
}
