//! 停止信号：停机时让在途的备份子进程与清理批次尽快结束。

use std::sync::Arc;

use tokio::sync::watch;

/// 只能从「运行」变为「停止」的信号，可克隆共享。
#[derive(Debug, Clone)]
pub struct StopSignal(Arc<watch::Sender<bool>>);

impl Default for StopSignal {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }
}

impl StopSignal {
    /// 发出停止信号。
    pub fn stop(&self) {
        self.0.send_replace(true);
    }

    /// 是否已停止。
    #[must_use]
    pub fn stopped(&self) -> bool {
        *self.0.borrow()
    }

    /// 等到停止为止。
    pub async fn wait(&self) {
        // 发送端由自己持有，等待期间不会关闭。
        let _ = self.0.subscribe().wait_for(|stopped| *stopped).await;
    }
}
