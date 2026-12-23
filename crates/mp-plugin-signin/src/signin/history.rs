//! 历史：`签到-年-月-日`、`登录-年-月-日` 记今天哪些站点执行过、哪些要重试、各自的结果；`M月D日` 是当天的逐条明细。
//!
//! 所有者现有的数据是 2.6.1 写的，只有“执行过”与“要重试”，没有结果；这样的站点按执行过算，不再签到一遍。

use jiff::civil::Date;
use jiff::{Span, ToSpan as _};
use mp_plugin::{PluginContext, PluginResult};
use serde_json::{Map, Value, json};

use super::config::{contains, key};
use super::round::Results;
use super::visit::SiteResult;

/// 保留多少天，包括今天；数据页也只看这些天。
pub(super) const DAYS: i32 = 14;

/// 做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    /// 签到
    Sign,
    /// 登录
    Login,
}

impl Action {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Sign => "签到",
            Self::Login => "登录",
        }
    }
}

/// `M月D日`。
pub(super) fn label(day: Date) -> String {
    format!("{}月{}日", day.month(), day.day())
}

/// 从今天往前的 `count` 天。
pub(super) fn days(today: Date, count: i32) -> Vec<Date> {
    let back = |days: i32| -> Span { days.days() };
    (0..count)
        .map(|days| today.saturating_sub(back(days)))
        .collect()
}

/// 一天的执行记录。
#[derive(Debug, Default)]
pub(super) struct Today {
    /// 执行过的站点。
    pub(super) executed: Vec<Value>,
    /// 要重试的站点。
    pub(super) retry: Vec<Value>,
    /// 站点标识到结果。
    pub(super) results: Map<String, Value>,
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

impl Today {
    pub(super) fn parse(saved: &Value) -> Self {
        Self {
            executed: list(&saved["do"]),
            retry: list(&saved["retry"]),
            results: saved["results"].as_object().cloned().unwrap_or_default(),
        }
    }

    pub(super) async fn load(ctx: &PluginContext, action: Action, day: &str) -> PluginResult<Self> {
        let saved = ctx.data(&format!("{}-{day}", action.name())).await?;
        Ok(Self::parse(&saved.unwrap_or_default()))
    }

    pub(super) async fn save(
        &self,
        ctx: &PluginContext,
        action: Action,
        day: &str,
    ) -> PluginResult<()> {
        let value = json!({"do": self.executed, "retry": self.retry, "results": self.results});
        ctx.save_data(&format!("{}-{day}", action.name()), &value)
            .await
    }

    /// 今天还没有执行过。
    pub(super) fn is_empty(&self) -> bool {
        self.executed.is_empty() && self.retry.is_empty() && self.results.is_empty()
    }

    /// 这个站点今天还要不要执行。
    pub(super) fn wants(&self, id: &Value) -> bool {
        let unfinished = |result: &Value| result["success"] != true && result["logged_in"] != true;
        !contains(&self.executed, id)
            || contains(&self.retry, id)
            || self.results.get(&key(id)).is_some_and(unfinished)
    }

    /// 选中站点今天的结果，没有的略去。
    pub(super) fn results_of(&self, selected: &[(Value, String)]) -> Results {
        let results = selected.iter().filter_map(|(id, name)| {
            let id = key(id);
            let result = SiteResult::from_history(name, self.results.get(&id)?);
            Some((id, result))
        });
        results.collect()
    }
}

/// 数据键是哪一天的执行记录。
fn day_of(key: &str) -> Option<Date> {
    let day = key
        .strip_prefix("签到-")
        .or_else(|| key.strip_prefix("登录-"))?;
    (day.len() == 10).then(|| day.parse().ok())?
}

/// 是不是 `M月D日` 明细。
fn is_label(key: &str) -> bool {
    let number =
        |text: &str| (1..=2).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    key.strip_suffix('日')
        .and_then(|key| key.split_once('月'))
        .is_some_and(|(month, day)| number(month) && number(day))
}

/// 清掉保留期以外的历史。明细的键没有年份，只按保留期里的月日认。
pub(super) async fn clean(ctx: &PluginContext, today: Date) -> PluginResult<()> {
    let kept = days(today, DAYS);
    let first = kept.last().copied().unwrap_or(today);
    let kept: Vec<String> = kept.into_iter().map(label).collect();
    for key in ctx.all_data().await?.keys() {
        if day_of(key).is_some_and(|day| day < first) || (is_label(key) && !kept.contains(key)) {
            ctx.delete_data(key).await?;
        }
    }
    Ok(())
}
