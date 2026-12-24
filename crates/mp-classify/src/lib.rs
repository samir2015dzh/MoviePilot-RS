//! 二级分类策略引擎（工单 #43；对应 Python `app/domain/classification`、`app/application/classification`、
//! `app/schemas/category.py`、`app/db/adapters/classification.py` 与启动组合根中的分类部分）。
//!
//! - [`schema`] / [`model`]：策略、规则、条件树、事实与结果的 pydantic 结构校验（错误的 `loc`/`msg`/`type`
//!   与 pydantic v2 一致）和 `model_dump(mode="json")` 形式的类型。
//! - [`vocabulary`]：词表、标准字段目录、退役字段与内置默认策略（数据取自契约导出的 Python 常量）。
//! - [`validation`]：发布前的领域校验（字段与运算符、分类与目标、兜底、别名、重叠规则警告）。
//! - [`facts`] / [`evaluator`]：从媒体信息构造分类事实，按规则求值给出推荐、生效分类与标签（可带追踪）。
//! - [`enrichment`]：缺失标准事实的跨来源补充（provider 过滤、响应校验、超时、并发与 TTL 缓存），
//!   以及 TMDB 模块的补充 provider [`enrichment::TmdbEnrichmentProvider`]。
//! - [`execution`]：完整识别结果的分类收口（[`execution::ClassificationExecution`]，经
//!   `mp_recognize::MediaFinalizer` 注入识别链），写回 `classification`、`category` 等快照字段；
//!   无活动策略时按旧版 `category.yaml` 算法兼容回退。
//! - [`legacy`]：旧版 `category.yaml` 的读取、迁移与只读投影。
//! - [`reference`] / [`store`] / [`runtime`]：目录配置的稳定 ID 引用校验、系统配置
//!   `MediaClassificationPolicy` 状态包的事务化比较并替换（`FOR UPDATE`）、启动组合、发布、
//!   有界历史（10 个版本）与回滚。
//! - [`analysis`]：策略预览与基于近期下载/整理历史的影响分析。
//! - [`pyval`]：JSON 值上的 Python 比较、`str()` 与 `json.dumps(sort_keys=True)` 语义。
//!
//! 契约基准：`contracts/classification/*.json` 由 `scripts/export_classification_contract.py` 运行 Python
//! 实现导出：本 crate 的测试回放结构校验、领域校验、求值、迁移、执行/补充与注入分类执行后的识别链，
//! `mp-api` 回放 `/api/v1/media/classification/*` 与 `/media/category*` 接口。
//!
//! # 与 Python 版的有意差异
//!
//! - 旧版 `category.yaml` 用 yaml-rust2 的事件接口按 YAML 1.2 核心 schema 解析（Python 用 ruamel safe
//!   加载器）：常见写法结果相同，语法错误的诊断文字不同（诊断码与路径相同）。
//! - 旧配置迁移生成的草稿连策略结构校验都通不过时（迁移诊断之外的意外情形），记为
//!   `legacy_category_yaml_invalid` 诊断并停用自动分类；Python 在启动组合时直接抛出 `ValidationError`。
//! - 预览载荷的 `schemas.MediaInfo` 转换只覆盖分类相关字段（来源规范化、`adult` 缺省 `false`、
//!   `runtime` 宽松整数），其余字段原样使用。
//! - 发布与回滚在进程内用异步互斥串行（Python 用线程锁）；跨进程的并发写入仍由数据库事务中的
//!   `FOR UPDATE` 与 revision 比较保证。
//! - 事实补充 provider 目前只有 TMDB（插件 provider 随插件系统移植）；TMDB provider 复用识别链的异步
//!   TMDB 客户端与响应缓存（Python 走同步客户端，库默认请求头不同）。
//! - 官方版策略里的音乐部分读取时略去、发布时并回（[`music`]）；`media.title` 可用，`media.keywords` 只登记
//!   （识别链不取关键词），用到它的规则不会命中。
//! - `MediaChain` 的补图与 `supplement_media_info` 不在本工单范围，识别链只在完整识别结果上收口分类。

pub mod analysis;
pub mod enrichment;
pub mod evaluator;
pub mod execution;
pub mod facts;
pub mod legacy;
pub mod model;
pub mod music;
pub mod pyval;
pub mod reference;
pub mod runtime;
pub mod schema;
pub mod store;
pub mod validation;
pub mod vocabulary;
