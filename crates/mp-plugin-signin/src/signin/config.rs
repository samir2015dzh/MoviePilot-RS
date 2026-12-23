//! 配置。读法同原插件，写回时保留没有移植的设置，退回 Python 版后仍在。

use mp_plugin::{PluginContext, PluginResult};
use mp_site::repository::{self, SiteFilter};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::flag;

/// “全部”，存的是标记，执行时才展开，以后新增的站点也包括在内。2.6.1 不认识它。
pub(super) const ALL: &str = "all";
/// 同时访问几个站点；没有填写或填错时用它。
const QUEUE: usize = 5;
/// 旧的自定义站点插件；它的站点不签到，但选中的标识留在配置里。
const CUSTOM_SITES: &str = "CustomSites";

/// 站点标识的文字形式，历史里也用它作键。
pub(super) fn key(id: &Value) -> String {
    match id {
        Value::String(id) => id.clone(),
        id => id.to_string(),
    }
}

/// 选中的站点里有没有“全部”。
pub(super) fn is_all(selected: &[Value]) -> bool {
    selected.iter().any(|id| id == ALL)
}

/// 选中的站点里有没有这一个。
pub(super) fn contains(selected: &[Value], id: &Value) -> bool {
    let id = key(id);
    selected.iter().any(|selected| key(selected) == id)
}

/// 自定义站点插件启用时的 `(标识, 名称)`。
pub(super) async fn custom_sites(ctx: &PluginContext) -> PluginResult<Vec<(Value, String)>> {
    let config = ctx.config_of(CUSTOM_SITES).await?;
    let sites = config.get("sites").and_then(Value::as_array);
    let sites = sites.filter(|_| flag(&config, "enabled"));
    Ok(sites
        .into_iter()
        .flatten()
        .filter(|site| !site["id"].is_null())
        .map(|site| {
            let name = site["name"].as_str().unwrap_or_default();
            (site["id"].clone(), name.to_owned())
        })
        .collect())
}

/// 站点表里的 `(标识, 名称)`，按优先级。
pub(super) async fn table_sites(pool: &PgPool) -> PluginResult<Vec<(Value, String)>> {
    let mut db = pool.acquire().await?;
    let sites = repository::list_ordered(&mut db, &SiteFilter::default(), None).await;
    let sites = sites.map_err(mp_plugin::PluginError::new)?;
    Ok(sites
        .into_iter()
        .map(|site| (json!(site.id), site.name))
        .collect())
}

/// 插件配置。
#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "与表单上的开关一一对应")]
pub(super) struct Config {
    /// 原样的配置；读取按下面的字段，写回时在它上面改。
    raw: Map<String, Value>,
    pub(super) enabled: bool,
    pub(super) notify: bool,
    pub(super) rich_notify: bool,
    pub(super) cron: String,
    pub(super) once: bool,
    pub(super) clean: bool,
    pub(super) queue: usize,
    pub(super) sign_sites: Vec<Value>,
    pub(super) login_sites: Vec<Value>,
    pub(super) retry_keyword: String,
}

fn list(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(one)) if !one.is_empty() => vec![json!(one)],
        _ => Vec::new(),
    }
}

/// 只留下 `known` 里有的，次序按 `known`。
fn existing(selected: &[Value], known: &[(Value, String)]) -> Vec<Value> {
    if is_all(selected) {
        return vec![json!(ALL)];
    }
    let known = known.iter().map(|(id, _)| id);
    known.filter(|id| contains(selected, id)).cloned().collect()
}

fn without(selected: &[Value], site: Option<&str>) -> Vec<Value> {
    if is_all(selected) {
        return vec![json!(ALL)];
    }
    let kept = selected
        .iter()
        .filter(|id| site.is_some_and(|site| key(id) != site));
    kept.cloned().collect()
}

impl Config {
    pub(super) fn new(raw: Map<String, Value>) -> Self {
        let text = |key: &str| match raw.get(key) {
            Some(Value::String(text)) => text.clone(),
            Some(value @ Value::Number(_)) => value.to_string(),
            _ => String::new(),
        };
        let queue = mp_config::py_strip(&text("queue_cnt")).parse();
        Self {
            enabled: flag(&raw, "enabled"),
            notify: flag(&raw, "notify"),
            // 2.6.1 没有这一项，没有时按打开。
            rich_notify: raw.get("rich_notify").is_none_or(crate::web::truthy),
            cron: mp_config::py_strip(&text("cron")).to_owned(),
            once: flag(&raw, "onlyonce"),
            clean: flag(&raw, "clean"),
            queue: queue.ok().filter(|count| *count > 0).unwrap_or(QUEUE),
            sign_sites: list(raw.get("sign_sites")),
            login_sites: list(raw.get("login_sites")),
            retry_keyword: text("retry_keyword"),
            raw,
        }
    }

    /// 去掉已经不存在的站点。
    pub(super) fn retain_sites(&mut self, known: &[(Value, String)]) {
        self.sign_sites = existing(&self.sign_sites, known);
        self.login_sites = existing(&self.login_sites, known);
    }

    /// 站点删除后去掉对应的选择；`site` 为空时表示全部站点都删了。两组都空了才停用。
    pub(super) fn forget(&mut self, site: Option<&str>) {
        let had = !self.sign_sites.is_empty() || !self.login_sites.is_empty();
        self.sign_sites = without(&self.sign_sites, site);
        self.login_sites = without(&self.login_sites, site);
        if had && self.sign_sites.is_empty() && self.login_sites.is_empty() {
            self.enabled = false;
        }
    }

    /// 要存回去的配置，键与次序同原插件。
    pub(super) fn to_map(&self) -> Map<String, Value> {
        let raw = |key: &str| self.raw.get(key).cloned().unwrap_or(Value::Null);
        let queue = raw("queue_cnt");
        let queue = if crate::web::truthy(&queue) {
            queue
        } else {
            json!(QUEUE)
        };
        Map::from_iter(
            [
                ("enabled", json!(self.enabled)),
                ("notify", json!(self.notify)),
                ("rich_notify", json!(self.rich_notify)),
                ("cron", raw("cron")),
                ("onlyonce", json!(self.once)),
                ("queue_cnt", queue),
                ("sign_sites", json!(self.sign_sites)),
                ("login_sites", json!(self.login_sites)),
                ("retry_keyword", raw("retry_keyword")),
                ("auto_cf", raw("auto_cf")),
                ("clean", json!(self.clean)),
            ]
            .map(|(key, value)| (key.to_owned(), value)),
        )
    }
}
