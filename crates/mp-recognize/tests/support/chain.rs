//! 把识别链接到本地 mock 代理（[`MockProxy`]）的装配，供本 crate 与 mp-api 的契约回放共用。
//!
//! 与导出脚本的接线对应：豆瓣签名用固定日期、User-Agent 按次序轮换、重试等待只记录不真的睡眠。
//! 引用方须同时在 crate 根声明 `mod support`（同目录的 `mod.rs`）。

#![allow(dead_code)]

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mp_media::douban::api::{DoubanApi, DoubanCache, DoubanConfig};
use mp_media::douban::{DoubanModule, SourceSettings};
use mp_media::tmdb::client::{ResponseCache, TmdbClient, TmdbConfig};
use mp_media::{TmdbApi, ZhconvConverter};
use mp_meta::ParseOptions;
use mp_recognize::hooks::BoxFuture;
use mp_recognize::{
    ChainEvent, ChainSettings, DoubanRecognizer, ModuleFailure, ProjectionContext,
    RecognitionChain, RecognitionHooks, ShareClient, ShareConfig, TmdbCache, TmdbCacheConfig,
    TmdbRecognizer,
};
use serde_json::{Map, Value, json};

use crate::support::MockProxy;

/// 契约里的固定假值。
pub struct ChainEnv<'a> {
    pub proxy: &'a MockProxy,
    pub fake_key: &'a str,
    pub fake_key2: &'a str,
    pub load_ts: &'a str,
    pub call_ts: &'a str,
    /// 中心服务请求的 User-Agent 与安装实例标识
    pub user_agent: &'a str,
    pub user_uid: &'a str,
}

/// 装配好的识别链与测试要观察的部件。
pub struct ChainParts {
    pub chain: RecognitionChain,
    pub cache: Arc<TmdbCache>,
    pub tmdb: TmdbApi,
    pub douban: DoubanModule,
    pub sleeps: Arc<Mutex<Vec<u64>>>,
}

/// 场景设置 → 部署配置（配置目录放在临时目录）。
pub fn load_settings(
    config_dir: &Path,
    values: &Map<String, Value>,
    fake_key: &str,
    proxy: &str,
) -> mp_config::Settings {
    let mut vars = vec![
        ("CONFIG_DIR".to_owned(), config_dir.display().to_string()),
        ("TMDB_API_KEY".to_owned(), fake_key.to_owned()),
        ("PROXY_HOST".to_owned(), proxy.to_owned()),
    ];
    for (key, value) in values {
        let text = match value {
            Value::String(text) if text.is_empty() => continue,
            Value::String(text) => text.clone(),
            Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
            other => other.to_string(),
        };
        vars.push((key.clone(), text));
    }
    mp_config::Settings::load_with(mp_config::Environment::new(vars), Vec::new())
        .expect("配置可以加载")
}

/// 没有插件的宿主：不应答任何事件，只记录被隔离的模块异常。
#[derive(Debug, Default)]
pub struct ModuleErrors(Mutex<Vec<Value>>);

impl ModuleErrors {
    /// 取出并清空已记录的异常。
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl RecognitionHooks for ModuleErrors {
    fn check(&self, _: ChainEvent) -> bool {
        false
    }

    fn send(
        &self,
        _: ChainEvent,
        _: Map<String, Value>,
    ) -> BoxFuture<'_, Option<Map<String, Value>>> {
        Box::pin(async { None })
    }

    fn module_error(&self, failure: &ModuleFailure) {
        self.0.lock().unwrap().push(json!({
            "module": failure.module, "method": failure.method, "error": failure.error.class,
        }));
    }
}

impl ChainEnv<'_> {
    /// 新建一条缓存为空的识别链。
    pub fn build(
        &self,
        settings: &mp_config::Settings,
        parse_options: &Arc<ParseOptions>,
    ) -> ChainParts {
        let projection = ProjectionContext::new(settings, Arc::clone(parse_options));
        let tmdb = TmdbApi::new(
            TmdbClient::new(
                TmdbConfig {
                    proxy: Some(self.proxy.url()),
                    retry_backoff: Duration::from_millis(20),
                    ..TmdbConfig::from_settings(settings, None)
                },
                Arc::new(ResponseCache::from_settings(settings)),
            ),
            Arc::new(ZhconvConverter),
        );
        let cache = Arc::new(TmdbCache::new(TmdbCacheConfig {
            path: None,
            ..TmdbCacheConfig::from_settings(settings)
        }));
        let recognizer = TmdbRecognizer::new(
            tmdb.clone(),
            Arc::clone(&cache),
            settings.recognize_source.clone(),
            projection.clone(),
        );

        let ua_counter = Arc::new(AtomicUsize::new(0));
        let call_ts = self.call_ts.to_owned();
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let sleep_log = Arc::clone(&sleeps);
        let douban = DoubanModule::new(DoubanApi::new(
            DoubanConfig {
                api_key: self.fake_key.to_owned(),
                api_key2: self.fake_key2.to_owned(),
                proxy: Some(self.proxy.url()),
                call_ts: Arc::new(move || call_ts.clone()),
                load_ts: self.load_ts.to_owned(),
                pick_user_agent: Arc::new(move |len| {
                    ua_counter.fetch_add(1, Ordering::SeqCst) % len
                }),
                ..DoubanConfig::default()
            },
            Arc::new(DoubanCache::new(256, Duration::from_hours(24))),
        ))
        .with_converter(Arc::new(ZhconvConverter))
        .with_parse_options(Arc::clone(parse_options))
        .with_sleeper(Arc::new(move |secs| {
            sleep_log.lock().unwrap().push(secs);
            Box::pin(async {})
        }));
        douban.set_sources(SourceSettings::from_settings(settings));

        let share = Arc::new(ShareClient::new(ShareConfig {
            user_agent: self.user_agent.to_owned(),
            user_uid: Some(self.user_uid.to_owned()),
            ..ShareConfig::from_settings(settings, "v2.0.0")
        }));
        assert_eq!(
            share.config().proxy.as_deref(),
            Some(self.proxy.url().as_str())
        );
        let chain = RecognitionChain::new(
            Some(recognizer),
            Some(DoubanRecognizer::new(douban.clone(), projection)),
            share,
            ChainSettings::from_settings(settings),
            Arc::clone(parse_options),
        );
        ChainParts {
            chain,
            cache,
            tmdb,
            douban,
            sleeps,
        }
    }
}
