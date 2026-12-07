//! 仪表盘数据模型（Python `app/schemas/dashboard.py` 的 `ScheduleInfo`、`ScheduleProgress`）。
//!
//! 字段顺序与 pydantic `model_dump()` 一致，供 #28 的 `/api/v1/dashboard/schedule*` 端点直接序列化。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 后台服务执行进度（Python `ScheduleProgress`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleProgress {
    /// 任务 ID。
    pub id: Option<String>,
    /// 名称。
    pub name: Option<String>,
    /// 提供者。
    pub provider: Option<String>,
    /// 执行组：`agent` 或 `default`。
    pub execution_group: String,
    /// 是否正在执行。
    pub enable: Option<bool>,
    /// 完成百分比（0–100）。
    pub value: Option<f64>,
    /// 进度文本。
    pub text: Option<String>,
    /// `waiting`、`running`、`success`、`failed`。
    pub status: Option<String>,
    /// 最近一次是否成功。
    pub success: Option<bool>,
    /// 最近一次开始时间。
    pub started_at: Option<String>,
    /// 最近一次结束时间。
    pub finished_at: Option<String>,
    /// 最近一次错误。
    pub error: Option<String>,
    /// 扩展数据。
    pub data: Option<Map<String, Value>>,
}

/// 仪表盘后台服务信息（Python `ScheduleInfo`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    /// 任务 ID。
    pub id: Option<String>,
    /// 名称。
    pub name: Option<String>,
    /// 提供者。
    pub provider: Option<String>,
    /// 执行组。
    pub execution_group: String,
    /// 状态文本：`正在运行`、`等待`、`等待交互结束`。
    pub status: Option<String>,
    /// 下次执行时间差文本。
    pub next_run: Option<String>,
    /// 完成百分比。
    pub progress: Option<f64>,
    /// 进度文本。
    pub progress_text: Option<String>,
    /// 是否正在更新进度。
    pub progress_enable: Option<bool>,
    /// 进度详情。
    pub progress_detail: Option<ScheduleProgress>,
}

impl Default for ScheduleProgress {
    /// pydantic 默认值：执行组 `default`、未执行、进度 0、扩展数据为空对象。
    fn default() -> Self {
        Self {
            id: None,
            name: None,
            provider: None,
            execution_group: "default".into(),
            enable: Some(false),
            value: Some(0.0),
            text: None,
            status: None,
            success: None,
            started_at: None,
            finished_at: None,
            error: None,
            data: Some(Map::new()),
        }
    }
}

impl Default for ScheduleInfo {
    /// pydantic 默认值：执行组 `default`、进度 0、未在更新进度。
    fn default() -> Self {
        Self {
            id: None,
            name: None,
            provider: None,
            execution_group: "default".into(),
            status: None,
            next_run: None,
            progress: Some(0.0),
            progress_text: None,
            progress_enable: Some(false),
            progress_detail: None,
        }
    }
}
