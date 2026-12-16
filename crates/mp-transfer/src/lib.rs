//! 整理状态机一：准入与规划（工单 #46；对应 Python `app/application/transfer/{models,checkpoint,execution,recovery}.py`
//! 的规划与恢复部分、`app/db/adapters/transfer/{admission,execution}.py` 的准入/规划/恢复操作、
//! `app/chain/transfer/{queue,execution}.py` 的准入、租约、规划检查点与启动回放，以及
//! `FileManagerModule.plan_transfer`、`TransHandler.plan_transfer`）。
//!
//! 持久化建立在 `mp-history` 的 `transferpending`/`transferexecutionstep` 单条 SQL 原语之上；本 crate
//! 补充其尚未提供的写入（规划检查点、规划失败、注销未开始任务、入队失败、未记账异常隔离与复核步骤、
//! 重新规划改写、人工身份授权），SQL 与 Python 适配器逐条对应，见各模块说明。
//!
//! 模块：
//!
//! - [`model`]、[`codec`]、[`classification`]：规划输入、计划项、旧 provider 引用与调用快照、计划检查点的
//!   `from_payload` 校验（顺序与错误文字同 Python）、规范 JSON 与指纹，检查点分类快照（v1 兼容、v2/v3 严格）。
//! - [`task`]、[`tokens`]、[`error`]：整理任务与宿主恢复状态、任务标识与租约令牌、错误类型。
//! - [`admission`]：持久准入（唯一约束决定并发赢家、幂等回读、冲突、旧类型别名、显式重做替换）、
//!   认领、续租、释放、检查点推进与规划失败，全部以租约令牌与到期时间做 CAS。
//! - [`lease`]：进程内租约镜像（单调时钟本地期限、续期、陈旧 worker 围栏）与整理链的准入入口
//!   [`lease::TransferLeases::admit_task`]、自动发现的去重判定 [`lease::TransferLeases::pending_task_for`]。
//! - [`planner`]、[`snapshot`]：规划输入冻结、宿主规划（目录配置与目标路径解析、命名模板、特典跳过、
//!   只读叶子枚举、有效分类）、规划检查点与拒绝检查点、从冻结快照恢复元数据与媒体信息。
//! - [`execution`]、[`recovery`]、[`replan`]：执行快照的只读投影、AI 接管判定与人工身份授权、
//!   识别修正后的重新规划（归档原证据、改写规划输入、回到可认领的 `retry_wait`）。
//! - [`replay`]：启动回放（按并发度批量认领、执行快照探测、源文件 `stat`、planned/accepted/旧入口三种
//!   回放、队列拒绝与旧入口未入队的释放）与恢复调度（15 秒轮询、30 秒续租、关闭时释放全部租约）。
//!
//! 契约基准 `contracts/transfer/*.json` 由 `scripts/export_transfer_planning_contract.py` 在一次性
//! PostgreSQL 与临时目录树上运行 Python 导出，本 crate 测试逐例、逐步回放；另有租约 CAS 并发与
//! “规划中途被杀 → 重启”的恢复测试。
//!
//! # 与 Python 版的有意差异
//!
//! - 元数据 `to_dict` 的 `_explicit_episodes`：Python 按 `vars(self)` 投影，只在属性被赋值过时带该键
//!   （值可能为 `null`）；Rust `MetaInfo` 不记录“是否赋值过”，只在非空时输出。冻结快照恢复后语义相同。
//! - 检查点与规划输入中的标量按字段类型严格读取，类型不符即拒绝（pydantic/`dataclass` 宽松转换的
//!   个别边界不复现），错误文字同 Python 的显式校验；pydantic 自身生成的校验消息不逐字复现。
//! - 元数据 `media_source` 的插件动态来源经 `mp-classify` 解析；插件 provider 与 `provider_pending`
//!   扩展点尚未移植，规划不生成 provider 步骤，含 provider 引用的检查点仍可校验与恢复。
//! - 只接入本地源存储（[`planner::LocalSources`]）：其他存储的目录规划按“不支持的存储”拒绝，与
//!   Python 没有对应存储模块时的结果相同；调用方可实现 [`planner::SourceStorages`] 接入其他存储。
//! - 重新规划对冻结计划只接纳“唯一内部 `reject` 步骤 + 零步骤拒绝计划”，其他形态直接拒绝（与 Python
//!   结果相同，但不进入执行器的步骤校验）。
//! - 恢复时缺少元数据或媒体信息快照返回运行时错误（Python 抛 `AttributeError`/`KeyError` 后同样记为失败）。
//! - 请求参数 `options` 中的布尔值按 Python 真值规则读取。
//!
//! # 留待后续工单
//!
//! - #47：`do_transfer` 上游编排（候选收集、历史门禁、下载历史元数据与识别）、执行步骤的准备/尝试/提交、
//!   覆盖模式与文件操作、结算、`request_retry`、人工复核、损坏任务的租约内清理（`discard_corrupt_task`）、
//!   [`replay::ReplaySink`] 的队列与旧入口实现、由 `MetaInfo`/`MediaInfo` 提取历史写入事实。
//! - #48：AI 队列服务、通知与 Outbox 投递（接管校验调用 [`recovery::TransferRecoveryRepository`]）。
//! - #49：目录监控（准入调用 [`lease::TransferLeases::admit_task`] 与 `pending_task_for`）。

pub mod admission;
pub mod classification;
pub mod codec;
pub mod error;
pub mod execution;
pub mod lease;
pub mod model;
pub mod planner;
pub mod recovery;
pub mod replan;
pub mod replay;
pub mod snapshot;
pub mod task;
pub mod tokens;
