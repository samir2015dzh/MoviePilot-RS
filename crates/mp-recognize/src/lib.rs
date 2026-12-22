//! 媒体识别链与共享识别（P3 工单 #36），以及媒体搜索、身份转换与共享关系（P7 工单 #77）。
//!
//! 把元数据（[`mp_meta::MetaInfo`]，由标题或路径加自定义识别词解析）经 TMDB / 豆瓣模块匹配、
//! 识别缓存、插件补充与共享识别，组装成 [`MediaInfo`]。移植自 Python：
//!
//! - `app/chain/_recognition.py`（`RecognitionMixin`：计划、状态机、共享查询/上报、命中计数、插件补充）；
//! - `app/chain/media/recognition.py`、`plugin.py`、`path.py`（`recognize_by_meta`、`recognize_help`、
//!   `recognize_by_path`、主来源补入）；
//! - `app/adapters/external/server.py`（共享识别查询、上报、去重与退避）；
//! - `app/domain/context.py` 的 `MediaInfo` 与 `app/domain/projection/`（TMDB、豆瓣投影）；
//! - `app/modules/themoviedb/` 与 `app/modules/douban/` 的 `recognize_media`，`TmdbCache`。
//!
//! 只走 Python 的异步路径（`async_recognize_media` 等）；不提供业务端点。
//!
//! # 为什么是新 crate
//!
//! 识别链同时依赖 `mp-meta`（元数据与识别词）、`mp-media`（TMDB/豆瓣客户端）、`mp-http`（共享识别服务）、
//! `mp-config`（运行配置）与 PostgreSQL（共享命中计数写 `systemconfig`）。放进 `mp-media` 会让纯客户端 crate
//! 依赖数据库与识别链状态；放进 `mp-core`/`mp-api` 又过早绑定业务层。单独的 `mp-recognize` 位于客户端之上、
//! 业务层之下，后续订阅、整理、刮削等 P4 链直接依赖它即可。
//!
//! # Python → Rust 对照
//!
//! | Python | Rust |
//! | --- | --- |
//! | `RecognitionMixin.async_recognize_media`（`_build_recognition_plan`、`_recognition_steps`） | [`RecognitionChain::recognize_media`] |
//! | `MediaChain._native_recognition_kwargs`（补入 TMDB 主来源） | [`ChainFlavor::Media`] |
//! | `MediaChain.async_recognize_by_meta` / `_accepted_recognition` | [`RecognitionChain::recognize_by_meta`] |
//! | `MediaChain.async_recognize_help` / `_video_help_elements` | `RecognitionChain::recognize_help`（私有） |
//! | `MediaChain.async_recognize_by_path` | [`RecognitionChain::recognize_by_path`] |
//! | `_async_supplement_media_recognize` / `_media_info_from_plugin` | `media.recognize` 事件，经 [`RecognitionHooks`] |
//! | `ChainEventType.NameRecognize` / `MediaRecognize`、`eventmanager.check/async_send_event` | [`ChainEvent`]、[`RecognitionHooks`] |
//! | `async_run_module` 的模块异常隔离 | [`RecognitionHooks::module_error`]（默认记日志） |
//! | `_record_media_recognize_share_hit`（`SystemConfigKey.MediaRecognizeShareCount`） | [`ShareHitCounter`]、[`PgShareHitCounter`] |
//! | `MoviePilotServerHelper`（`server.py`）的共享识别部分 | [`ShareClient`] |
//! | `TheMovieDbModule.async_recognize_media` / `async_update_recognize_cache` | [`TmdbRecognizer`] |
//! | `DoubanModule.async_recognize_media` | [`DoubanRecognizer`] |
//! | `TmdbCache` | [`TmdbCache`] |
//! | `MediaAuxiliaryOwner.async_supplement_media_info`、`MediaAuxiliaryProviderMixin` | [`RecognitionChain::supplement_media_info`] |
//! | `MediaInfo`（`from_dict`、`to_dict`、`title_year`、`detail_link`） | [`MediaInfo`] |
//! | `app/domain/projection/tmdb.py`、`douban.py`、`ProjectionBuilder` | [`projection`] |
//! | `normalize_media_source`、`resolve_media_identity`、`MediaType.to_agent/from_agent` | [`identity`] |
//! | `MediaSearchOwner.async_search`、`async_search_persons/collections`、`async_tmdb_seasons`、`async_tmdb_group_seasons` | [`search`] |
//! | `TmdbChain`、`DoubanChain` 的异步资料查询（相似、推荐、合集、演员、人物、参演作品、单集、豆瓣详情） | [`details`] |
//! | `MediaProjectionOwner.async_convert_media_identity` / `async_match_media_mapping` | [`IdentityConverter`] |
//! | `MediaMappingClient`（中心服务的共享关系） | [`mapping::client::MediaMappingClient`] |
//! | `MediaMappingLookup`（详情页按需查找） | [`mapping::lookup::MediaMappingLookup`] |
//! | `app.runtime.cache.fresh` / `async_fresh` | [`mp_media::cache::fresh_scope`] |
//!
//! # 序列化
//!
//! [`MediaInfo`] 用保持插入顺序的 `serde_json::Map` 存全部字段，字段顺序同 Python `vars(MediaInfo())`。
//! [`MediaInfo::to_dict`] 对齐 Python `MediaInfo.to_dict()`：`type` 为 `MediaType.value`（`电影`、`电视剧`），
//! `category` 取媒体库分类，`classification` 为分类结果对象（未分类时为 `null`），`tmdb_info`/`douban_info` 置空，追加 `detail_link`
//! 与 `title_year`；识别时附加的 `recognize_cache_hit` 动态属性排在它们之前。契约
//! `contracts/recognition/scenarios.json` 中的 `media` 就是 Python `to_dict()` 的结果，回放测试逐字段比较。
//!
//! # 装配
//!
//! [`RecognitionChain::from_settings`] 从部署配置装配：TMDB 客户端与识别缓存（`cache_path()/recognize/tmdb.json`）、
//! 豆瓣模块（来源设置取 `RECOGNIZE_SOURCE`/`SEARCH_SOURCE`）、共享识别（`MEDIA_RECOGNIZE_SHARE`、
//! `MEDIA_RECOGNIZE_SHARE_API`、`MP_SERVER_HOST`、`PROXY_HOST`）。命中计数与插件扩展点另行注入
//! （[`RecognitionChain::with_counter`]、[`RecognitionChain::with_hooks`]）；二级分类收口由
//! [`RecognitionChain::with_finalizer`] 注入（`mp-classify` 的分类执行服务）。后续的“外部模型辅助识别”
//! （识别失败入队 + webhook）也通过 [`RecognitionHooks`] 接入。
//!
//! # 与 Python 的有意差异
//!
//! - **只实现异步路径**；Python 同步 ABI 不移植。
//! - **识别缓存持久化**：Python 用 pickle 文件，Rust 写 JSON（`{"version":1,"items":{键:{value, expires_at}}}`），
//!   两者不互通；切换实现时缓存从空开始（只影响命中率，不影响结果）。
//! - **识别缓存的保存**：写临时文件再改名，写文件时不占用读写缓存的锁；配置变更换新缓存后，旧缓存不再写文件
//!   （[`TmdbCache::replaced`]）。Python 的删除、清空与定时保存在锁内直接写原文件。
//! - **补图**：识别结果收口时 Python 会做图片补全（`obtain_images`），属于后续工单，未移植。二级分类经
//!   [`MediaFinalizer`] 在 `recognize_media` 与 `recognize_by_meta` 末尾收口（与 Python 相同，按元数据识别时
//!   会收口两次）；未注入时识别结果不带分类。
//! - **插件识别模块**：Python 允许插件注册 `recognize_media` 模块，Rust 只调用 TMDB 与豆瓣；插件只能经
//!   `name.recognize` / `media.recognize` 事件参与。
//! - **配置快照**：Python 每次读运行时配置，Rust 在构造时快照；配置变更后用 [`RecognitionChain::rebuilt`] 重建并
//!   换到 [`ChainHandle`] 里，已经开始的识别仍按旧配置完成。
//! - **安装实例标识**：只按根目录 `st_dev`/`st_ino` 生成，Python 读取失败时按 MAC 地址回退，未移植。
//! - **非服务端共享地址**：Python 用 httpx 默认请求头（`python-httpx/<版本>` UA），Rust 不带 UA，
//!   契约中这类 UA 归一为 `<httpx-default>` 与“无 UA”对应。
//! - **上报去重指纹**：季号按 JSON 文本比较（Python 比较原始对象，`1` 与 `1.0` 视为相同）。
//! - **数值细节**：评分 `round(x, 1)` 用十进制格式化实现；布尔值不视为整数（Python `True == 1`）；
//!   超出 64 位的标识按无效处理；`str.isdigit` 只接受 ASCII 数字（Python 还接受其他 Unicode 数字）。
//! - **插件返回的类型**：`mediainfo.type` 不是字符串（也不是 `null`）时视为格式错误并忽略该结果。
//! - **媒体映射**：身份转换只实现目标为 TMDB 的方向；Python `MediaMappingClient` 的同步入口与插件转换事件未移植。
//! - **搜索词中的年份**只认 ASCII 数字（Python `\d` 还认其他文字的十进制数字）。
//! - **剧集组**：请求的剧集组为空字符串且元数据也没有剧集组时传 `None`（Python 传 `""`，下游行为相同）。

mod auxiliary;
pub mod chain;
pub mod convert;
pub mod details;
pub mod douban;
pub mod error;
pub mod hooks;
pub mod identity;
pub mod mapping;
pub mod media_info;
pub mod projection;
pub mod search;
pub mod share;
pub mod tmdb;
pub mod tmdb_cache;

use std::sync::Arc;

use mp_media::douban::SourceSettings;
use mp_media::{DoubanModule, TmdbApi};
use mp_meta::ParseOptions;

pub use chain::{
    ChainFlavor, ChainHandle, ChainSettings, MetaRequest, RecognitionChain, RecognizeRequest,
};
pub use convert::IdentityConverter;
pub use douban::DoubanRecognizer;
pub use error::{ModuleError, ModuleFailure, RecognizeError};
pub use hooks::{
    ChainEvent, MediaFinalizer, NoHooks, PgShareHitCounter, RecognitionHooks, ShareHitCounter,
};
pub use mapping::{MappingKind, MediaMapping, MediaMappingPort, MediaMappingQuery};
pub use media_info::MediaInfo;
pub use projection::{ProjectionContext, ProjectionError};
pub use search::{PersonGroup, SearchSources, search_meta};
pub use share::{ShareClient, ShareConfig, ShareParams};
pub use tmdb::{RecognizeArgs, TmdbRecognizer};
pub use tmdb_cache::{TmdbCache, TmdbCacheConfig};

impl RecognitionChain {
    /// 由部署配置装配识别链（TMDB、豆瓣、识别缓存与共享识别）。
    ///
    /// `app_version` 为带 `v` 前缀的版本号（用于共享识别的 `USER_AGENT`）；`parse_options` 为
    /// 自定义识别词等识别选项。
    #[must_use]
    pub fn from_settings(
        settings: &mp_config::Settings,
        app_version: &str,
        parse_options: Arc<ParseOptions>,
    ) -> Self {
        let cache = Arc::new(TmdbCache::new(TmdbCacheConfig::from_settings(settings)));
        Self::assemble(settings, app_version, parse_options, cache)
    }

    /// 配置变更后按新配置重新装配，沿用命中计数、扩展点、分类收口与 TMDB 识别缓存。
    ///
    /// 缓存的语言、容量或有效期也变了时，先把未落盘的条目写入文件，再按新配置新建并从文件恢复；会读写文件，
    /// 须在可以阻塞的线程上调用。
    #[must_use]
    pub fn rebuilt(
        &self,
        settings: &mp_config::Settings,
        app_version: &str,
        parse_options: Arc<ParseOptions>,
    ) -> Self {
        let config = TmdbCacheConfig::from_settings(settings);
        let current = self.tmdb().map(|tmdb| Arc::clone(tmdb.cache()));
        let cache = match current {
            Some(cache) if *cache.config() == config => cache,
            Some(cache) => cache.replaced(config),
            None => Arc::new(TmdbCache::new(config)),
        };
        self.with_extensions_of(Self::assemble(settings, app_version, parse_options, cache))
    }

    fn assemble(
        settings: &mp_config::Settings,
        app_version: &str,
        parse_options: Arc<ParseOptions>,
        cache: Arc<TmdbCache>,
    ) -> Self {
        let projection = ProjectionContext::new(settings, Arc::clone(&parse_options));
        let tmdb = TmdbRecognizer::new(
            TmdbApi::from_settings(settings, None),
            cache,
            settings.recognize_source.clone(),
            projection.clone(),
        );
        let douban_module =
            DoubanModule::from_settings(settings).with_parse_options(Arc::clone(&parse_options));
        douban_module.set_sources(SourceSettings::from_settings(settings));
        let douban = DoubanRecognizer::new(douban_module, projection);
        let share = Arc::new(ShareClient::new(ShareConfig::from_settings(
            settings,
            app_version,
        )));
        Self::new(
            Some(tmdb),
            Some(douban),
            share,
            ChainSettings::from_settings(settings),
            parse_options,
        )
    }
}
