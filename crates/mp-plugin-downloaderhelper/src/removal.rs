//! 自动删种。删除条件与修正见 crate 说明；这里是唯一会删任务的地方（[`Remover::remove`]）。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use jiff::{SignedDuration, Timestamp};
use mp_download::DOWNLOADER_TASK_LOCKS;
use mp_downloader::pyfmt::as_number;
use mp_downloader::qbittorrent::{Qbittorrent, TextOrList};
use mp_downloader::{DownloaderConf, normalize_return_path};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::Config;
use crate::disk::{Presence, absent, presence, usable};
use crate::torrent::{hash_of, is_complete, tags_of, text};

/// 丢失文件的任务。
const MISSING: &str = "missingFiles";
/// 第一次看到丢失文件之后，至少过这么久再看到一次才删。
pub const MISSING_WAIT: SignedDuration = SignedDuration::from_mins(10);
/// 事件发生前这么久之内才添加的任务，也当作事件之后重新添加的：下载器与本机的时钟可能差几秒。
const ADDED_MARGIN: SignedDuration = SignedDuration::from_mins(1);

/// 一个下载器同时有多少个任务丢失文件就停下：任务数的一成，至少 3 个，至多 10 个。
#[must_use]
pub fn missing_limit(total: usize) -> usize {
    (total / 10).clamp(3, 10)
}

/// 由什么触发。
#[derive(Debug, Clone)]
pub(crate) enum Trigger {
    /// 定时服务或“立即运行一次”：处理丢失文件的任务。
    Round,
    /// 源文件删除事件。
    SourceFile { src: String, at: Timestamp },
    /// 下载任务删除事件：删除前的任务快照，路径已换成本机的。
    TaskDeleted { tasks: Vec<Value>, at: Timestamp },
}

/// 判断结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Judgement {
    /// 与这个任务无关，或者还不到删的时候。
    Keep,
    /// 看起来相关但不能确认，留着并记日志。
    Unsure(&'static str),
    Delete {
        reason: &'static str,
        files: bool,
    },
}

/// 第一次看到丢失文件的时刻与任务的添加时间，按下载器与哈希存放。
#[derive(Debug, Default)]
pub(crate) struct Sightings(Mutex<Seen>);

#[derive(Debug, Default)]
struct Seen {
    first: HashMap<String, HashMap<String, (Timestamp, i64)>>,
    /// 因为数量过多停下、已经通知过的下载器。
    halted: HashSet<String>,
}

/// 一轮检查的结论。
#[derive(Debug, PartialEq, Eq)]
enum Watch {
    /// 可以进一步确认的任务哈希。
    Ready(Vec<String>),
    /// 太多，停下；`first` 表示刚刚停下。
    Halted { first: bool },
}

fn added_on(torrent: &Value) -> Option<i64> {
    let at = torrent.get("added_on").and_then(Value::as_i64);
    at.filter(|at| *at > 0)
}

impl Sightings {
    fn with<T>(&self, work: impl FnOnce(&mut Seen) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// 忘掉一个下载器的记录：查询失败、没有任务或关掉了自动删种，之后从头再看。
    pub(crate) fn forget(&self, downloader: &str) {
        self.with(|seen| seen.first.remove(downloader));
    }

    fn watch(&self, downloader: &str, torrents: &[Value], now: Timestamp) -> Watch {
        let missing: Vec<(String, i64)> = torrents
            .iter()
            .filter(|torrent| text(torrent, "state") == MISSING)
            .map(|torrent| {
                let hash = hash_of(torrent).unwrap_or_default();
                (hash, added_on(torrent).unwrap_or_default())
            })
            .collect();
        let count = missing.len();
        let all = torrents.len() > 1 && count == torrents.len();
        self.with(|seen| {
            if count > missing_limit(torrents.len()) || all {
                seen.first.remove(downloader);
                let first = seen.halted.insert(downloader.to_owned());
                return Watch::Halted { first };
            }
            seen.halted.remove(downloader);
            let before = seen.first.remove(downloader).unwrap_or_default();
            let mut ready = Vec::new();
            let mut after = HashMap::new();
            for (hash, added) in missing {
                if hash.is_empty() || added == 0 {
                    continue;
                }
                let since = before
                    .get(&hash)
                    .filter(|(since, known)| *known == added && *since <= now)
                    .map_or(now, |(since, _)| *since);
                if now.duration_since(since) >= MISSING_WAIT {
                    ready.push(hash.clone());
                }
                after.insert(hash, (since, added));
            }
            seen.first.insert(downloader.to_owned(), after);
            Watch::Ready(ready)
        })
    }
}

/// 一次删种的结果。
#[derive(Debug, Default)]
pub(crate) struct Removed {
    /// 已删除的任务哈希。
    pub(crate) hashes: Vec<String>,
    /// 因为丢失文件的任务太多而停下的说明；`true` 表示刚刚停下，需要提醒。
    pub(crate) halted: Option<(String, bool)>,
}

/// 处理一个下载器。
pub(crate) struct Remover<'a> {
    pub(crate) config: &'a Config,
    pub(crate) conf: &'a DownloaderConf,
    pub(crate) downloader: &'a str,
    /// 在 [`Sightings`] 里的名字。
    pub(crate) watched: &'a str,
    pub(crate) client: &'a Qbittorrent,
    pub(crate) trigger: &'a Trigger,
}

/// 名称是不是源文件路径里的某一级。
fn named_in(name: &str, src: &Path) -> bool {
    src.components()
        .any(|part| matches!(part, Component::Normal(part) if part == name))
}

impl Remover<'_> {
    /// 逐个判断并删除；`stopping` 为真时在任务之间停下。
    pub(crate) async fn run(
        &self,
        torrents: &[Value],
        sightings: &Sightings,
        now: Timestamp,
        stopping: impl Fn() -> bool,
    ) -> Removed {
        let mut removed = Removed::default();
        let mut ready = None;
        if matches!(self.trigger, Trigger::Round) {
            match sightings.watch(self.watched, torrents, now) {
                Watch::Ready(hashes) => ready = Some(hashes),
                Watch::Halted { first } => {
                    let missing = torrents
                        .iter()
                        .filter(|item| text(item, "state") == MISSING);
                    let message = format!(
                        "共 {} 个任务，{} 个丢失文件，可能是数据盘没有挂载，这一次一个都不删，请检查后手动处理",
                        torrents.len(),
                        missing.count()
                    );
                    warn!("下载器[{}] - 自动删种已停下：{message}", self.downloader);
                    removed.halted = Some((message, first));
                    return removed;
                }
            }
        }
        for torrent in torrents {
            if stopping() {
                return removed;
            }
            let Some(hash) = hash_of(torrent) else {
                continue;
            };
            if ready.as_ref().is_some_and(|ready| !ready.contains(&hash)) {
                continue;
            }
            match self.judge(torrent).await {
                Judgement::Keep => {}
                Judgement::Unsure(why) => self.kept(torrent, &hash, why),
                Judgement::Delete { .. } => {
                    if self.remove(torrent, &hash).await {
                        removed.hashes.push(hash);
                    }
                }
            }
        }
        removed
    }

    fn kept(&self, torrent: &Value, hash: &str, why: &str) {
        info!(
            "下载器[{}] - 不删除任务 {}（{hash}）：{why}",
            self.downloader,
            text(torrent, "name")
        );
    }

    /// 任务的保存目录与内容路径，换成本机路径。
    fn paths(&self, torrent: &Value) -> Option<(PathBuf, PathBuf)> {
        let local = |key: &str| {
            let path = text(torrent, key);
            let path = Some(path).filter(|path| !path.is_empty())?;
            usable(&normalize_return_path(&path, Some(self.conf)))
        };
        Some((local("save_path")?, local("content_path")?))
    }

    async fn judge(&self, torrent: &Value) -> Judgement {
        if self.config.excludes(&tags_of(torrent)) {
            return Judgement::Keep;
        }
        let state = text(torrent, "state");
        let missing = state == MISSING;
        match self.trigger {
            Trigger::Round if missing => {}
            Trigger::Round => return Judgement::Keep,
            // 下载中、校验中、移动中和出错的任务都不因为事件删除。
            _ if !missing && (!is_complete(&state) || state == "checkingUP") => {
                return Judgement::Keep;
            }
            _ => {}
        }
        let name = text(torrent, "name");
        let related = match self.trigger {
            Trigger::Round => true,
            _ if name.is_empty() => false,
            Trigger::SourceFile { src, .. } => usable(src).is_some_and(|src| named_in(&name, &src)),
            Trigger::TaskDeleted { tasks, .. } => {
                tasks.iter().any(|task| same_task(task, torrent, &name))
            }
        };
        if !related {
            return Judgement::Keep;
        }
        let Some((save, content)) = self.paths(torrent) else {
            return Judgement::Unsure("保存路径或内容路径不全，或者不是本机路径");
        };
        if let Some(why) = self.outdated(torrent, &name, &content).await {
            return Judgement::Unsure(why);
        }
        let found = presence(save, content).await;
        match (found, self.trigger) {
            (Presence::Unsure(why), _) => Judgement::Unsure(why),
            (Presence::Gone { .. }, Trigger::Round) => Judgement::Delete {
                reason: "丢失文件",
                files: false,
            },
            (Presence::Remains, Trigger::Round) => {
                Judgement::Unsure("本机还能看到它的文件，可能是下载器那边没有挂载")
            }
            (Presence::Gone { leftovers }, trigger) => Judgement::Delete {
                reason: if matches!(trigger, Trigger::SourceFile { .. }) {
                    "源文件删除事件"
                } else {
                    "下载任务删除事件"
                },
                files: leftovers && !missing,
            },
            (Presence::Remains, Trigger::SourceFile { .. }) if self.config.early => {
                Judgement::Delete {
                    reason: "源文件删除事件[提前删种]",
                    files: false,
                }
            }
            (Presence::Remains, _) => Judgement::Keep,
        }
    }

    /// 事件说的是不是这个任务的同一份数据、同一次添加；不是或分不清时给出原因。
    async fn outdated(&self, torrent: &Value, name: &str, content: &Path) -> Option<&'static str> {
        let (same, at) = match self.trigger {
            Trigger::Round => return None,
            Trigger::SourceFile { src, at } => {
                (usable(src).is_some_and(|src| src.starts_with(content)), at)
            }
            Trigger::TaskDeleted { tasks, at } => {
                let same = tasks.iter().any(|task| {
                    same_task(task, torrent, name) && task_path(task).as_deref() == Some(content)
                });
                (same, at)
            }
        };
        if !same {
            return Some("名称相同，但数据路径与事件里的不是同一处");
        }
        let Some(added) = added_on(torrent) else {
            return Some("没有添加时间，分不清是不是事件之后重新添加的");
        };
        if added > at.as_second() - ADDED_MARGIN.as_secs() {
            return Some("是在事件前后才添加的");
        }
        if let Trigger::SourceFile { src, .. } = self.trigger
            && !absent(usable(src)?).await
        {
            return Some("事件里的源文件现在还在");
        }
        None
    }

    /// 重新查询一次任务，条件仍然满足才删除；整个过程持有主程序的任务锁。返回是否删除。
    async fn remove(&self, listed: &Value, hash: &str) -> bool {
        let work = async {
            let ids = TextOrList::Text(hash.to_owned());
            let (found, failed) = self.client.get_torrents(Some(&ids), None, None).await;
            if failed {
                self.kept(listed, hash, "删除前重新查询失败");
                return false;
            }
            let Some(current) = found
                .iter()
                .find(|item| hash_of(item).as_deref() == Some(hash))
            else {
                self.kept(listed, hash, "任务已经不在下载器里");
                return false;
            };
            if added_on(current) != added_on(listed) {
                self.kept(current, hash, "任务已经重新添加过");
                return false;
            }
            let (reason, files) = match self.judge(current).await {
                Judgement::Delete { reason, files } => (reason, files),
                Judgement::Unsure(why) => {
                    self.kept(current, hash, why);
                    return false;
                }
                Judgement::Keep => {
                    self.kept(current, hash, "删除前重新查询，已经不满足删除条件");
                    return false;
                }
            };
            let done = self.client.delete_torrents(Some(files), &ids).await;
            let name = text(current, "name");
            let data = if files {
                "连同残留数据"
            } else {
                "不删除数据"
            };
            if done {
                info!(
                    "下载器[{}] - 自动删种：{name}（{hash}），原因：{reason}，{data}",
                    self.downloader
                );
            } else {
                warn!(
                    "下载器[{}] - 自动删种失败：{name}（{hash}），原因：{reason}，{data}",
                    self.downloader
                );
            }
            done
        };
        DOWNLOADER_TASK_LOCKS.hold([hash], work).await
    }
}

/// 名称与总大小都相同（Python `__check_torrent_match_torrent_info`）。
fn same_task(task: &Value, torrent: &Value, name: &str) -> bool {
    let size = |value: Option<&Value>| value.and_then(as_number).filter(|size| *size > 0.0);
    let sizes = size(task.get("size")).zip(size(torrent.get("total_size")));
    !name.is_empty()
        && text(task, "title") == name
        && sizes.is_some_and(|(left, right)| (left - right).abs() < 0.5)
}

/// 任务快照里的数据路径；没有时为 `None`，任务就不删。
fn task_path(task: &Value) -> Option<PathBuf> {
    ["content_path", "path"]
        .iter()
        .map(|key| text(task, key))
        .find(|path| !path.is_empty())
        .and_then(|path| usable(&path))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tasks(missing: usize, total: usize, added: i64) -> Vec<Value> {
        (0..total)
            .map(|index| {
                let state = if index < missing {
                    MISSING
                } else {
                    "stalledUP"
                };
                json!({"hash": format!("{index:040x}"), "state": state, "added_on": added})
            })
            .collect()
    }

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + minutes * 60).expect("时刻")
    }

    fn ready(watch: &Watch) -> usize {
        match watch {
            Watch::Ready(hashes) => hashes.len(),
            Watch::Halted { .. } => panic!("停下了"),
        }
    }

    #[test]
    fn the_limit_follows_the_number_of_tasks() {
        for (total, limit) in [(0, 3), (30, 3), (49, 4), (100, 10), (5000, 10)] {
            assert_eq!(missing_limit(total), limit, "{total}");
        }
    }

    /// 要连续两轮、相隔够久；中间恢复过、重新添加过或查询失败过都重新算。
    #[test]
    fn a_task_must_stay_missing() {
        let seen = Sightings::default();
        let list = tasks(1, 5, 7);
        assert_eq!(ready(&seen.watch("qb", &list, at(0))), 0);
        assert_eq!(ready(&seen.watch("qb", &list, at(9))), 0);
        assert_eq!(ready(&seen.watch("别的", &list, at(10))), 0);
        assert_eq!(ready(&seen.watch("qb", &list, at(10))), 1);
        assert_eq!(ready(&seen.watch("qb", &tasks(0, 5, 7), at(11))), 0);
        assert_eq!(ready(&seen.watch("qb", &list, at(12))), 0);
        assert_eq!(ready(&seen.watch("qb", &tasks(1, 5, 8), at(30))), 0);
        assert_eq!(ready(&seen.watch("qb", &tasks(1, 5, 8), at(40))), 1);
        seen.forget("qb");
        assert_eq!(ready(&seen.watch("qb", &tasks(1, 5, 8), at(50))), 0);
        // 时钟往回拨时重新算。
        assert_eq!(ready(&seen.watch("qb", &tasks(1, 5, 8), at(20))), 0);
        assert_eq!(ready(&seen.watch("qb", &tasks(1, 5, 8), at(29))), 0);
        // 没有添加时间的任务分不清，不处理。
        assert_eq!(ready(&seen.watch("空", &tasks(1, 5, 0), at(0))), 0);
        assert_eq!(ready(&seen.watch("空", &tasks(1, 5, 0), at(60))), 0);
    }

    /// 超过上限，或者全部任务都丢失，就一个都不删；恢复以后从头再看。
    #[test]
    fn too_many_missing_tasks_stop_everything() {
        let seen = Sightings::default();
        assert_eq!(ready(&seen.watch("qb", &tasks(3, 5, 7), at(0))), 0);
        let halted = |first| Watch::Halted { first };
        assert_eq!(seen.watch("qb", &tasks(4, 5, 7), at(20)), halted(true));
        assert_eq!(seen.watch("qb", &tasks(4, 5, 7), at(40)), halted(false));
        assert_eq!(ready(&seen.watch("qb", &tasks(3, 5, 7), at(60))), 0);
        assert_eq!(ready(&seen.watch("qb", &tasks(3, 5, 7), at(80))), 3);
        assert_eq!(seen.watch("qb", &tasks(2, 2, 7), at(90)), halted(true));
        // 只有一个任务时不算“全部”。
        assert_eq!(ready(&seen.watch("一", &tasks(1, 1, 7), at(0))), 0);
        assert_eq!(ready(&seen.watch("一", &tasks(1, 1, 7), at(10))), 1);
    }

    #[test]
    fn names_are_compared_literally() {
        let src = Path::new("/d/[组] 名*/S01/1.mkv");
        assert!(named_in("[组] 名*", src) && named_in("1.mkv", src) && named_in("S01", src));
        for name in ["*", "[组]*", "名", "S0?", "", "/", "S01/1.mkv"] {
            assert!(!named_in(name, src), "{name}");
        }
    }

    #[test]
    fn tasks_match_by_name_and_size() {
        let torrent = json!({"total_size": 100});
        let task = |title: &str, size: Value| json!({"title": title, "size": size});
        assert!(same_task(&task("a", json!(100.0)), &torrent, "a"));
        assert!(!same_task(&task("a", json!(101.0)), &torrent, "a"));
        assert!(!same_task(&task("b", json!(100.0)), &torrent, "a"));
        assert!(!same_task(&task("", json!(100.0)), &torrent, ""));
        let empty = json!({"total_size": 0});
        assert!(!same_task(&task("a", json!(0.0)), &empty, "a"));
        assert!(!same_task(&task("a", Value::Null), &json!({}), "a"));
    }
}
