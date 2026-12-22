//! `/sites` 与 `/subscribes` 共用的列表交互：分页、等待输入与列表刷新（Python `SiteInteractionHandler`、
//! `SubscribeInteractionHandler` 相同的部分）。

use std::sync::Arc;

use mp_message::Message;
use mp_runtime::clock::Clock;
use mp_runtime::event::BoxFuture;
use serde_json::json;

use crate::context::{ChatChannel, Context};
use crate::gateway::{Gateway, update_or_post};
use crate::store::{Session, SessionStore};
use crate::view::{Page, button, markdown_table};

const BUTTON_PAGE_SIZE: usize = 6;
const TEXT_PAGE_SIZE: usize = 10;

/// 列表会话的状态。
#[derive(Debug, Default)]
pub struct ListState {
    page: usize,
    /// 正在等待哪种操作的输入。
    awaiting: Option<&'static str>,
}

/// 列表里的一行：表格单元格与没有 Markdown 时的文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// 表格单元格。
    pub cells: Vec<String>,
    /// 纯文本。
    pub line: String,
}

/// 固定文案与可用操作。
#[derive(Debug)]
pub struct Spec {
    /// 回调前缀，也是命令名。
    pub prefix: &'static str,
    /// 列表标题。
    pub title: &'static str,
    /// 列表项名称：站点、订阅。
    pub item: &'static str,
    /// 表头。
    pub headers: &'static [&'static str],
    /// 操作按钮：文字与动作。
    pub buttons: &'static [&'static [(&'static str, &'static str)]],
    /// 需要用户再输入内容的动作。
    pub inputs: &'static [&'static str],
    /// 只重新显示列表的文字。
    pub reload_words: &'static [&'static str],
    /// 立即执行的动作：回调名、对应的文字。
    pub actions: &'static [(&'static str, &'static [&'static str])],
}

/// 一种列表的内容与操作。
pub trait ListSource: Send + Sync {
    /// 固定文案。
    fn spec(&self) -> &'static Spec;
    /// 当前全部内容。
    fn rows(&self) -> BoxFuture<'_, Result<Vec<Row>, String>>;
    /// 等待输入时的说明与操作提示；没有等待输入时说明为空。
    fn hints(&self, awaiting: Option<&str>) -> (&'static str, &'static str);
    /// 从一句话里识别操作与内容，例如“启用 1 2”。
    fn parse<'a>(&self, text: &'a str) -> Option<(&'static str, &'a str)>;
    /// 执行需要输入的操作，返回结果说明。
    fn run<'a>(
        &'a self,
        context: &'a Context,
        action: &'static str,
        input: &'a str,
    ) -> BoxFuture<'a, Result<String, String>>;
    /// 执行不需要输入的动作。
    fn act<'a>(
        &'a self,
        context: &'a Context,
        action: &'static str,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// 列表交互。
pub struct ListInteraction {
    gateway: Arc<dyn Gateway>,
    source: Box<dyn ListSource>,
    store: SessionStore<ListState>,
}

impl std::fmt::Debug for ListInteraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListInteraction").finish_non_exhaustive()
    }
}

/// 下一步。
enum Step {
    Render,
    Act(&'static str),
    Run(&'static str, String),
}

impl ListInteraction {
    /// 创建。
    #[must_use]
    pub fn new(
        gateway: Arc<dyn Gateway>,
        source: Box<dyn ListSource>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            gateway,
            source,
            store: SessionStore::new(clock),
        }
    }

    /// 会话表。
    #[must_use]
    pub fn store(&self) -> &SessionStore<ListState> {
        &self.store
    }

    /// 用户的会话正在等待哪种操作的输入。
    pub async fn awaiting(&self, context: &Context) -> Option<&'static str> {
        self.store.current(context)?.state.lock().await.awaiting
    }

    /// 是否是本列表的按钮回调。
    #[must_use]
    pub fn matches(&self, data: &str) -> bool {
        let prefix = self.source.spec().prefix;
        data.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(':'))
    }

    /// 命令入口（`remote_list`）：带参数时直接执行，否则显示列表。
    ///
    /// # Errors
    ///
    /// 读取或执行失败。
    pub async fn open(&self, context: &Context, args: &str) -> Result<(), String> {
        let session = self.store.create(context, ListState::default());
        if args.is_empty() {
            self.render(context, &session).await
        } else {
            self.text(context, args).await.map(|_| ())
        }
    }

    /// 按钮回调；不是本列表的回调时返回 `false`。
    ///
    /// # Errors
    ///
    /// 读取或执行失败。
    pub async fn callback(&self, context: &Context, data: &str) -> Result<bool, String> {
        let spec = self.source.spec();
        let mut parts = data.split(':');
        let (Some(prefix), Some(id), Some(action)) = (parts.next(), parts.next(), parts.next())
        else {
            return Ok(false);
        };
        if prefix != spec.prefix {
            return Ok(false);
        }
        let Some(session) = self.store.find(id, context) else {
            let title = format!("{}交互已失效，请重新发送 /{}", spec.item, spec.prefix);
            self.gateway.post(context.message(title)).await;
            return Ok(true);
        };
        if action == "close" {
            self.store.remove(&session);
            let message = Message {
                text: Some(format!("{}交互已结束", spec.item)),
                ..context.reply(spec.title)
            };
            update_or_post(self.gateway.as_ref(), context, message).await;
            return Ok(true);
        }
        let step = {
            let mut state = session.state.lock().await;
            if let Some(input) = spec.inputs.iter().find(|input| **input == action) {
                state.awaiting = Some(input);
                Step::Render
            } else {
                match action {
                    "page-prev" => state.page = state.page.saturating_sub(1),
                    "page-next" => state.page += 1,
                    _ => {}
                }
                let known = spec.actions.iter().find(|(name, _)| *name == action);
                if known.is_some()
                    || matches!(
                        action,
                        "page-prev" | "page-next" | "refresh" | "refresh-list"
                    )
                {
                    state.awaiting = None;
                }
                known.map_or(Step::Render, |(name, _)| Step::Act(name))
            }
        };
        self.step(context, &session, step).await?;
        Ok(true)
    }

    /// 文本输入；用户没有本列表的会话时返回 `false`。
    ///
    /// # Errors
    ///
    /// 读取或执行失败。
    pub async fn text(&self, context: &Context, text: &str) -> Result<bool, String> {
        let spec = self.source.spec();
        let Some(session) = self.store.current(context) else {
            return Ok(false);
        };
        // 文本不是对某条消息的操作，结果另发新消息。
        let context = &context.detached();
        let text = mp_notify::py::strip(text);
        let word = text.to_lowercase();
        let word = word.as_str();
        if matches!(word, "退出" | "关闭" | "q" | "quit" | "exit") {
            self.store.remove(&session);
            let title = format!("{}交互已结束", spec.item);
            self.gateway.post(context.reply(title)).await;
            return Ok(true);
        }
        let step = {
            let mut state = session.state.lock().await;
            let action = spec.actions.iter().find(|(_, words)| words.contains(&word));
            if matches!(word, "取消" | "cancel" | "返回" | "back")
                || spec.reload_words.contains(&word)
            {
                state.awaiting = None;
                Some(Step::Render)
            } else if let Some((name, _)) = action {
                state.awaiting = None;
                Some(Step::Act(name))
            } else if matches!(word, "p" | "prev" | "上一页") {
                state.awaiting = None;
                state.page = state.page.saturating_sub(1);
                Some(Step::Render)
            } else if matches!(word, "n" | "next" | "下一页") {
                state.awaiting = None;
                state.page += 1;
                Some(Step::Render)
            } else if let Some(input) = state.awaiting.take() {
                Some(Step::Run(input, text.to_owned()))
            } else {
                self.source
                    .parse(text)
                    .map(|(action, input)| Step::Run(action, input.to_owned()))
            }
        };
        if let Some(step) = step {
            self.step(context, &session, step).await?;
        } else {
            let (_, hint) = self.source.hints(None);
            self.gateway.post(context.message(hint)).await;
        }
        Ok(true)
    }

    /// 执行操作后重新显示列表；执行期间不占用会话，用户仍可翻页或退出。
    async fn step(
        &self,
        context: &Context,
        session: &Session<ListState>,
        step: Step,
    ) -> Result<(), String> {
        match step {
            Step::Render => {}
            Step::Act(action) => self.source.act(context, action).await?,
            Step::Run(action, input) => {
                let result = self.source.run(context, action, &input).await?;
                self.gateway.post(context.message(result)).await;
            }
        }
        self.render(context, session).await
    }

    async fn render(&self, context: &Context, session: &Session<ListState>) -> Result<(), String> {
        let spec = self.source.spec();
        let rows = self.source.rows().await?;
        let buttons = context.buttons();
        let size = if buttons {
            BUTTON_PAGE_SIZE
        } else {
            TEXT_PAGE_SIZE
        };
        let (page, awaiting) = {
            let mut state = session.state.lock().await;
            let page = Page::new(rows.len(), state.page, size);
            state.page = page.index;
            (page, state.awaiting)
        };
        let text = if rows.is_empty() {
            format!("当前没有任何{}。\n\n输入 `退出` 结束交互。", spec.item)
        } else {
            let shown = page.slice(&rows);
            let body = if context.channel.is_some_and(ChatChannel::markdown) {
                let cells: Vec<Vec<String>> = shown.iter().map(|row| row.cells.clone()).collect();
                markdown_table(spec.headers, &cells)
            } else {
                let lines: Vec<&str> = shown.iter().map(|row| row.line.as_str()).collect();
                lines.join("\n")
            };
            let (prompt, hint) = self.source.hints(awaiting);
            let count = format!(
                "第 {}/{} 页，共 {} 个{}",
                page.index + 1,
                page.total,
                rows.len(),
                spec.item
            );
            let parts: Vec<&str> = [body.as_str(), &count, prompt, hint]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            parts.join("\n\n")
        };
        let prefix = format!("{}:{}", spec.prefix, session.id);
        let buttons = buttons.then(|| {
            let mut all = page.navigation(&prefix);
            all.extend(spec.buttons.iter().map(|row| {
                row.iter()
                    .map(|(text, action)| button(*text, format!("{prefix}:{action}")))
                    .collect()
            }));
            json!(all)
        });
        let message = Message {
            text: Some(text),
            buttons,
            ..context.reply(spec.title)
        };
        update_or_post(self.gateway.as_ref(), context, message).await;
        Ok(())
    }
}
