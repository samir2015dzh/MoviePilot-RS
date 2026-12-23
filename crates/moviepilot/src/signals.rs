//! 停止信号（工单 #108）：SIGTERM（`docker stop`、systemd）与 SIGINT（终端 Ctrl+C）走同一套停机流程，退出码都是 0。
//!
//! 启动一开始就登记，之后收到的信号都不会直接杀掉进程：
//!
//! - 正在连接或准备数据库时收到：立即放弃启动并退出，未提交的事务由数据库回滚；
//! - 其余启动步骤中收到：先记下，服务就绪后立即开始停机；
//! - 停机过程中再次收到：只记一条日志，不缩短等待，也不强制退出。等不及时由外层发 SIGKILL（`docker kill`），没做完的
//!   任务留在数据库里，下次启动接着做。

use std::io;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::info;

/// 已登记的停止信号。
pub(crate) struct StopSignals {
    terminate: Signal,
    interrupt: Signal,
}

impl StopSignals {
    /// 登记两个信号；要在异步运行时里调用。
    pub(crate) fn install() -> io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    /// 等到下一个停止信号，返回它的名称；登记之后、调用之前收到的也算。
    pub(crate) async fn received(&mut self) -> &'static str {
        // 运行时停止之前这两个流不会结束；真结束了就当作不再有信号，不能误当成停止请求。
        tokio::select! {
            Some(()) = self.terminate.recv() => "SIGTERM",
            Some(()) = self.interrupt.recv() => "SIGINT",
            else => std::future::pending().await,
        }
    }

    /// 停机已经开始：之后的信号只记日志。
    pub(crate) fn report_repeats(mut self) {
        tokio::spawn(async move {
            loop {
                let name = self.received().await;
                info!("停机正在进行，忽略再次收到的 {name}");
            }
        });
    }
}
