//! 刮削与 NFO（工单 #44；对应 Python `app/chain/scraping.py`、`app/domain/scraper.py`、`app/domain/artwork.py`、
//! `app/modules/themoviedb/scraper.py`、`app/modules/douban/scraper.py`、TMDB/豆瓣/Fanart 模块的
//! `metadata_nfo`/`metadata_img`/`obtain_images` 与 `app/chain/transfer/scrape.py` 的批次聚合）。
//!
//! - [`policy`]：刮削开关（系统配置 `ScrapingSwitchs`）与策略枚举。
//! - [`preferences`]：图片偏好（系统配置 `ScrapingArtwork`）：首选来源、命名、季图片位置与分辨率。
//! - [`xml`] / [`nfo`]：`minidom.toprettyxml` 逐字节一致的 NFO 生成（TMDB 电影/电视剧/季/集、豆瓣、
//!   `MediaScraperHelper` 通用 NFO 与图片清单）。
//! - [`sources`]：TMDB/豆瓣/Fanart 数据源端口、图片清单、`obtain_images` 补图与模块分派。
//! - [`layout`]：图片类型识别、文件名规范化、目标路径、季图片写到剧集根目录、别名与“同类图片已存在”。
//! - [`artwork`]：下载图片的校验与格式规范（JPEG/PNG 原样、WebP 转 PNG、安全的 SVG 保留）。
//! - [`chain`]：[`ScrapingChain`]：文件/目录刮削与整理后的元数据刮削事件处理。
//! - [`control`] / [`scope`]：同一目录树排队与停机中断；手动刮削的路径范围。
//! - [`batch`]：整理批次的刮削事件聚合（`ScrapeBatchMixin`）。
//! - [`storage`] / [`fetch`] / [`settings`]：存储、图片下载与运行配置端口及默认实现。
//!
//! 契约基准：`contracts/scraping/*.json` 由 `scripts/export_scraping_contract.py` 运行 Python 实现导出，
//! 本 crate 的测试逐项回放（链场景在临时目录的本地存储上执行，比较请求、返回值与最终目录树）。
//!
//! # 与 Python 版的有意差异
//!
//! - 只接入本地存储（`local`）。Python 的 `StorageModuleCallPolicy` 存储实例绑定与网盘存储随存储模块移植；
//!   其他存储类型的查询为空、上传失败，与没有模块处理该存储时的结果相同。
//! - WebP 转 PNG 的像素与 Pillow 一致，PNG 压缩字节不同；GIF/BMP/TIFF/ICO 只按文件头识别为不支持的格式；
//!   PNG 只检查块结构与 CRC，不解析辅助块内容；非 UTF-8 编码的 SVG 视为无效图片；极少数 Pillow 抛出
//!   `ValueError` 以外异常的畸形图片在这里统一按无效图片处理。
//! - 临时文件名格式不同（Python `NamedTemporaryFile` 的随机名），权限同为 `0o666 & ~umask`。
//! - 目录里有子项失败时继续刮削其余子项，最后返回失败；Python 在第一个失败处中止整个目录。
//! - 给出 [`ScrapeScope`] 时不跟随指向范围外的符号链接，也不写入范围外的目录；Python 不检查。
//! - 有重叠的目录树依次刮削，停机时中断；Python 只串行事件入口。
//! - 全部 I/O 为异步；事件处理用异步互斥串行（Python 用线程锁）。
//! - `NfoReader`（插件 SDK 读取 NFO）不移植；`SCRAP_FOLLOW_TMDB` 随整理链（#47）移植；批次聚合只产出事件
//!   载荷，投递与成功通知聚合的释放由 `mp-transfer-flow` 接入（#113）。

pub mod artwork;
pub mod batch;
pub mod chain;
pub mod control;
pub mod error;
pub mod fetch;
pub mod layout;
pub mod nfo;
pub mod policy;
pub mod preferences;
pub mod pyval;
pub mod scope;
pub mod settings;
pub mod sources;
pub mod storage;
pub mod xml;

pub use batch::{BatchOutcome, BatchTask, FinishedBatch, ScrapeBatches, ScrapeEventPayload};
pub use chain::{
    MetadataScrapeEvent, ScrapeDeps, ScrapeOutcome, ScrapeRecognizer, ScrapeRequest, ScrapingChain,
};
pub use control::ScrapeControl;
pub use error::PyError;
pub use fetch::{HttpImageFetcher, ImageFetcher};
pub use policy::{
    ScrapingConfig, ScrapingMetadata, ScrapingOption, ScrapingPolicy, ScrapingTarget,
};
pub use preferences::ArtworkPreferences;
pub use scope::ScrapeScope;
pub use settings::{ScrapeSettings, SettingsProvider};
pub use sources::{MetadataModules, TmdbApiSource, TmdbScraper};
pub use storage::{LocalScrapeStorage, ScrapeStorage};
