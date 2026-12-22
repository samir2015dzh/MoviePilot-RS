//! 工具结果的执行状态与长度上限（Python `app/agent/tools/{result,base}.py`）。

use serde_json::{Map, Value, json};

use crate::py;

/// 单个工具结果的字符上限。
pub const MAX_CHARS: usize = 64 * 1024;

const OUTCOME_KEY: &str = "moviepilot_execution_outcome";
const ERROR_KEYS: [&str; 11] = [
    "error",
    "message",
    "detail",
    "code",
    "status",
    "state",
    "success",
    "tool_name",
    "action",
    "execution_outcome",
    OUTCOME_KEY,
];
const PIPELINE_ACTIONS: [&str; 6] = ["start", "run", "pipeline", "status", "wait", "cancel"];

/// 执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 已完成
    Succeeded,
    /// 已提交，尚未完成
    Pending,
    /// 失败
    Failed,
    /// 无法确认
    Unknown,
    /// 历史回执
    Replayed,
}

impl Outcome {
    const ALL: [Self; 5] = [
        Self::Unknown,
        Self::Failed,
        Self::Pending,
        Self::Replayed,
        Self::Succeeded,
    ];

    /// 对外的取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Replayed => "replayed",
        }
    }
}

fn truthy(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).is_some_and(mp_auth::lax::py_truthy)
}

fn is(map: &Map<String, Value>, key: &str, value: bool) -> bool {
    map.get(key) == Some(&Value::Bool(value))
}

fn task(map: &Map<String, Value>) -> Outcome {
    let state = map
        .get("status")
        .or_else(|| map.get("state"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match state {
        "pending" | "queued" | "running" | "accepted" | "in_progress" | "starting" => {
            Outcome::Pending
        }
        "failed" | "error" | "cancelled" | "canceled" | "killed" => Outcome::Failed,
        "unknown" | "interrupted" => Outcome::Unknown,
        _ => match map.get("exit_code") {
            Some(Value::Number(code)) if !code.is_f64() && code.as_i64() != Some(0) => {
                Outcome::Failed
            }
            Some(Value::Bool(true)) => Outcome::Failed,
            _ => Outcome::Succeeded,
        },
    }
}

fn mapping(map: &Map<String, Value>) -> Outcome {
    let explicit = map
        .get(OUTCOME_KEY)
        .or_else(|| map.get("execution_outcome"))
        .and_then(Value::as_str);
    if let Some(found) = Outcome::ALL
        .into_iter()
        .find(|outcome| explicit == Some(outcome.as_str()))
    {
        return found;
    }
    if is(map, "isError", true) || is(map, "success", false) || is(map, "state", false) {
        return Outcome::Failed;
    }
    if truthy(map, "error")
        && map.keys().all(|key| ERROR_KEYS.contains(&key.as_str()))
        && !is(map, "success", true)
        && !is(map, "state", true)
    {
        return Outcome::Failed;
    }
    let tracked = ["task_id", "operation_id", "execution_id"]
        .iter()
        .any(|key| truthy(map, key));
    let terminal =
        truthy(map, "session_id") && map.contains_key("command") && map.contains_key("exit_code");
    if tracked || terminal {
        return task(map);
    }
    if let Some(Value::Array(tasks)) = map.get("tasks")
        && map
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| PIPELINE_ACTIONS.contains(&action))
    {
        let outcomes: Vec<Outcome> = tasks
            .iter()
            .filter_map(Value::as_object)
            .filter(|item| item.contains_key("task_id"))
            .map(task)
            .collect();
        return Outcome::ALL
            .into_iter()
            .find(|outcome| outcomes.contains(outcome))
            .unwrap_or(Outcome::Succeeded);
    }
    Outcome::Succeeded
}

/// 从结果文本提取明确的执行状态，不按自然语言猜测。
#[must_use]
pub fn inspect(result: &str) -> Outcome {
    match serde_json::from_str::<Value>(result) {
        Ok(value) => inspect_value(&value),
        Err(_) => Outcome::Succeeded,
    }
}

fn inspect_value(value: &Value) -> Outcome {
    match value {
        Value::Object(map) => mapping(map),
        Value::Array(items) => match items.as_slice() {
            [Value::Object(block)] if block.get("type").and_then(Value::as_str) == Some("text") => {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or(Outcome::Succeeded, inspect)
            }
            _ => Outcome::Succeeded,
        },
        _ => Outcome::Succeeded,
    }
}

/// 限制结果长度，超长时返回带预览的说明，保证最终文本不超过 `max_chars`。
#[must_use]
pub fn limit(result: String, tool: &str, max_chars: usize) -> String {
    let total = result.chars().count();
    if total <= max_chars {
        return result;
    }
    let outcome = inspect(&result).as_str();
    let preview = |chars: usize| {
        py::dumps_indent(&json!({
            "execution_outcome": outcome,
            "tool_result_truncated": true,
            "tool_name": tool,
            "total_chars": total,
            "returned_chars": chars,
            "content_preview": py::head(&result, chars),
            "message": format!(
                "工具返回内容超过 {max_chars} 字符，已截断为预览；请使用更精确的筛选条件、分页参数或专用查询参数继续获取。"
            ),
        }))
    };
    // 预览里的换行、引号会被转义变长，二分找出不超过上限的最长预览。
    let (mut low, mut high) = (0, max_chars.min(total));
    let mut best = preview(0);
    while low <= high {
        let middle = usize::midpoint(low, high);
        let candidate = preview(middle);
        if candidate.chars().count() <= max_chars {
            best = candidate;
            low = middle + 1;
        } else if middle == 0 {
            break;
        } else {
            high = middle - 1;
        }
    }
    best
}
