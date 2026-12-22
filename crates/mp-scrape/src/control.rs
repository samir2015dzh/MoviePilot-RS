//! 刮削的并发与停机控制：同一目录树的刮削排队执行，停机时中断全部进行中的刮削。
//!
//! 事件入口与手动刮削使用不同的 [`crate::ScrapingChain`] 实例时，要共用同一份 [`ScrapeControl`]。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{Notify, watch};

/// 停机中断时的消息。
pub const STOPPED_MESSAGE: &str = "服务正在停止，刮削已中断";

#[derive(Debug)]
struct Shared {
    stopped: watch::Sender<bool>,
    active: Mutex<Vec<PathBuf>>,
    released: Notify,
}

impl Shared {
    fn active(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 多个刮削链共用的控制状态，克隆后仍是同一份。
#[derive(Debug, Clone)]
pub struct ScrapeControl(Arc<Shared>);

impl Default for ScrapeControl {
    fn default() -> Self {
        Self(Arc::new(Shared {
            stopped: watch::Sender::new(false),
            active: Mutex::new(Vec::new()),
            released: Notify::new(),
        }))
    }
}

/// 占用中的目录树，释放后唤醒等待者。
#[derive(Debug)]
pub(crate) struct TreeGuard {
    shared: Arc<Shared>,
    root: PathBuf,
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        let mut active = self.shared.active();
        if let Some(index) = active.iter().position(|path| *path == self.root) {
            active.swap_remove(index);
        }
        drop(active);
        self.shared.released.notify_waiters();
    }
}

impl ScrapeControl {
    /// 中断进行中的刮削，之后的刮削不再执行。
    pub fn stop(&self) {
        self.0.stopped.send_replace(true);
    }

    /// 是否已停止。
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        *self.0.stopped.borrow()
    }

    /// 执行 `work`，停机时丢弃它并返回 `None`。写文件是先写临时文件再改名，丢弃时不会留下半个文件。
    pub async fn run<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut stopped = self.0.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => None,
            result = work => Some(result),
        }
    }

    /// 占用 `root`（真实路径）下的整棵目录树；与占用中的目录树互相包含时等待。
    pub(crate) async fn lock(&self, root: &Path) -> TreeGuard {
        loop {
            let mut released = std::pin::pin!(self.0.released.notified());
            // 先登记再检查，检查之后的释放才不会漏掉。
            released.as_mut().enable();
            {
                let mut active = self.0.active();
                let overlaps = active
                    .iter()
                    .any(|path| path.starts_with(root) || root.starts_with(path));
                if !overlaps {
                    active.push(root.to_owned());
                    return TreeGuard {
                        shared: Arc::clone(&self.0),
                        root: root.to_owned(),
                    };
                }
            }
            released.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn overlapping_trees_wait_and_others_do_not() {
        let control = ScrapeControl::default();
        let show = control.lock(Path::new("/media/tv/A")).await;
        let _other = control.lock(Path::new("/media/tv/AB")).await;
        for path in ["/media/tv/A", "/media/tv/A/Season 1", "/media/tv"] {
            let waiting =
                tokio::time::timeout(Duration::from_millis(20), control.lock(Path::new(path)));
            assert!(waiting.await.is_err(), "{path} 应等待");
        }
        let queued = tokio::spawn({
            let control = control.clone();
            async move { control.lock(Path::new("/media/tv/A/Season 1")).await }
        });
        tokio::task::yield_now().await;
        drop(show);
        tokio::time::timeout(Duration::from_secs(10), queued)
            .await
            .expect("释放后取得")
            .unwrap();
    }

    #[tokio::test]
    async fn stop_interrupts_running_and_later_work() {
        let control = ScrapeControl::default();
        let running = tokio::spawn({
            let control = control.clone();
            async move { control.run(std::future::pending::<()>()).await }
        });
        tokio::task::yield_now().await;
        assert!(!control.is_stopped());
        control.stop();
        assert_eq!(running.await.unwrap(), None);
        assert_eq!(control.run(async { 1 }).await, None);
    }
}
