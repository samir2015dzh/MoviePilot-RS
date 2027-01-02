//! 订阅链契约对拍的边界替身（`mp-subscribe` 与 `mp-api` 的测试共用）：与 `scripts/export_subscribe_create_contract.py`
//! 相同，识别、转换与媒体库按场景的表返回，每次越过边界按次序记入 `calls`。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once, PoisonError};

use mp_download::existence::{ExistenceSource, ExistingMedia, ItemQuery, MediaServerQueryError};
use mp_download::submission::DownloadMessenger;
use mp_download::submission::message::NotificationMessage;
use mp_meta::{MediaType, MetaInfo, ParseOptions};
use mp_recognize::MediaInfo;
use mp_runtime::event::{ChainEventType, EventBus, EventHandler};
use mp_subscribe::chain::{
    MediaRequest, NewSubscriptionSearch, SubscriptionCompletion, SubscriptionMedia,
};
use mp_subscribe::error::SubscribeResult;
use mp_subscribe::lookup::{BoxFuture, IdentityProjector, ProjectedIdentity};
use mp_subscribe::metadata::CheckHost;
use mp_subscribe::service::PublishEvent;
use mp_subscribe::{SubscribeError, SubscriptionIdentity, SubscriptionSnapshot};
use serde_json::{Map, Value, json};

/// 契约的公共表、当前场景与调用记录。
pub struct Fakes {
    contract: Value,
    scenario: Mutex<Value>,
    calls: Mutex<Vec<Value>>,
    options: Arc<ParseOptions>,
}

fn meta_view(meta: &MetaInfo) -> Value {
    json!([
        meta.name(),
        meta.year,
        meta.media_type.as_str(),
        meta.begin_season
    ])
}

/// 场景表里的媒体；`error` 表示识别出错。
pub fn media_info(spec: Option<&Value>) -> Result<Option<MediaInfo>, String> {
    match spec {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(fields)) => Ok(Some(MediaInfo::from_dict(fields).unwrap())),
        Some(_) => Err("识别失败".into()),
    }
}

/// 装一个不输出的进程级日志层。`tracing` 按首次遇到日志点的线程缓存是否启用：同一程序里并行的用例没有日志层时，会把
/// 日志点永久关掉，捕获日志的用例就收不到了。
fn keep_log_callsites_enabled() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // 用例自己装了进程级日志层时沿用那一个
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    });
}

impl Fakes {
    pub fn new(contract: &Value) -> Arc<Self> {
        keep_log_callsites_enabled();
        Arc::new(Self {
            contract: contract.clone(),
            scenario: Mutex::new(Value::Null),
            calls: Mutex::default(),
            options: Arc::default(),
        })
    }

    pub fn begin(&self, scenario: &Value) {
        *self.scenario.lock().unwrap() = scenario.clone();
        self.take();
    }

    /// 取走已记录的调用。
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    pub fn record(&self, call: Value) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(call);
    }

    /// 当前场景的一项设置。
    pub fn field(&self, name: &str) -> Value {
        self.scenario.lock().unwrap()[name].clone()
    }

    /// 先查场景覆盖，再查公共表。
    fn entry(&self, table: &str, key: &str) -> Option<Value> {
        let overridden = self.field(table);
        let shared = &self.contract[table];
        overridden.get(key).or_else(|| shared.get(key)).cloned()
    }

    fn lookup(&self, key: &str, group: Option<&str>) -> Result<Option<MediaInfo>, String> {
        let grouped = format!("{key}@{}", group.unwrap_or("None"));
        let found = self.entry("media", &grouped);
        media_info(found.or_else(|| self.entry("media", key)).as_ref())
    }

    /// 记录广播事件的发布端口；场景可要求失败。
    pub fn publisher(self: &Arc<Self>) -> PublishEvent {
        let fakes = Arc::clone(self);
        Arc::new(move |kind, payload| {
            if fakes.field("publish") == "fail" {
                return Err("事件总线故障".into());
            }
            let text = Value::Object(payload.clone()).to_string();
            fakes.record(json!(["event", kind.value(), text]));
            Ok(())
        })
    }

    /// 登记总集数推算与完成检查处理器的事件总线。
    pub fn bus(self: &Arc<Self>) -> EventBus {
        let bus = EventBus::new();
        let fakes = Arc::clone(self);
        let handler = EventHandler::blocking("test.episodes", move |event| {
            let data = &mut event.event_data;
            fakes.record(json!([
                "episodes_refresh",
                data["media_source"],
                data["media_id"],
                data["season"],
                data["current_total_episode"],
                data["subscribe_id"],
                data["scene"],
                data["updated"],
                data["total_episode"],
                data["source"],
                data["reason"],
                data["mediainfo"]["title"],
            ]));
            let change = fakes.field("override");
            for (name, value) in change.as_object().into_iter().flatten() {
                data[name] = value.clone();
            }
            Ok(())
        });
        bus.add_listener(ChainEventType::SubscribeEpisodesRefresh, handler, None);
        let fakes = Arc::clone(self);
        let handler = EventHandler::blocking("test.completion", move |event| {
            let data = &mut event.event_data;
            fakes.record(json!([
                "completion_check",
                data["subscribe"],
                data["mediainfo"]["title"],
                data["meta"]["title"],
            ]));
            for (name, value) in fakes.field("veto").as_object().into_iter().flatten() {
                data[name] = value.clone();
            }
            Ok(())
        });
        bus.add_listener(ChainEventType::SubscribeCompletionCheck, handler, None);
        bus.start();
        bus
    }
}

/// [`Fakes`] 的各端口实现。
#[derive(Clone)]
pub struct Port(pub Arc<Fakes>);

impl SubscriptionMedia for Port {
    fn parse_options(&self) -> Arc<ParseOptions> {
        Arc::clone(&self.0.options)
    }

    fn recognize<'a>(
        &'a self,
        meta: Option<&'a mut MetaInfo>,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0.record(json!([
            "recognize",
            meta.map_or(Value::Null, |meta| meta_view(meta)),
            request.mtype.map(MediaType::as_str),
            request.media_source,
            request.media_id,
            request.episode_group,
            false,
        ]));
        let key = format!(
            "{}:{}",
            request.media_source.unwrap_or("None"),
            request.media_id.unwrap_or("None")
        );
        let found = self.0.lookup(&key, request.episode_group);
        Box::pin(async move { found })
    }

    fn recognize_by_meta<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        media_source: Option<&'a str>,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MediaInfo>, String>> {
        self.0.record(json!([
            "recognize_by_meta",
            meta_view(meta),
            media_source,
            episode_group,
            false
        ]));
        if self.0.field("offline") == true {
            mp_media::outage::note();
        }
        let key = self.0.contract["by_title"][meta.name()].clone();
        let found = self
            .0
            .lookup(key.as_str().unwrap_or("none:0"), episode_group);
        Box::pin(async move { found })
    }

    fn obtain_images<'a>(&'a self, media: &'a mut MediaInfo) -> BoxFuture<'a, ()> {
        self.0.record(json!(["images", media.title()]));
        if media.get("backdrop_path").is_none_or(Value::is_null) {
            let url = "https://image.example/original/fanart.jpg";
            media.set("backdrop_path", json!(url));
        }
        Box::pin(async {})
    }

    fn supplement(&self, mut media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        self.0.record(json!(["supplement", media.title()]));
        let names = self.0.field("names");
        media.set("names", if names.is_null() { json!([]) } else { names });
        Box::pin(async move { media })
    }

    fn finalize(&self, media: MediaInfo) -> BoxFuture<'_, MediaInfo> {
        let selected = &media.classification().unwrap()["effective"];
        self.0.record(json!([
            "finalize",
            media.title(),
            selected["category_id"],
            selected["category_path"],
            selected["source"],
        ]));
        Box::pin(async move { media })
    }
}

impl IdentityProjector for Port {
    fn project<'a>(
        &'a self,
        identity: &'a SubscriptionIdentity,
    ) -> BoxFuture<'a, Result<Option<ProjectedIdentity>, String>> {
        self.0.record(json!([
            "convert",
            identity.media_source,
            identity.media_id,
            identity.media_type,
            identity.season
        ]));
        let key = format!("{}:{}", identity.media_source, identity.media_id);
        let found = self.0.entry("projections", &key).unwrap_or(Value::Null);
        Box::pin(async move {
            if found == "error" {
                return Err("转换失败".into());
            }
            Ok(found.as_object().map(|found| ProjectedIdentity {
                media_id: found["id"]
                    .as_str()
                    .map_or_else(|| found["id"].to_string(), str::to_owned),
                season: found.get("season").and_then(Value::as_i64),
            }))
        })
    }
}

impl ExistenceSource for Port {
    fn server_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_item_id<'a>(
        &'a self,
        _query: &'a ItemQuery,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        _itemid: Option<&'a str>,
        _server: Option<&'a str>,
        raise_on_query_failure: bool,
    ) -> BoxFuture<'a, Result<Option<ExistingMedia>, MediaServerQueryError>> {
        self.0
            .record(json!(["exists", media.title(), raise_on_query_failure]));
        let (source, media_id) = media.identity().unwrap();
        let found = self.0.field("library")[format!("{source}:{media_id}")].clone();
        Box::pin(async move {
            if found == "fail" && raise_on_query_failure {
                return Err(MediaServerQueryError("媒体库查询失败".into()));
            }
            Ok(found.as_object().map(|seasons| ExistingMedia {
                seasons: seasons
                    .iter()
                    .map(|(season, episodes)| {
                        let episodes = episodes.as_array().unwrap().iter();
                        let episodes = episodes.filter_map(Value::as_i64).collect();
                        (season.parse().unwrap(), episodes)
                    })
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            }))
        })
    }

    fn recognize_media<'a>(
        &'a self,
        mtype: Option<MediaType>,
        media_source: &'a str,
        media_id: &'a str,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        self.0.record(json!([
            "recognize_existing",
            mtype.map(MediaType::as_str),
            media_source,
            media_id,
            episode_group
        ]));
        let key = format!("{media_source}:{media_id}");
        let found = self.0.lookup(&key, episode_group);
        Box::pin(async move { found.unwrap() })
    }
}

impl DownloadMessenger for Port {
    fn post_message(&self, message: NotificationMessage) -> BoxFuture<'_, ()> {
        let text = Value::Object(message.model_dump()).to_string();
        self.0.record(json!(["message", text]));
        Box::pin(async {})
    }

    fn system_message<'a>(&'a self, text: &'a str, title: &'a str) -> BoxFuture<'a, ()> {
        self.0.record(json!(["system_message", text, title]));
        Box::pin(async {})
    }
}

impl NewSubscriptionSearch for Port {
    fn queue(&self, subscribe_id: i64) -> BoxFuture<'_, Result<(), String>> {
        self.0.record(json!(["search", subscribe_id]));
        let failed = self.0.field("search") == "fail";
        Box::pin(async move {
            if failed {
                Err("入队失败".into())
            } else {
                Ok(())
            }
        })
    }
}

impl SubscriptionCompletion for Port {
    fn reconcile_pending(&self) -> BoxFuture<'_, SubscribeResult<()>> {
        self.0.record(json!(["reconcile_pending"]));
        Box::pin(async { Ok(()) })
    }

    fn reconcile<'a>(
        &'a self,
        subscribe: &'a SubscriptionSnapshot,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, SubscribeResult<bool>> {
        self.0.record(json!([
            "reconcile",
            subscribe.id,
            subscribe.total_episode,
            meta_view(meta),
            media.title()
        ]));
        let conflicts = self.0.field("completion_conflicts");
        let conflict = conflicts
            .as_array()
            .is_some_and(|ids| ids.contains(&json!(subscribe.id)));
        Box::pin(async move {
            if conflict {
                Err(SubscribeError::CompletionConflict(subscribe.id))
            } else {
                Ok(false)
            }
        })
    }
}

impl CheckHost for Port {
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>) {
        self.0.record(json!(["progress", value, text, data]));
    }
}

/// 调用记录的可比较形式：JSON 文本参数保留键顺序；进度值统一成浮点数。
pub fn comparable(calls: &Value) -> Vec<String> {
    calls
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            let mut call = call.clone();
            if call[0] == "progress" {
                call[1] = json!(call[1].as_f64());
                // 进度数据的键顺序没有意义
                if let Some(data) = call[3].as_object_mut() {
                    data.sort_keys();
                }
            }
            if let ("event" | "message", Some(Value::String(text))) = (
                call[0].as_str().unwrap(),
                call.as_array().unwrap().last().cloned(),
            ) {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                *call.as_array_mut().unwrap().last_mut().unwrap() = parsed;
            }
            call.to_string()
        })
        .collect()
}

/// 种子之外的系统配置：默认订阅设置。
pub async fn configure(pool: &sqlx::PgPool, scenario: &Value) {
    let keys = ["DefaultTvSubscribeConfig", "DefaultMovieSubscribeConfig"];
    for key in keys {
        sqlx::query("DELETE FROM systemconfig WHERE key = $1")
            .bind(key)
            .execute(pool)
            .await
            .unwrap();
        if let Some(value) = scenario["config"].get(key) {
            sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, $2::text::json)")
                .bind(key)
                .bind(value.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

/// 比较四张表。
pub fn compare_tables(name: &str, want: &Value, got: &Value, failures: &mut Vec<String>) {
    for table in super::scenario::TABLES {
        let (want, got) = (&want[table], &got[table]);
        if want["columns"] != got["columns"] {
            failures.push(format!("{name} 表 {table} 的列不同"));
        }
        let rows = |side: &Value| side["rows"].as_array().unwrap().clone();
        let (want, got) = (rows(want), rows(got));
        if want.len() != got.len() {
            failures.push(format!(
                "{name} 表 {table}：期望 {} 行，实际 {} 行",
                want.len(),
                got.len()
            ));
        }
        for (want, got) in want.iter().zip(&got).filter(|(want, got)| want != got) {
            failures.push(format!("{name} 表 {table}\n  期望 {want}\n  实际 {got}"));
        }
    }
}
