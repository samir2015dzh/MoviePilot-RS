//! `/subscribes`：查看、搜索、删除与刷新订阅（Python `app/application/messaging/subscribe.py`）。

use std::sync::{Arc, LazyLock};

use mp_notify::py;
use mp_runtime::event::BoxFuture;
use regex::Regex;

use crate::context::Context;
use crate::gateway::Gateway;
use crate::list::{ListSource, Row, Spec};
use crate::site::{matched, summary};
use crate::view::numbers;

/// 一条订阅。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscribeItem {
    /// 编号。
    pub id: i64,
    /// 名称。
    pub name: String,
    /// 类型：电影、电视剧。
    pub kind: String,
    /// 年份。
    pub year: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 总集数。
    pub total_episode: Option<i64>,
    /// 缺失集数。
    pub lack_episode: Option<i64>,
    /// 状态代码。
    pub state: Option<String>,
}

impl SubscribeItem {
    /// 季与进度。
    fn progress(&self) -> String {
        if self.kind == "电影" {
            return "电影".into();
        }
        let season = self.season.unwrap_or(1);
        match self.total_episode.filter(|total| *total != 0) {
            Some(total) => {
                let done = (total - self.lack_episode.unwrap_or(total)).max(0);
                format!("第{season}季 [{done}/{total}]")
            }
            None => format!("第{season}季"),
        }
    }

    fn state(&self) -> &str {
        match self.state.as_deref().unwrap_or_default() {
            "N" => "新建",
            "R" => "订阅中",
            "P" => "待定",
            "S" => "暂停",
            "" => "-",
            other => other,
        }
    }
}

/// 订阅数据与操作。
pub trait SubscribeActions: Send + Sync {
    /// 全部订阅。
    fn list(&self) -> BoxFuture<'_, Result<Vec<SubscribeItem>, String>>;
    /// 订阅名称；不存在时为 `None`。
    fn name(&self, id: i64) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// 删除；不存在时返回 `false`。
    fn delete<'a>(&'a self, context: &'a Context, id: i64) -> BoxFuture<'a, Result<bool, String>>;
    /// 手动搜索一个或全部订阅，搜索结束后返回。
    fn search(&self, id: Option<i64>) -> BoxFuture<'_, Result<(), String>>;
    /// 刷新订阅。
    fn refresh(&self) -> BoxFuture<'_, Result<(), String>>;
    /// 刷新元数据。
    fn check(&self) -> BoxFuture<'_, Result<(), String>>;
}

/// `/subscribes` 的列表内容。
pub struct Subscribes {
    /// 订阅操作。
    pub actions: Arc<dyn SubscribeActions>,
    /// 消息出口，用于执行前的提示。
    pub gateway: Arc<dyn Gateway>,
}

impl std::fmt::Debug for Subscribes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscribes").finish_non_exhaustive()
    }
}

static SPEC: Spec = Spec {
    prefix: "subscribes",
    title: "订阅管理",
    item: "订阅",
    headers: &["ID", "名称", "类型", "年份", "季/进度", "状态"],
    buttons: &[
        &[
            ("搜索订阅", "search"),
            ("删除订阅", "delete"),
            ("刷新订阅", "refresh"),
        ],
        &[
            ("刷新元数据", "metadata"),
            ("刷新列表", "refresh-list"),
            ("关闭", "close"),
        ],
    ],
    inputs: &["search", "delete"],
    reload_words: &["刷新列表", "列表", "list"],
    actions: &[
        ("refresh", &["刷新", "refresh"]),
        ("metadata", &["元数据", "刷新元数据", "metadata"]),
    ],
};

static SEARCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:搜索|search)\s+(.+)$").expect("固定的正则表达式"));
static DELETE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:删除|delete)\s+(.+)$").expect("固定的正则表达式"));

impl Subscribes {
    async fn search(&self, context: &Context, input: &str) -> Result<String, String> {
        let input = py::strip(input);
        if input.is_empty() || matches!(input.to_lowercase().as_str(), "all" | "全部" | "所有")
        {
            self.gateway
                .post(context.message("开始搜索所有订阅..."))
                .await;
            self.actions.search(None).await?;
            return Ok("所有订阅搜索完成".into());
        }
        let ids = numbers(input);
        if ids.is_empty() {
            return Ok("请输入订阅 ID，多个 ID 用空格分隔，或输入 all".into());
        }
        let (mut searched, mut missing) = (Vec::new(), Vec::new());
        for id in ids {
            let Some(name) = self.actions.name(id).await? else {
                missing.push(id.to_string());
                continue;
            };
            let title = format!("开始搜索订阅【{name}】...");
            self.gateway.post(context.message(title)).await;
            self.actions.search(Some(id)).await?;
            searched.push(name);
        }
        let verb = format!("已完成 {} 个订阅搜索", searched.len());
        Ok(summary(&searched, &missing, &verb, "订阅"))
    }

    async fn delete(&self, context: &Context, input: &str) -> Result<String, String> {
        let ids = numbers(input);
        if ids.is_empty() {
            return Ok("请输入至少一个有效的订阅 ID".into());
        }
        let (mut deleted, mut missing) = (Vec::new(), Vec::new());
        for id in ids {
            match self.actions.name(id).await? {
                Some(name) if self.actions.delete(context, id).await? => deleted.push(name),
                _ => missing.push(id.to_string()),
            }
        }
        let verb = format!("已删除 {} 个订阅", deleted.len());
        Ok(summary(&deleted, &missing, &verb, "订阅"))
    }
}

impl ListSource for Subscribes {
    fn spec(&self) -> &'static Spec {
        &SPEC
    }

    fn rows(&self) -> BoxFuture<'_, Result<Vec<Row>, String>> {
        Box::pin(async {
            let items = self.actions.list().await?;
            Ok(items
                .into_iter()
                .map(|item| {
                    let (progress, state) = (item.progress(), item.state().to_owned());
                    let year = item.year.filter(|year| !year.is_empty());
                    let year = year.unwrap_or_else(|| "-".into());
                    Row {
                        line: format!(
                            "{}. {}（{year}） | {} | {progress} | 状态：{state}",
                            item.id, item.name, item.kind
                        ),
                        cells: vec![
                            item.id.to_string(),
                            item.name,
                            item.kind,
                            year,
                            progress,
                            state,
                        ],
                    }
                })
                .collect())
        })
    }

    fn hints(&self, awaiting: Option<&str>) -> (&'static str, &'static str) {
        match awaiting {
            Some("search") => (
                "当前操作：搜索订阅，请输入订阅 ID，多个 ID 用空格分隔，或输入 all 搜索全部。",
                "输入订阅 ID 或 all；输入 `取消` 返回列表，输入 `退出` 结束交互。",
            ),
            Some("delete") => (
                "当前操作：删除订阅，请输入订阅 ID，多个 ID 用空格分隔。",
                "输入一个或多个订阅 ID；输入 `取消` 返回列表，输入 `退出` 结束交互。",
            ),
            _ => (
                "",
                "可输入：`搜索 <id...|all>`、`删除 <id...>`、`刷新`、`刷新元数据`、`n`、`p`、`退出`。",
            ),
        }
    }

    fn parse<'a>(&self, text: &'a str) -> Option<(&'static str, &'a str)> {
        matched(text, &[("search", &SEARCH), ("delete", &DELETE)])
    }

    fn run<'a>(
        &'a self,
        context: &'a Context,
        action: &'static str,
        input: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            match action {
                "search" => self.search(context, input).await,
                _ => self.delete(context, input).await,
            }
        })
    }

    fn act<'a>(
        &'a self,
        context: &'a Context,
        action: &'static str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if action == "refresh" {
                self.gateway.post(context.message("开始刷新订阅...")).await;
                self.actions.refresh().await?;
                self.gateway.post(context.message("订阅刷新执行完成")).await;
            } else {
                self.gateway
                    .post(context.message("开始刷新订阅元数据..."))
                    .await;
                self.actions.check().await?;
                self.gateway
                    .post(context.message("订阅元数据刷新完成"))
                    .await;
            }
            Ok(())
        })
    }
}
