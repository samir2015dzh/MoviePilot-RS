//! 跑一遍各个下载器：标签、做种、删种，最后发通知（Python `__run_for_all`）。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mp_config::py_strip;
use mp_download::DOWNLOADER_TASK_LOCKS;
use mp_downloader::DownloaderConf;
use mp_downloader::pyfmt::truthy;
use mp_downloader::qbittorrent::{Qbittorrent, TextOrList};
use mp_message::Message;
use mp_plugin::PluginContext;
use serde_json::Value;
use tracing::{error, info, warn};

use crate::config::{Config, Task};
use crate::removal::{Remover, Trigger};
use crate::tagging::{Neighbour, Tagged, Tagger};
use crate::torrent::{hash_of, is_paused_complete, split_tags, tags_of, text};
use crate::{MANIFEST, Shared};

/// 源文件删除事件常常一来一大批，这段时间内共用一次查询结果。
const CACHE: Duration = Duration::from_secs(10);
/// 连续这么多个任务写入失败就不再处理这个下载器。
const FAILURE_LIMIT: usize = 5;
/// 每处理多少个任务让一让，不占满下载器。
const PAUSE_EVERY: usize = 100;
const PAUSE: Duration = Duration::from_millis(200);

/// 缓存的任务列表，按下载器名称。
pub(crate) type Listings = tokio::sync::Mutex<HashMap<String, (Instant, Vec<Value>)>>;

/// 一次运行要做什么；每一项还受对应下载器的开关限制。
#[derive(Debug, Clone)]
pub(crate) struct Job {
    pub(crate) tagging: bool,
    pub(crate) seeding: bool,
    pub(crate) delete: bool,
    /// 只处理这个任务。
    pub(crate) only: Option<String>,
    pub(crate) trigger: Trigger,
}

/// 一个下载器的执行结果。
#[derive(Debug, Default)]
struct Outcome {
    name: String,
    failed: bool,
    total: usize,
    seeding: usize,
    tagging: usize,
    delete: usize,
    halted: Option<(String, bool)>,
}

struct Runner<'a> {
    ctx: &'a PluginContext,
    shared: &'a Shared,
    config: &'a Config,
    job: &'a Job,
}

/// 依次处理全部下载器。调用方已持有 [`Shared::running`]。
pub(crate) async fn run(ctx: &PluginContext, shared: &Shared, config: &Config, job: &Job) {
    let runner = Runner {
        ctx,
        shared,
        config,
        job,
    };
    let mut outcomes = Vec::new();
    for conf in shared.downloaders.configs() {
        if ctx.is_stopping() {
            warn!("插件正在停止，任务终止");
            return;
        }
        outcomes.extend(runner.downloader(&conf).await);
    }
    if ctx.is_stopping() {
        return;
    }
    for outcome in &outcomes {
        if let Some((message, true)) = &outcome.halted {
            let text = format!("下载器[{}] 自动删种已停下：{message}", outcome.name);
            ctx.alert(MANIFEST.name, &text);
        }
    }
    let text = message(&outcomes);
    if config.notify && !text.is_empty() {
        let message = Message {
            mtype: Some("插件".to_owned()),
            title: Some(format!("{}任务执行结果", MANIFEST.name)),
            text: Some(text),
            ..Message::default()
        };
        ctx.notify(message).await;
    }
}

/// 通知正文；没有做任何事的下载器不写。
fn message(outcomes: &[Outcome]) -> String {
    let mut text = String::new();
    for outcome in outcomes {
        let halted = outcome.halted.as_ref().filter(|(_, first)| *first);
        let idle = outcome.seeding + outcome.tagging + outcome.delete == 0 && halted.is_none();
        if idle && !outcome.failed {
            continue;
        }
        let _ = writeln!(text, "【任务：{}】", outcome.name);
        if outcome.failed {
            text += "执行失败\n";
        } else {
            let _ = writeln!(text, "总种数：{}", outcome.total);
            for (label, count) in [
                ("做种数", outcome.seeding),
                ("打标数", outcome.tagging),
                ("删种数", outcome.delete),
            ] {
                if count > 0 {
                    let _ = writeln!(text, "{label}：{count}");
                }
            }
        }
        if let Some((why, _)) = halted {
            let _ = writeln!(text, "自动删种已停下：{why}");
        }
        text += "\n————————————\n";
    }
    text
}

impl Runner<'_> {
    async fn downloader(&self, conf: &DownloaderConf) -> Option<Outcome> {
        let name = conf.name.as_deref().filter(|name| !name.is_empty())?;
        let task = self.config.task(name);
        let job = self.job;
        let todo = Task {
            enabled: conf.is_enabled() && task.enabled,
            tagging: task.tagging && job.tagging,
            seeding: task.seeding && job.seeding,
            delete: task.delete && job.delete,
        };
        let round = matches!(job.trigger, Trigger::Round) && job.only.is_none();
        // 分身的开关与标签设置可能不同，各记各的。
        let watched = format!("{}/{name}", self.ctx.id());
        let forget = || {
            if round {
                self.shared.sightings.forget(&watched);
            }
        };
        if !(todo.enabled && todo.delete) {
            forget();
        }
        if !todo.active() {
            return None;
        }
        let Some(client) = self
            .shared
            .downloaders
            .instance(name)
            .filter(|client| client.api().is_some())
        else {
            warn!("下载器[{name}] - 没有连接，跳过");
            forget();
            return None;
        };
        let mut outcome = Outcome {
            name: name.to_owned(),
            ..Outcome::default()
        };
        info!("下载器[{name}] - 任务执行开始...");
        let Some(mut torrents) = self.torrents(name, &client).await else {
            warn!("下载器[{name}] - 获取种子失败，任务终止");
            forget();
            return Some(outcome);
        };
        if torrents.is_empty() {
            warn!("下载器[{name}] - 没有种子，任务终止");
            forget();
            return Some(outcome);
        }
        outcome.total = torrents.len();
        if let Some(only) = &job.only {
            torrents
                .retain(|item| hash_of(item).is_some_and(|hash| hash.eq_ignore_ascii_case(only)));
            if torrents.is_empty() {
                warn!("下载器[{name}] - 没有目标种子，任务终止");
                return Some(outcome);
            }
        }
        info!(
            "下载器[{name}] - 子任务执行状态: 自动标签={}, 自动做种={}, 自动删种={}",
            todo.tagging, todo.seeding, todo.delete
        );
        if todo.tagging {
            outcome.failed = !self
                .tag(name, &client, &mut torrents, &mut outcome.tagging)
                .await;
        }
        if todo.seeding && !outcome.failed && !self.ctx.is_stopping() {
            outcome.failed = !self
                .seed(name, &client, &torrents, &mut outcome.seeding)
                .await;
        }
        if outcome.failed {
            error!("下载器[{name}] - 任务执行失败");
            forget();
            return Some(outcome);
        }
        if todo.delete && !self.ctx.is_stopping() {
            let remover = Remover {
                config: self.config,
                conf,
                downloader: name,
                watched: &watched,
                client: &client,
                trigger: &job.trigger,
            };
            self.remove(&remover, &torrents, &mut outcome).await;
        }
        info!("下载器[{name}] - 任务执行结束");
        Some(outcome)
    }

    async fn remove(&self, remover: &Remover<'_>, torrents: &[Value], outcome: &mut Outcome) {
        let now = self.shared.clock.now();
        let stopping = || self.ctx.is_stopping();
        let done = remover
            .run(torrents, &self.shared.sightings, now, stopping)
            .await;
        outcome.delete = done.hashes.len();
        outcome.halted = done.halted;
        let gone = |item: &Value| hash_of(item).is_some_and(|hash| done.hashes.contains(&hash));
        if let Some((_, list)) = self
            .shared
            .listings
            .lock()
            .await
            .get_mut(remover.downloader)
        {
            list.retain(|item| !gone(item));
        }
    }

    /// 全部任务；查询失败时为 `None`。
    async fn torrents(&self, name: &str, client: &Arc<Qbittorrent>) -> Option<Vec<Value>> {
        let cached = matches!(self.job.trigger, Trigger::SourceFile { .. });
        let mut listings = self.shared.listings.lock().await;
        listings.retain(|_, (at, _)| at.elapsed() < CACHE);
        if cached && let Some((_, list)) = listings.get(name) {
            return Some(list.clone());
        }
        let (torrents, failed) = client.get_torrents(None, None, None).await;
        if failed {
            return None;
        }
        if cached {
            listings.insert(name.to_owned(), (Instant::now(), torrents.clone()));
        }
        Some(torrents)
    }

    /// 同一个下载器上“下载任务分类与标签”（工单 #99）的站点标签前缀，没有启用时为 `None`。
    async fn neighbour(&self, name: &str) -> Option<Neighbour> {
        let config = match self.ctx.config_of("DownloadSiteTag").await {
            Ok(config) => config,
            Err(cause) => {
                warn!("读取“下载任务分类与标签”的配置失败：{cause}");
                return None;
            }
        };
        let on = |key: &str| config.get(key).is_some_and(truthy);
        let chosen = config.get("downloaders").and_then(Value::as_array);
        let chosen = chosen.is_some_and(|names| names.iter().any(|item| item == name));
        if !(on("enabled") && on("enabled_tag") && chosen) {
            return None;
        }
        let prefix = config.get("site_prefix").and_then(Value::as_str);
        let prefix = prefix.unwrap_or_default().to_owned();
        if self.config.tag_prefix.is_empty() && !py_strip(&prefix).is_empty() {
            info!(
                "“下载任务分类与标签”也在给下载器[{name}]打站点标签，本插件没有设置前缀，不添加站点名称标签"
            );
        }
        Some(Neighbour { prefix })
    }

    /// 逐个打标签；连续失败太多时返回 `false`。
    async fn tag(
        &self,
        name: &str,
        client: &Qbittorrent,
        torrents: &mut [Value],
        count: &mut usize,
    ) -> bool {
        let tagger = Tagger {
            config: self.config,
            sites: &*self.shared.sites,
            system: &split_tags(&(self.shared.system_tags)()),
            neighbour: self.neighbour(name).await,
        };
        let mut failures = 0;
        for (index, torrent) in torrents.iter_mut().enumerate() {
            if self.ctx.is_stopping() {
                break;
            }
            if index > 0 && index.is_multiple_of(PAUSE_EVERY) {
                tokio::time::sleep(PAUSE).await;
            }
            match tagger.tag_one(client, name, torrent).await {
                Tagged::Unchanged => failures = 0,
                Tagged::Changed => {
                    failures = 0;
                    *count += 1;
                }
                Tagged::Failed => failures += 1,
            }
            if failures >= FAILURE_LIMIT {
                return false;
            }
        }
        true
    }

    /// 恢复已完成而且停着的任务；连续失败太多时返回 `false`。
    async fn seed(
        &self,
        name: &str,
        client: &Qbittorrent,
        torrents: &[Value],
        count: &mut usize,
    ) -> bool {
        let mut failures = 0;
        for torrent in torrents {
            if self.ctx.is_stopping() {
                break;
            }
            let Some(hash) = hash_of(torrent) else {
                continue;
            };
            if self.config.excludes(&tags_of(torrent))
                || !is_paused_complete(&text(torrent, "state"))
            {
                continue;
            }
            let ids = TextOrList::Text(hash.clone());
            if DOWNLOADER_TASK_LOCKS
                .hold([&hash], client.start_torrents(&ids))
                .await
            {
                (failures, *count) = (0, *count + 1);
                info!(
                    "下载器[{name}] - 自动做种：{}（{hash}）",
                    text(torrent, "name")
                );
                continue;
            }
            failures += 1;
            if failures >= FAILURE_LIMIT {
                return false;
            }
        }
        true
    }
}
