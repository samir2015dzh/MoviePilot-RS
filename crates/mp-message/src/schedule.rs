//! 通知发送时段（系统配置 `NotificationSendTime`，Python `MessageQueueManager` 的时段判断）。

use jiff::civil::Time;
use mp_media::text::{invalid_int_message, parse_py_int, py_str, truthy};
use serde_json::Value;

/// 允许发送的时段，每段为 `(开始分钟, 结束分钟)`；没有时段表示随时可发。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedule(Vec<(i64, i64)>);

/// `HH:MM` 或 `HH:MM:SS`，只取时与分；段数不足时为 `None`。
fn minutes(text: &str) -> Result<Option<i64>, String> {
    let parts: Vec<&str> = text.split(':').collect();
    let [hour, minute, ..] = parts.as_slice() else {
        return Ok(None);
    };
    let number = |text: &str| parse_py_int(text).ok_or_else(|| invalid_int_message(text));
    let total = number(hour)?
        .checked_mul(60)
        .and_then(|hours| hours.checked_add(number(minute).ok()?));
    number(minute)?;
    total.map(Some).ok_or_else(|| "数值过大".to_owned())
}

fn period(value: &Value) -> Result<Option<(i64, i64)>, String> {
    let fields = value.as_object().ok_or("时段必须是对象")?;
    let (Some(start), Some(end)) = (
        fields.get("start").filter(|v| truthy(Some(v))),
        fields.get("end").filter(|v| truthy(Some(v))),
    ) else {
        return Ok(None);
    };
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or("时间必须是文本".to_owned())
    };
    let (start, end) = (text(start)?, text(end)?);
    let Some(start) = minutes(&start)? else {
        return Ok(None);
    };
    Ok(minutes(&end)?.map(|end| (start, end)))
}

impl Schedule {
    /// `_parse_schedule`：单个对象视为只有一段；格式不对的时段记录后跳过。
    #[must_use]
    pub fn parse(config: &Value) -> Self {
        if !truthy(Some(config)) {
            return Self::default();
        }
        let periods = match config {
            Value::Array(items) => items.as_slice(),
            other => std::slice::from_ref(other),
        };
        let mut out = Vec::new();
        for item in periods.iter().filter(|item| truthy(Some(item))) {
            match period(item) {
                Ok(Some(period)) => out.push(period),
                Ok(None) => {}
                Err(error) => tracing::error!(
                    "解析时间周期时出现错误：{}. 错误：{error}. 跳过此周期。",
                    py_str(item)
                ),
            }
        }
        Self(out)
    }

    /// `_is_in_scheduled_time`：两端都包含；开始晚于结束表示跨过午夜。
    #[must_use]
    pub fn allows(&self, now: Time) -> bool {
        let now = i64::from(now.hour()) * 60 + i64::from(now.minute());
        self.0.is_empty()
            || self.0.iter().any(|&(start, end)| {
                if start <= end {
                    (start..=end).contains(&now)
                } else {
                    now >= start || now <= end
                }
            })
    }

    /// 解析得到的时段（分钟）。
    #[must_use]
    pub fn periods(&self) -> &[(i64, i64)] {
        &self.0
    }
}
