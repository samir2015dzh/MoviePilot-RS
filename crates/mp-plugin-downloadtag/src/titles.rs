//! 按资源名识别剧名，结果存在插件数据 `MediaTitleCacheV2`（键与内容同 Python）。

use std::collections::HashSet;

use mp_config::py_strip;
use mp_core::pyjson::{DumpOptions, dumps};
use mp_meta::{MediaType, MetaInfo, parse_metainfo};
use mp_plugin::PluginContext;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::Shared;
use crate::config::Config;
use crate::torrent::has_tag;

/// 识别结果的数据键。
pub(crate) const CACHE_KEY: &str = "MediaTitleCacheV2";
/// 一次补全最多识别多少个新资源名，其余留到下一次。
pub(crate) const RECOGNIZE_LIMIT: usize = 500;
/// 每识别多少个保存一次，中途停下也不会白识别。
const SAVE_EVERY: usize = 20;

/// 识别结果缓存：`{键: {"title": 标题, "names": [别名]}}`，确认查无此片时为空对象。
pub(crate) struct TitleCache {
    entries: Map<String, Value>,
    unsaved: usize,
    recognized: usize,
}

impl TitleCache {
    /// 读取已保存的结果；读不出来时返回错误，避免拿空的覆盖掉。
    pub(crate) async fn load(ctx: &PluginContext) -> mp_plugin::PluginResult<Self> {
        let entries = match ctx.data(CACHE_KEY).await? {
            Some(Value::Object(entries)) => entries,
            _ => Map::new(),
        };
        Ok(Self {
            entries,
            unsaved: 0,
            recognized: 0,
        })
    }

    pub(crate) async fn save(&mut self, ctx: &PluginContext) {
        if self.unsaved == 0 {
            return;
        }
        let entries = Value::Object(std::mem::take(&mut self.entries));
        match ctx.save_data(CACHE_KEY, &entries).await {
            Ok(()) => self.unsaved = 0,
            Err(cause) => error!("保存识别结果失败：{cause}"),
        }
        if let Value::Object(entries) = entries {
            self.entries = entries;
        }
    }

    /// 本插件可能写过的剧名。别名只在配置了前缀时算：没有前缀时，别名标签是沿用任务上原有的，不是本插件加的。
    pub(crate) fn owned(&self, config: &Config) -> HashSet<String> {
        let mut titles = HashSet::new();
        for entry in self.entries.values() {
            titles.extend(title_of(entry).map(str::to_owned));
            if !config.media_prefix.is_empty() {
                titles.extend(aliases_of(entry).map(str::to_owned));
            }
        }
        titles
    }

    /// 识别资源名对应的剧名；任务上已有该剧其他名称的标签时沿用那个名称。
    pub(crate) async fn title(
        &mut self,
        ctx: &PluginContext,
        shared: &Shared,
        config: &Config,
        resource: &str,
        tags: &[String],
    ) -> Option<String> {
        let mut meta = parse_metainfo(resource, None, None, &shared.media.parse_options());
        let key = cache_key(&meta)?;
        if !self.entries.contains_key(&key) {
            if self.recognized >= RECOGNIZE_LIMIT {
                return None;
            }
            self.recognized += 1;
            if self.recognized == RECOGNIZE_LIMIT {
                info!("本次已识别 {RECOGNIZE_LIMIT} 个资源名，其余下次再识别");
            }
            let entry = match shared.media.recognize(&mut meta).await {
                Ok(Some(found)) => json!({"title": found.title, "names": found.names}),
                Ok(None) => json!({}),
                Err(cause) => {
                    warn!("识别 {resource} 失败，下次再试：{cause}");
                    return None;
                }
            };
            self.entries.insert(key.clone(), entry);
            self.unsaved += 1;
            if self.unsaved >= SAVE_EVERY {
                self.save(ctx).await;
            }
        }
        let entry = self.entries.get(&key)?;
        let title = title_of(entry)?;
        std::iter::once(title)
            .chain(aliases_of(entry))
            .find(|name| {
                !name.is_empty()
                    && (has_tag(tags, name) || has_tag(tags, &config.media_tag_of(name)))
            })
            .or(Some(title))
            .map(str::to_owned)
    }
}

fn title_of(entry: &Value) -> Option<&str> {
    entry
        .get("title")?
        .as_str()
        .filter(|title| !title.is_empty())
}

fn aliases_of(entry: &Value) -> impl Iterator<Item = &str> {
    let names = entry.get("names").and_then(Value::as_array);
    names.into_iter().flatten().filter_map(Value::as_str)
}

/// 缓存键：`json.dumps([名称, 年份, 类型], ensure_ascii=False)`；没有解析出名称时为 `None`。
fn cache_key(meta: &MetaInfo) -> Option<String> {
    let name = meta.name();
    let name = py_strip(&name);
    if name.is_empty() {
        return None;
    }
    // Python `str(MediaType.X)` 是枚举成员名。
    let kind = match meta.media_type {
        MediaType::Movie => "MediaType.MOVIE",
        MediaType::Tv => "MediaType.TV",
        MediaType::Collection => "MediaType.COLLECTION",
        MediaType::Unknown => "MediaType.UNKNOWN",
    };
    let year = Value::from(meta.year.as_deref().unwrap_or_default());
    let options = DumpOptions {
        ensure_ascii: false,
        ..DumpOptions::PYTHON_DEFAULT
    };
    Some(dumps(&json!([name, year, kind]), &options))
}
