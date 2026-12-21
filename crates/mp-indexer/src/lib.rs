//! 站点索引的通用 HTML 解析（工单 #62）。
//!
//! 对齐 Python `app/modules/indexer/spider/__init__.py` 的 `SiteSpider` 与生产环境实际使用的
//! moviepilot-rust 扩展解析引擎（上游 `jxxghp/MoviePilot-Rust` 0.3.16 `src/indexer`，GPL-3.0-or-later）：
//!
//! - [`SiteSpider`]：按站点索引配置构造搜索或浏览地址（关键词、批量、IMDb、分类参数、媒体类型路径、
//!   翻页），判断能否搜索，解析已解码的列表页或 RSS（登录与权限提示页识别、无服务端页码时的本地分页、
//!   字段模板、过滤器、日期、促销与 H&R、分类与媒体类型）。
//! - [`hdwing`]：`HDWinG` 列表页促销标识补全的请求判断、载荷净化与回填。
//! - [`describe_unusable_response`]：没有拿到可解析页面时的失败说明。
//!
//! 选择器先按扩展语义编译，扩展编译不了的 jQuery 伪类（`:eq`、`:first`、`:contains` 等）按 `PyQuery`
//! 语义求值，对应生产环境里扩展返回 `None` 后由 Python 解析的那部分配置。HTTP 请求、站点限流与
//! 结果入库由索引器模块（工单 #67）负责。

mod datetime;
mod engine;
pub mod hdwing;
pub mod pyurl;
mod selector;
mod spider;

pub use spider::{
    DEFAULT_RESULT_NUM, Keyword, ParseOutcome, SiteSpider, SpiderError, SpiderRequest,
    describe_unusable_response,
};
