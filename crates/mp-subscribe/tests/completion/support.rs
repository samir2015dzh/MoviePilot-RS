//! 完成判定测试的公共部分：下载链替身、上下文与缺集的互转，以及由替身组合出的订阅链。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mp_classify::model::{Category, Policy};
use mp_download::batch::{BatchOutcome, NoExists, NotExistMediaInfo};
use mp_download::pending::{ConfirmedPendingDownload, PendingReconciliationResult};
use mp_download::records::pending::build_pending_target_key;
use mp_download::submission::DownloadContext;
use mp_download::submission::context::{TorrentInfo, record_media};
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_meta::{MediaType, ParseOptions, parse_metainfo};
use mp_recognize::MediaInfo;
use mp_subscribe::chain::{
    DownloadBatch, NoCompletion, SubscribeChain, SubscribeSettings, SubscriptionDownloads,
};
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::missing::NO_SEASON;
use mp_subscribe::{SubscribeError, SubscribeResult, SubscriptionService};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::chain_support::{Fakes, Port, comparable, media_info};
use crate::scenario::FixedClock;

/// 契约里的一部作品。
pub const SHOW: &str = "themoviedb:100";

pub fn contract() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/subscribe_completion/completion.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn integers(value: &Value) -> Option<Vec<i64>> {
    let items = value.as_array()?;
    Some(items.iter().map(|item| item.as_i64().unwrap()).collect())
}

/// 按场景脚本应答的下载链；与导出脚本的 `FakeDownloadChain` 相同。
pub struct Downloads {
    fakes: Arc<Fakes>,
    media: Value,
    batch: AtomicUsize,
}

impl Downloads {
    pub fn new(fakes: &Arc<Fakes>, contract: &Value) -> Arc<Self> {
        Arc::new(Self {
            fakes: Arc::clone(fakes),
            media: contract["media"].clone(),
            batch: AtomicUsize::new(0),
        })
    }

    /// 重新从场景的第一条批量下载脚本开始。
    pub fn begin(&self) {
        self.batch.store(0, Ordering::SeqCst);
    }

    /// 已用的批量下载脚本数。
    pub fn used(&self) -> usize {
        self.batch.load(Ordering::SeqCst)
    }

    /// 契约或场景里的媒体。
    pub fn media(&self, key: &str) -> MediaInfo {
        let overridden = self.fakes.field("media");
        let spec = overridden.get(key).unwrap_or(&self.media[key]);
        media_info(Some(spec)).unwrap().unwrap()
    }

    pub fn context(&self, spec: &Value) -> DownloadContext {
        let title = spec["title"].as_str().unwrap();
        let mut meta = parse_metainfo(title, None, None, &ParseOptions::default());
        if let Some(kind) = spec["kind"].as_str() {
            meta.media_type = MediaType::from_zh(kind).unwrap();
        }
        let torrent = json!({"title": title, "pri_order": spec["pri"]});
        DownloadContext {
            meta: Some(meta),
            media: spec["media"].as_str().map(|key| self.media(key)),
            torrent: Some(TorrentInfo::from_dict(torrent.as_object().unwrap())),
            selected_episodes: integers(&spec["selected"]),
            confirmed_full_coverage: spec["full"] == true,
            ..DownloadContext::default()
        }
    }

    fn pending(&self, spec: &Value) -> DownloadPendingSnapshot {
        let text = |name: &str| spec[name].as_str().map(str::to_owned);
        let target = build_pending_target_key(Some(&record_media(&self.media(SHOW))));
        DownloadPendingSnapshot {
            pending_key: text("pending_key").unwrap_or_default(),
            target_key: text("target_key").unwrap_or(target),
            submitted_at: text("submitted_at").unwrap_or_default(),
            expires_at: text("expires_at").unwrap_or_default(),
            media_type: text("media_type"),
            title: None,
            year: None,
            media_source: None,
            media_id: None,
            season: spec["season"].as_i64(),
            episodes: integers(&spec["episodes"]),
            downloader: None,
            hashes: Vec::new(),
            torrent_name: text("torrent_name"),
            source: None,
            subscription_id: spec["subscription_id"].as_i64(),
            payload: spec["payload"].as_object().cloned(),
            last_checked_at: None,
        }
    }

    /// 场景里下载器已确认的任务。
    pub fn confirmed(&self) -> Vec<ConfirmedPendingDownload> {
        let specs = self.fakes.field("confirmed");
        let specs = specs.as_array().into_iter().flatten();
        specs
            .map(|spec| ConfirmedPendingDownload {
                record: self.pending(&spec["record"]),
                context: match &spec["context"] {
                    Value::Null => DownloadContext::default(),
                    context => self.context(context),
                },
                downloader: spec["downloader"].as_str().map(str::to_owned),
                download_hash: spec["download_hash"].as_str().unwrap().to_owned(),
            })
            .collect()
    }
}

/// 种子标题。
pub fn title(context: &DownloadContext) -> Value {
    let torrent = context.torrent.as_ref().unwrap();
    torrent.get("title").unwrap().clone()
}

/// 缺集的可比较形式。
pub fn scope_view(no_exists: &NoExists) -> Value {
    let seasons = no_exists.iter().map(|(key, seasons)| {
        let items: Vec<Value> = seasons
            .iter()
            .map(|(season, info)| {
                let mut episodes = info.episodes.clone();
                episodes.sort_unstable();
                json!([
                    (*season != NO_SEASON).then_some(season),
                    {
                        "episodes": episodes,
                        "require_complete_coverage": info.require_complete_coverage,
                        "season": info.season,
                        "start_episode": info.start_episode,
                        "total_episode": info.total_episode,
                    }
                ])
            })
            .collect();
        json!([key, items])
    });
    seasons.collect()
}

/// [`scope_view`] 的逆转换；`null` 为没有给出。
pub fn scope(view: &Value) -> Option<NoExists> {
    let parse = |entry: &Value| {
        let seasons = entry[1].as_array().unwrap().iter();
        let seasons = seasons.map(|item| {
            let info = &item[1];
            let missing = NotExistMediaInfo {
                season: info["season"].as_i64(),
                episodes: integers(&info["episodes"]).unwrap(),
                total_episode: info["total_episode"].as_i64(),
                start_episode: info["start_episode"].as_i64(),
                require_complete_coverage: info["require_complete_coverage"] == true,
            };
            (item[0].as_i64().unwrap_or(NO_SEASON), missing)
        });
        (entry[0].as_str().unwrap().to_owned(), seasons.collect())
    };
    Some(view.as_array()?.iter().map(parse).collect())
}

impl SubscriptionDownloads for Downloads {
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: Option<&'a [String]>,
        subscription_id: Option<i64>,
    ) -> BoxFuture<'a, SubscribeResult<PendingReconciliationResult>> {
        self.fakes
            .record(json!(["pending_reconcile", target_keys, subscription_id]));
        let mut confirmed = self.confirmed();
        if subscription_id.is_some() {
            confirmed.retain(|item| item.record.subscription_id == subscription_id);
        }
        Box::pin(async move {
            Ok(PendingReconciliationResult {
                confirmed,
                ..PendingReconciliationResult::default()
            })
        })
    }

    fn list_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Vec<DownloadPendingSnapshot>> {
        self.fakes.record(json!(["pending_list", target_keys]));
        let listed = self.fakes.field("listed");
        let listed = listed.as_array().into_iter().flatten();
        let listed: Vec<_> = listed.map(|spec| self.pending(spec)).collect();
        Box::pin(async move { listed })
    }

    fn clear_pending<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, ()> {
        self.fakes.record(json!(["pending_clear", media.title()]));
        Box::pin(async {})
    }

    fn batch_download<'a>(
        &'a self,
        batch: DownloadBatch<'a>,
    ) -> BoxFuture<'a, SubscribeResult<BatchOutcome>> {
        let mut contexts = batch.contexts;
        let listed = contexts
            .iter()
            .map(|context| json!([title(context), context.allowed_episodes]));
        let options = batch.options;
        self.fakes.record(json!([
            "batch",
            listed.collect::<Vec<_>>(),
            scope_view(&batch.no_exists),
            [
                &options.username,
                &options.save_path,
                &options.downloader,
                &options.source,
                &options.custom_words
            ],
            batch.allowed_episodes,
        ]));
        let index = self.batch.fetch_add(1, Ordering::SeqCst);
        let script = self.fakes.field("batches")[index].clone();
        Box::pin(async move {
            if script["error"] == true {
                return Err(SubscribeError::Download("下载结算失败".into()));
            }
            let full: BTreeSet<i64> = integers(&script["full"]).into_iter().flatten().collect();
            let mut downloaded = Vec::new();
            for index in integers(&script["take"]).expect("场景缺少批量下载脚本") {
                let taken = &mut contexts[usize::try_from(index).unwrap()];
                if let Some(selected) = integers(&script["selected"][index.to_string()]) {
                    taken.selected_episodes = Some(selected);
                }
                taken.confirmed_full_coverage = full.contains(&index);
                batch.governance.prepare_submission(taken);
                self.fakes.record(json!([
                    "submission",
                    title(taken),
                    taken.subscription_download
                ]));
                downloaded.push(taken.clone());
            }
            Ok(BatchOutcome {
                downloaded,
                no_exists: scope(&script["lefts"]).or(Some(batch.no_exists)),
                contexts,
            })
        })
    }
}

pub fn policy(raw: &Value) -> Policy {
    let mut policy = mp_classify::vocabulary::default_policy();
    policy.revision = raw["revision"].as_i64().unwrap();
    let categories = raw["categories"].as_array().unwrap().iter();
    policy.categories = categories
        .map(|c| serde_json::from_value::<Category>(c.clone()).unwrap())
        .collect();
    policy
}

/// 接入全部替身的订阅链。
pub fn chain(
    pool: &PgPool,
    fakes: &Arc<Fakes>,
    downloads: &Arc<Downloads>,
    contract: &Value,
) -> SubscribeChain {
    let policy = policy(&contract["policy"]);
    let page = |page: &str| {
        let domain = contract["app_domain"].as_str().unwrap();
        Some(format!("http://{domain}/#/subscribe/{page}?tab=mysub"))
    };
    let port = Arc::new(Port(Arc::clone(fakes)));
    SubscribeChain {
        service: SubscriptionService::new(
            pool.clone(),
            Arc::new(FixedClock),
            fakes.publisher(),
            Arc::new(move || Some(policy.clone())),
        ),
        media: port.clone(),
        projector: port.clone(),
        settings: SubscribeSettings {
            tmdb_recognize_source: true,
            movie_url: page("movie"),
            tv_url: page("tv"),
        },
        bus: Some(fakes.bus()),
        messenger: port.clone(),
        new_search: port.clone(),
        completion: Arc::new(NoCompletion),
        existence: Some(port),
        downloads: Some(downloads.clone()),
    }
}

/// 期望值换算：把完成事件、Outbox 与历史里的订阅快照换成进度写入后的当前行（见 `main.rs` 的模块说明）。
pub fn with_current_rows(scenario: &Value) -> (Vec<Value>, Value) {
    let mut steps = scenario["steps"].as_array().unwrap().clone();
    let mut want = scenario["tables"].clone();
    let mut histories = 0;
    for step in &mut steps {
        let mut rows: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
        for call in step["calls"].as_array_mut().unwrap() {
            if call[0] != "event" && call[0] != "completion_check" {
                continue;
            }
            // 发布失败的场景没有事件记录，但也没有进度写入
            if call[0] == "completion_check" {
                continue;
            }
            let mut payload: Value = serde_json::from_str(call[2].as_str().unwrap()).unwrap();
            let id = payload["subscribe_id"].as_i64().unwrap();
            if call[1] == "subscribe.modified" {
                rows.insert(id, payload["subscribe_info"].as_object().unwrap().clone());
                continue;
            }
            histories += 1;
            let Some(row) = rows.remove(&id) else {
                continue;
            };
            let info = payload["subscribe_info"].as_object_mut().unwrap();
            let mut changed = Map::new();
            for (name, value) in info.iter_mut() {
                let fresh = row
                    .get(name)
                    .filter(|_| !name.starts_with("media_category"));
                if let Some(fresh) = fresh.filter(|fresh| *fresh != value) {
                    assert!(
                        ["lack_episode", "current_priority"].contains(&name.as_str()),
                        "完成事件多出不同的字段 {name}"
                    );
                    *value = fresh.clone();
                    changed.insert(name.clone(), fresh.clone());
                }
            }
            let idempotency = payload["idempotency_key"].as_str().unwrap().to_owned();
            call[2] = json!(payload.to_string());
            patch_row(
                &mut want["outboxmessage"],
                "event_key",
                &idempotency,
                |name, cell| {
                    if name == "payload" {
                        let mut stored: Value =
                            serde_json::from_str(cell.as_str().unwrap()).unwrap();
                        let info = stored["subscribe_info"].as_object_mut().unwrap();
                        info.extend(changed.clone());
                        *cell = json!(python_text(&stored));
                    }
                },
            );
            patch_row(
                &mut want["subscribehistory"],
                "id",
                &histories.to_string(),
                |name, cell| {
                    if let Some(value) = changed.get(name) {
                        *cell = json!(value.to_string());
                    }
                },
            );
        }
    }
    (steps, want)
}

/// JSON 列的存储写法（Python `json.dumps` 默认格式）。
fn python_text(value: &Value) -> String {
    mp_core::pyjson::dumps(value, &mp_core::pyjson::DumpOptions::default())
}

fn patch_row(table: &mut Value, key: &str, id: &str, mut patch: impl FnMut(&str, &mut Value)) {
    let columns = table["columns"].as_array().unwrap().clone();
    let position = columns.iter().position(|c| c == key).unwrap();
    let rows = table["rows"].as_array_mut().unwrap();
    let row = rows.iter_mut().find(|row| row[position] == id).unwrap();
    for (name, cell) in columns.iter().zip(row.as_array_mut().unwrap()) {
        patch(name.as_str().unwrap(), cell);
    }
}

/// 事件与通知的载荷保留键顺序，其余参数的键顺序没有意义。
pub fn ordered(calls: &Value) -> Vec<String> {
    let mut calls = calls.clone();
    for call in calls.as_array_mut().unwrap() {
        call.sort_all_objects();
    }
    comparable(&calls)
}
