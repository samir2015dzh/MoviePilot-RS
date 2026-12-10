//! 豆瓣客户端与识别模块（P3 工单 #35）。
//!
//! 移植自 Python `app/modules/douban/apiv2.py`（`DoubanApi`）与 `app/modules/douban/__init__.py`
//! （`DoubanModule` 的识别、搜索、详情、演职员、推荐、人物与补图），只走 Python 的异步路径。
//! 刮削（`DoubanScraper`、`metadata_nfo`、`metadata_img`）属于 P4；`MediaInfo` 组装属于 #36，
//! 这里返回豆瓣原始条目（Python 里的 `douban_info`）。
//!
//! - [`api`]：Frodo 签名、查询参数、User-Agent 池、响应缓存、响应判定与全部接口；
//! - [`plan`]：模块的纯决策与投影（名称匹配、来源准入、识别计划、`MediaPerson` 投影等）；
//! - [`module`]：[`DoubanModule`]（限流、重试与各业务入口）；
//! - [`limiter`]：指数退避限流器；[`json`]：按 Python `json.loads` 规则解码；[`error`]：错误类型。
//!
//! # Python → Rust 对照
//!
//! | Python | Rust |
//! | --- | --- |
//! | `DoubanApi.__sign` | [`api::sign`] |
//! | `DoubanApi._prepare_get_request` / `_prepare_post_request` | [`api::DoubanApi::prepare_get`]、[`api::DoubanApi::prepare_post`] |
//! | `DoubanApi._handle_response` | [`api::handle_response`] |
//! | `__async_invoke` / `__async_post` 上的 `@cached(shared_key="get"/"post")` | [`api::DoubanCache`] |
//! | `DoubanApi.async_search` / `async_movie_search` / … / `async_person_work` / `async_imdbid` | [`api::DoubanApi`] 的同名方法 |
//! | `DoubanApi.clear_cache` | [`api::DoubanApi::clear_cache`] |
//! | `DoubanModule.async_match_doubaninfo`（`@retry` + `@rate_limit_exponential`） | [`DoubanModule::match_doubaninfo`] |
//! | `DoubanModule.async_douban_info`（`@rate_limit_exponential`） | [`DoubanModule::douban_info`] |
//! | `DoubanModule.async_recognize_media` / `_video_recognition_plan` / `_prepare_video_plan` | [`DoubanModule::recognize_media`]、[`plan::video_plan`]、[`plan::prepare_video_plan`] |
//! | `async_search_medias` / `_search_plan` / `_build_search_medias_result` | [`DoubanModule::search_medias`]、[`plan::search_plan`]、[`plan::build_search_medias`] |
//! | `async_search_persons` / `_project_person_search` | [`DoubanModule::search_persons`]、[`plan::project_person_search`] |
//! | `_process_search_results` / `_process_imdbid_result` | [`plan::process_search`]、[`plan::process_imdbid`] |
//! | `_classify_douban_detail` / `_douban_detail_order` / `_merge_douban_celebrities` | [`plan::classify_detail`]、[`plan::detail_order`]、[`plan::merge_celebrities`] |
//! | `async_douban_movie_credits` / `async_douban_tv_credits` / `_process_celebrity_data` | [`DoubanModule::movie_credits`]、`tv_credits`、[`plan::celebrity_persons`] |
//! | `async_douban_movie_recommend` / `async_douban_tv_recommend` | [`DoubanModule::movie_recommend`]、`tv_recommend` |
//! | `async_douban_person_detail` / `async_douban_person_credits` | [`DoubanModule::person_detail`]、[`DoubanModule::person_credits`] |
//! | `async_obtain_images` / `_process_douban_images` | [`DoubanModule::obtain_images`]、[`plan::apply_images`] |
//! | `test` / `clear_cache` | [`DoubanModule::test`]、[`DoubanModule::clear_cache`] |
//! | `MediaPerson(...).model_dump(exclude_unset=True)` | [`plan::media_person`] |
//! | `app.runtime.rate.ExponentialBackoffRateLimiter` | [`limiter::ExponentialLimiter`] |
//!
//! 装配：[`DoubanModule::from_settings`]（共享响应缓存，容量取 `CONF.douban`、存活时间取
//! `CONF.meta`；来源设置取 `SEARCH_SOURCE`、`RECOGNIZE_SOURCE`）。时间戳、User-Agent 选择、
//! 重试等待与简繁转换都可注入（[`api::DoubanConfig`]、[`DoubanModule::with_sleeper`]、
//! [`DoubanModule::with_converter`]）。
//!
//! # 原样保留的 Python 行为（R4）
//!
//! - User-Agent 池漏逗号，前两项拼成一项，池里只有 3 项；`tv_search` 的路径与电影搜索相同。
//! - 带 `ts` 参数的接口默认用模块加载日期（进程内首次使用时求值后固定），其余接口用调用时日期；
//!   `ts` 进入缓存键，所以跨日后搜索仍命中加载日的缓存，而 `IMDb` 查询的 `ts` 只用于缓存键、不发送。
//! - 签名只覆盖方法、路径与 `_ts`，不含查询参数；`apiKey` 不能被业务参数覆盖。
//! - 缓存保存共享对象：演员 `id` 的改写、演职员合并到详情、`IMDb` 结果 `id` 的改写都会留在缓存里，
//!   之后的同键请求直接得到修改后的对象。
//! - `match_doubaninfo` 对任何解码错误重试 5 次（等待 3、9、27、81 秒），限流错误不重试；
//!   `douban_info` 的 `raise_exception` 只在调用方显式传入时生效。
//! - `test` 不看状态码，取得任何 HTTP 响应即判定连通。
//!
//! # 与 Python 的有意差异
//!
//! - **只实现异步路径**；同步客户端与会话关闭（`close`/`stop`）不移植。
//! - **返回原始条目**：`MediaInfo` 的组装（含搜索结果按投影类型追加“第N季”）留给 #36，
//!   [`plan::SearchMedia`] 给出季号与标题后缀。`MediaPerson` 以 `model_dump(exclude_unset=True)` 的
//!   字典形式返回。
//! - **限流器按模块实例**：Python 的限流状态挂在被装饰函数上（进程全局），Rust 挂在
//!   [`DoubanModule`] 实例上（`Clone` 共享同一状态）。
//! - **缓存别名只到顶层对象**：Python 合并演职员后，详情里的 `actors` 与演职员缓存里的列表是同一对象，
//!   之后改写演员 `id` 会同时反映到详情里；Rust 合并时复制当时的列表，之后的改写不影响已合并的详情。
//! - **来源设置**：Python 每次调用读取全局设置；Rust 在构造时读取，变更后调用
//!   [`DoubanModule::set_sources`]。
//! - **类型异常的字段**：Python 在条目不是对象、`target`/`title` 缺失或类型不符、`msg` 不是字符串、
//!   响应是数组却按对象读取等情况下会抛 `AttributeError`/`TypeError`（`match_doubaninfo` 还会因此重试），
//!   Rust 一律按缺失或跳过处理；`MediaPerson` 字段类型不符时 Python 抛 `ValidationError`，Rust 原样保留。
//!   详情或匹配结果的 `id` 不是字符串时 Python 抛 `TypeError`，Rust 按 `str(id)` 继续。
//! - **数字判定**：`str.isdigit()` 与 `\d` 用 `char::is_numeric` 近似（Python 不把罗马数字、分数等
//!   计为数字）。
//! - **JSON 解码**：见 [`json`]（`NaN`/`Infinity` 解析为 `null`，孤立代理码元替换为 U+FFFD，
//!   不做 UTF-16/32 探测）。
//! - **简繁转换可注入**：[`DoubanModule::from_settings`] 默认 [`crate::zh::ZhconvConverter`]（同 TMDB），
//!   [`DoubanModule::new`] 默认不转换；契约回放注入 Python 实际转换结果的查表实现，见 [`crate::zh`]。
//! - **请求细节**：`test` 的请求头由 mp-http 决定（Python `requests` 默认 User-Agent）；
//!   生产装配不走代理（Python 豆瓣客户端不传代理、异步连接池不读环境代理），`test` 读取环境代理。
//! - **限流等待消息**中的秒数取决于调用时刻，契约回放把它规范化为 `<wait>`。

pub mod api;
pub mod error;
pub mod json;
pub mod limiter;
pub mod module;
pub mod plan;

pub use api::{DoubanApi, DoubanCache, DoubanConfig, Page, PersonWorkQuery, QueryValue};
pub use error::DoubanError;
pub use module::{DoubanModule, ImageTarget, Sleeper, SourceSettings};
pub use plan::SearchMedia;
