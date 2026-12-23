//! 给网页与接口看的插件信息：列表、表单、数据页、仪表盘与运行能力，形状同 Python。

use serde_json::{Map, Value, json};
use tracing::error;

use crate::manifest::{Api, Asset, Manifest};
use crate::plugin::{ApiReply, ApiRequest, PluginError};
use crate::runtime::{PluginRuntime, Running, Status};
use crate::scope::plugin_span;
use crate::store::InstanceRow;

/// 界面渲染方式：内置插件都用组件树描述页面，没有自带的前端组件。
const RENDER_MODE: &str = "vuetify";

/// 视图不可用。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    /// 插件没有加载。
    #[error("插件 {0} 不存在或未加载")]
    NotLoaded(String),
    /// 插件返回错误。
    #[error("{0}")]
    Failed(String),
}

/// 列表里的一张插件卡片。
#[derive(Debug, Clone)]
pub struct Card {
    /// 标识。
    pub id: String,
    /// 是否已安装。
    pub installed: bool,
    fields: Map<String, Value>,
}

impl Card {
    /// 接口返回的对象。
    #[must_use]
    pub fn into_value(self) -> Value {
        Value::Object(self.fields)
    }

    fn text(&self, key: &str) -> String {
        let text = self.fields.get(key).and_then(Value::as_str);
        normalize(text.unwrap_or_default())
    }

    /// 与查询文字的匹配程度，0 为不匹配（Python `search_plugin_candidates`）。
    fn score(&self, query: &str) -> u8 {
        let id = normalize(&self.id);
        let name = self.text("plugin_name");
        let desc = self.text("plugin_desc");
        let author = self.text("plugin_author");
        let words = query.replace('-', " ");
        let words: Vec<&str> = words.split_whitespace().collect();
        let all_in = |text: &str| !words.is_empty() && words.iter().all(|word| text.contains(word));
        if query == id {
            100
        } else if query == name {
            95
        } else if id.starts_with(query) {
            85
        } else if name.starts_with(query) {
            80
        } else if id.contains(query) {
            75
        } else if name.contains(query) {
            70
        } else if all_in(&name) {
            68
        } else if all_in(&id) {
            66
        } else if desc.contains(query) {
            45
        } else if author.contains(query) {
            40
        } else if all_in(&[id, name, desc, author].join("\n")) {
            35
        } else {
            0
        }
    }
}

fn normalize(text: &str) -> String {
    text.trim().to_lowercase()
}

/// 按匹配程度筛选并排序；查询为空白时没有结果。
#[must_use]
pub fn search(cards: Vec<Card>, query: &str) -> Vec<Card> {
    let query = normalize(query);
    if query.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(u8, Card)> = cards
        .into_iter()
        .map(|card| (card.score(&query), card))
        .filter(|(score, _)| *score > 0)
        .collect();
    // 完全匹配的分数最高，不必另外比较。
    found.sort_by_key(|(score, card)| (std::cmp::Reverse(*score), !card.installed));
    found.into_iter().map(|(_, card)| card).collect()
}

/// 卡片的可变部分。
struct CardState<'a> {
    id: &'a str,
    row: Option<&'a InstanceRow>,
    installed: bool,
    state: bool,
    status: Option<Status>,
    log_level: Option<&'static str>,
}

/// Python `Plugin` 模型的全部字段；`manifest` 为空表示没有内置的插件，只有标识。
fn card(manifest: Option<&Manifest>, state: &CardState<'_>) -> Map<String, Value> {
    let row = state.row;
    let source = row.filter(|row| row.is_clone()).map(|row| &row.source_id);
    let text = |own: Option<&String>, fallback: Option<&str>| {
        own.filter(|text| !text.is_empty())
            .map(String::as_str)
            .or(fallback)
            .map(str::to_owned)
    };
    let name = manifest.map_or(state.id, |manifest| manifest.name);
    let value = json!({
        "id": state.id,
        "plugin_name": text(row.and_then(|row| row.name.as_ref()), Some(name)),
        "plugin_desc": text(row.and_then(|row| row.desc.as_ref()), manifest.map(|m| m.desc)),
        "plugin_icon": text(row.and_then(|row| row.icon.as_ref()), manifest.map(|m| m.icon)),
        "plugin_version": manifest.map(|m| m.version),
        "plugin_label": null,
        "plugin_author": manifest.map(|m| m.author),
        "author_url": manifest.map(|m| m.author_url),
        "plugin_readme": null,
        "plugin_config_prefix": null,
        "plugin_order": manifest.map_or(0, |m| m.order),
        "auth_level": manifest.map_or(0, |m| m.auth_level),
        "installed": state.installed,
        "state": state.state,
        "runtime_status": state.status.map(Status::as_str),
        // 没有运行的插件打不开数据页，前端据此改为打开配置表单。
        "has_page": state.status == Some(Status::Active) && manifest.is_some_and(|m| m.has_page),
        "has_update": false,
        "update_candidate": null,
        "source_binding_status": "bound",
        "system_version_compatible": true,
        "system_version_message": null,
        "system_version": null,
        "runtime_compatible": true,
        "runtime_message": null,
        "release": false,
        "is_local": true,
        "repo_url": null,
        "install_count": 0,
        "history": {},
        "add_time": 0,
        "plugin_public_key": null,
        "source_plugin_id": source,
        "is_instance": source.is_some(),
        "instance_mode": source.map(|_| "virtual"),
        "is_default_target": row.is_some_and(|row| row.is_default_target),
        "is_enabled": row.is_some_and(|row| row.is_enabled),
        "log_level_effective": state.log_level,
    });
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

impl PluginRuntime {
    fn card(&self, id: &str, row: Option<&InstanceRow>, installed: bool) -> Card {
        let source = row.map_or(id, |row| row.source_id.as_str());
        let manifest = self.manifest(source);
        let running = self.running(id);
        let status = match (self.status(id), manifest) {
            (None, None) => Some(Status::SourceMissing),
            (status, _) => status,
        };
        let level = self
            .log()
            .and_then(|log| log.plugin_instance_log_level_override(id));
        let state = CardState {
            id,
            row,
            installed,
            state: running.is_some_and(|running| running.plugin().enabled()),
            status,
            log_level: level.map(|(name, _)| name),
        };
        Card {
            id: id.to_owned(),
            installed,
            fields: card(manifest, &state),
        }
    }

    /// 插件列表：`installed` 为已安装的（含没有内置的旧插件），`market` 为没有装过的内置插件，其余为两者。
    ///
    /// 站点认证等级不够时，没有装过的内置插件不列出。
    pub async fn cards(&self, state: &str) -> Result<Vec<Card>, sqlx::Error> {
        let mut ids = self.store().installed().await?;
        let rows = self.store().instances().await?;
        for row in rows.iter().filter(|row| row.is_clone()) {
            if !ids.contains(&row.instance_id) {
                ids.push(row.instance_id.clone());
            }
        }
        let row = |id: &str| rows.iter().find(|row| row.instance_id == id);
        let mut cards = Vec::new();
        if state != "market" {
            cards.extend(ids.iter().map(|id| self.card(id, row(id), true)));
        }
        if state != "installed" {
            cards.extend(
                self.registrations()
                    .iter()
                    .map(|registration| registration.manifest)
                    .filter(|manifest| !ids.iter().any(|id| id == manifest.id))
                    .filter(|manifest| self.allowed(manifest))
                    .map(|manifest| self.card(manifest.id, row(manifest.id), false)),
            );
        }
        Ok(cards)
    }

    /// 已加载插件的标识、名称、版本与是否启用。
    pub(crate) fn snapshot(&self, id: &str) -> Option<Map<String, Value>> {
        let running = self.running(id)?;
        let value = json!({
            "plugin_id": id,
            "plugin_name": running.name,
            "plugin_version": running.manifest.version,
            "state": running.plugin().enabled(),
        });
        match value {
            Value::Object(fields) => Some(fields),
            _ => None,
        }
    }

    fn loaded(&self, id: &str) -> Result<std::sync::Arc<Running>, ViewError> {
        self.running(id)
            .ok_or_else(|| ViewError::NotLoaded(id.to_owned()))
    }

    /// 配置表单；已保存的配置覆盖默认值。插件出错时为空对象。
    pub async fn form(&self, id: &str) -> Result<Value, ViewError> {
        let running = self.loaded(id)?;
        let plugin = running.plugin();
        let form = self.call(&running, "生成表单", async move { plugin.form().await });
        let stored = self.store().config(id);
        match (form.await, stored.await.map_err(PluginError::from)) {
            (Ok(form), Ok(stored)) => {
                let mut model = form.model;
                model.extend(stored);
                Ok(json!({"render_mode": RENDER_MODE, "conf": form.conf, "model": model}))
            }
            (Err(cause), _) | (_, Err(cause)) => {
                plugin_span(id).in_scope(|| error!("插件 {id} 调用方法 get_form 出错: {cause}"));
                Ok(json!({}))
            }
        }
    }

    /// 数据页。插件出错时为空对象。
    pub async fn page(&self, id: &str) -> Result<Value, ViewError> {
        let running = self.loaded(id)?;
        let plugin = running.plugin();
        let page = self.call(&running, "生成数据页", async move { plugin.page().await });
        match page.await {
            Ok(page) => Ok(json!({"render_mode": RENDER_MODE, "page": page})),
            Err(cause) => {
                plugin_span(id).in_scope(|| error!("插件 {id} 调用方法 get_page 出错: {cause}"));
                Ok(json!({}))
            }
        }
    }

    /// 启用中的插件提供的仪表盘入口。
    #[must_use]
    pub fn dashboard_meta(&self) -> Vec<Value> {
        let mut items = Vec::new();
        for (id, running) in self.all_running() {
            let plugin = running.plugin();
            if !running.manifest.has_dashboard || !plugin.enabled() {
                continue;
            }
            match plugin.dashboards() {
                None => items.push(json!({"id": id, "name": running.name, "key": ""})),
                Some(entries) => items.extend(
                    entries
                        .iter()
                        .map(|entry| json!({"id": id, "name": entry.name, "key": entry.key})),
                ),
            }
        }
        items
    }

    /// 一个仪表盘组件；没有内容时为 `null`。
    pub async fn dashboard(&self, id: &str, key: &str) -> Result<Value, ViewError> {
        let running = self.loaded(id)?;
        let manifest = running.manifest;
        let plugin = running.plugin();
        let wanted = key.to_owned();
        let content = self.call(&running, "生成仪表盘", async move {
            plugin.dashboard(&wanted).await
        });
        let content = content.await.map_err(|cause| {
            let message = format!("插件 {id} 调用方法 get_dashboard 出错: {cause}");
            plugin_span(id).in_scope(|| error!("{message}"));
            ViewError::Failed(message)
        })?;
        let Some(content) = content else {
            return Ok(Value::Null);
        };
        // Python 的仪表盘模型继承自插件卡片，只填了自己的字段，其余都是默认值。
        let state = CardState {
            id,
            row: None,
            installed: false,
            state: false,
            status: None,
            log_level: None,
        };
        let mut fields = card(None, &state);
        let clone = (id != manifest.id).then_some(manifest.id);
        for (name, value) in [
            ("plugin_name", Value::Null),
            ("is_local", json!(false)),
            ("is_enabled", json!(true)),
            ("source_plugin_id", json!(clone)),
            ("is_instance", json!(clone.is_some())),
            ("instance_mode", json!(clone.map(|_| "virtual"))),
            ("name", json!(running.name)),
            ("key", json!(key)),
            ("render_mode", json!(RENDER_MODE)),
            ("attrs", Value::Object(content.attrs)),
            ("cols", Value::Object(content.cols)),
            ("elements", Value::Array(content.elements)),
        ] {
            fields.insert(name.to_owned(), value);
        }
        Ok(Value::Object(fields))
    }

    /// 启用中的插件登记的命令与定时服务；`id` 为空时列出全部。
    #[must_use]
    pub fn capabilities(&self, id: Option<&str>) -> Value {
        let wanted = |item: &str| id.is_none_or(|id| id.is_empty() || id == item);
        let commands: Vec<Value> = self
            .commands()
            .iter()
            .filter(|item| wanted(&item.instance_id))
            .map(|item| {
                json!({
                    "cmd": item.command.cmd,
                    "desc": item.command.desc,
                    "plugin_id": item.instance_id,
                })
            })
            .collect();
        let services: Vec<Value> = self
            .all_running()
            .iter()
            .filter(|(id, _)| wanted(id))
            .flat_map(|(id, _)| self.services(id))
            .map(|service| {
                json!({
                    "id": service.id,
                    "name": service.name,
                    "trigger": service.trigger.to_string(),
                })
            })
            .collect();
        json!({"commands": commands, "services": services})
    }

    /// 已加载插件的静态资源与版本；标识不分大小写，分身用源插件的资源。
    #[must_use]
    pub fn asset(&self, id: &str, path: &str) -> Option<(&'static Asset, &'static str)> {
        let manifest = self
            .all_running()
            .into_iter()
            .find(|(running, _)| running.eq_ignore_ascii_case(id))
            .map(|(_, running)| running.manifest)?;
        let path = path.trim_start_matches('/');
        let mut assets = manifest.assets.iter();
        let asset = assets.find(|asset| asset.path == path)?;
        Some((asset, manifest.version))
    }

    /// 已加载插件登记的 HTTP 接口。
    #[must_use]
    pub fn api(&self, id: &str, path: &str) -> Option<&'static Api> {
        let running = self.running(id)?;
        running.manifest.apis.iter().find(|api| api.path == path)
    }

    /// 调用插件自己的 HTTP 接口。
    pub async fn call_api(&self, id: &str, request: ApiRequest) -> Result<ApiReply, ViewError> {
        let running = self.loaded(id)?;
        let plugin = running.plugin();
        let reply = self.call(&running, "处理接口请求", async move {
            plugin.call_api(&request).await
        });
        reply.await.map_err(|cause| {
            plugin_span(id).in_scope(|| error!("插件 {id} 处理接口请求出错：{cause}"));
            ViewError::Failed("插件处理请求时出错，请查看插件日志".into())
        })
    }
}
