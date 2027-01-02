//! 外部媒体数据客户端：TMDB 与 Fanart（P3 工单 #34）、豆瓣（P3 工单 #35，见 [`douban`]）。
//!
//! 移植自 Python `app/modules/themoviedb/`（`tmdbv3api`、`tmdbapi.py`、模块级名称识别计划）与
//! `app/modules/fanart/`，只走 Python 的异步路径（Rust 版只有异步客户端，对应 `AsyncRequestUtils`）。
//! 不提供业务端点；识别缓存、`MediaInfo` 组装与 `recognize_media` 属于 #36（见 `mp-recognize` crate），刮削与分类属于 P4。
//!
//! # Python → Rust 对照
//!
//! | Python | Rust |
//! | --- | --- |
//! | `tmdbv3api.tmdb.TMDb`（`async_request`、`_async_request_obj`） | [`tmdb::TmdbClient::request_obj`] |
//! | `TMDb.request` 上的 `@cached` | [`tmdb::ResponseCache`]（[`cache::TlruCache`]） |
//! | `app.runtime.cache.fresh` / `async_fresh` / `is_fresh`（跳过 `@cached` 读取） | [`cache::fresh_scope`]、[`cache::is_fresh`] |
//! | `Search` / `Find` / `Movie` / `TV` / `Season` / `Episode` / `Person` / `Collection` / `Group` 的 `async_*` | [`tmdb::TmdbClient`] 的同名方法 |
//! | `TmdbApi.async_search_*`、`async_get_*` | [`tmdb::TmdbApi`] 的同名方法 |
//! | `TmdbApi.async_match` / `async_match_multi` / `async_match_by_imdb_id` | [`tmdb::TmdbApi::match_media`]、`match_multi`、`match_by_imdb_id` |
//! | `TmdbApi.async_get_info` / `_project_info` | [`tmdb::TmdbApi::get_info`] |
//! | `_build_match_plan`、`_build_*_candidate_plan`、`_season_year_matches` 等 | [`tmdb::plan`] |
//! | `TheMovieDbModule._prepare_search_names` / `_build_match_plan` | [`tmdb::prepare_search_names`]、[`tmdb::build_module_match_plan`] |
//! | `TheMovieDbModule._async_search_by_name` / `async_match_tmdbinfo` / `_async_get_info_by_tmdbid` | [`tmdb::TmdbApi::search_by_name`]、`match_tmdbinfo`、`get_info_by_tmdbid` |
//! | `TheMovieDbModule._disambiguate_by_meta` | [`tmdb::disambiguate_by_meta`] |
//! | `FanartModule.async_obtain_images` / `metadata_img` / `__async_obtain_fanart_images` | [`fanart::FanartClient::obtain_images`]、`metadata_img`、`fanart_images` |
//! | `app.foundation.text.remove_punctuation` / `contains_chinese` / `convert` | [`text::remove_punctuation`]、[`text::contains_chinese`]、[`zh::ChineseConverter`] |
//!
//! 结果字典用 `serde_json::Map`（保持插入顺序），`media_type` 写成 Python `MediaType.value`
//! （`电影`、`电视剧`；合集为 `系列`）。`Option<Record>` 的 `None` 对应 Python `None`，空对象对应 `{}`。
//! 取值与 `mp_meta::MediaType::as_str` 相同，本 crate 经 [`tmdb::plan::media_type_value`] 取值。
//!
//! 客户端从部署配置构造：[`tmdb::TmdbApi::from_settings`]、[`fanart::FanartClient::from_settings`]
//! （进程内共享响应缓存，容量与 TTL 取自 `Settings::conf()` 与 `EMPTY_RESULT_CACHE_TTL`）。
//!
//! # 与 Python 的有意差异
//!
//! - **只实现异步路径**。Python 同步路径的几处不同（同步 TMDB 重试只对自有会话的 GET 重建会话；
//!   同步 Fanart 在非 2xx 时返回 `{}`、连接失败返回 `None`）不移植。
//! - **简繁转换可注入**：运行时默认 [`zh::ZhconvConverter`]（与 Python 同版本的 `zhconv` 0.4.1，
//!   对照 `contracts/zhconv/` 逐条一致），见 [`zh`]。TMDB 契约回放仍注入 Python 实际转换结果的查表实现。
//! - **单个客户端承载所有 tmdbv3api 对象**：Python 每个对象类各持一个 `TMDb` 实例，但限流与分页状态
//!   都在同一次请求内写入并读取，合并后行为不变；分页状态（`page`、`total_results`）只用于日志，未保留。
//! - **响应解析**：JSON 按 UTF-8（允许 BOM）严格解码，非 UTF-8 走“编码异常”消息分支；Python 还能解析
//!   UTF-16/32、`NaN`/`Infinity` 与超出 64 位的整数，Rust 视为无效 JSON。
//! - **`Content-Encoding` 诊断**：mp-http 解压后会去掉 `Content-Encoding` 响应头，压缩过的非 JSON 响应
//!   在 Rust 中显示正文预览，Python 显示“响应内容编码异常”。
//! - **类型不符的字段**：Python 在标题、日期、`likes`、结果数组等字段类型异常时会抛 `TypeError`/
//!   `AttributeError`（有的被吞掉、有的向上抛），Rust 统一按缺失处理：非字符串标题不相符、非对象条目忽略、
//!   非数组 `results` 视为空、无法解析的 `likes` 记 0、`id` 为布尔值的候选不查详情（Python 会请求 `/movie/True`）。
//! - **`get_collection`**：`parts` 不是数组时返回 `None`（Python 原样返回该值）。
//! - **限流与重试等待**：重试等待默认 2 秒，可在 [`tmdb::TmdbConfig::retry_backoff`] 调整（测试用短间隔）。
//! - **经代理的超时**：Python 经代理请求 HTTPS 时，超时不受 `raise_exception=False` 约束而直接抛出，TMDB 客户端
//!   因此不重试，也不算连接失败；Rust 与不经代理时一样重试一次，仍算连接失败。
//! - **Fanart**：User-Agent 由 mp-http 决定（Python httpx 默认 `python-httpx2/<版本>`）；缓存键里的标识
//!   一律是整数（Python 区分 `550` 与 `"550"`）；缺图告警不做去重。
//! - **地址里的标识**：剧集组编号与豆瓣标识编码成一个路径段，空串、`.`、`..` 不请求、按没有结果处理；Python 原样
//!   拼进地址，`..`、`/`、`?`、`#` 能改写请求目标与查询参数。数字与字母组成的正常标识两边相同；需要编码的豆瓣标识
//!   （如中文，豆瓣没有这样的条目）签名按编码后的路径计算，与 Python 不同。
//! - **discover / trending**：Python 仓的 `tmdbv3api/objs` 中已没有这两个模块（只剩过期的字节码），未移植。

pub mod artwork;
pub mod cache;
pub mod douban;
pub mod fanart;
pub mod outage;
pub mod text;
pub mod tmdb;
pub mod zh;

pub use douban::{DoubanApi, DoubanConfig, DoubanError, DoubanModule};
pub use fanart::{FanartClient, FanartConfig, FanartImages, FanartMedia};
pub use text::Record;
pub use tmdb::{MatchMeta, MatchRequest, TmdbApi, TmdbClient, TmdbConfig, TmdbError};
pub use zh::{ChineseConverter, IdentityConverter, TableConverter, ZhconvConverter};
