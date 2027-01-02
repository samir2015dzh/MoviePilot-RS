//! 优先级规则组的选择与执行（Python `RuleHelper.get_rule_group_by_media` 与 `FilterModule.filter_torrents`）。

use std::collections::HashMap;

use mp_classify::model::Policy;
use mp_classify::reference::classification_media_type;
use mp_download::submission::TorrentInfo;
use mp_filter::{
    Collect, FilterGroup, FilterRejection, MediaSnapshot, RuleMatcher, RuleSpec,
    RuleStringValidationError, TorrentSnapshot, build_rule_matcher, describe_rule_string_error,
};
use mp_media::text::{py_str, py_strip, truthy};
use mp_meta::ParseOptions;
use mp_recognize::MediaInfo;
use mp_transfer::classification::effective_snapshot;
use serde_json::{Value, json};

use crate::ports::SearchConfig;

/// 保存的规则组定义。
/// 筛选结果与落选原因。
#[derive(Debug, Clone, Default)]
pub struct Explained {
    /// 保留的下标与优先级。
    pub matches: Vec<(usize, i64)>,
    /// 落选的下标与原因。
    pub rejections: HashMap<usize, RuleRejection>,
}

/// 一个种子没通过优先级规则的原因。
#[derive(Debug, Clone, PartialEq)]
pub struct RuleRejection {
    /// 一句话的原因，指出规则组名称。
    pub reason: String,
    /// 淘汰它的规则组逐档的表达式与结论，供订阅活动展示：`{priority, expression, reason}`。
    pub levels: Vec<Value>,
}

impl Default for RuleRejection {
    fn default() -> Self {
        Self {
            reason: "不符合优先级过滤规则".to_owned(),
            levels: Vec::new(),
        }
    }
}

impl RuleRejection {
    fn new(found: &FilterRejection) -> Self {
        let reason = if found.group_name.is_empty() {
            Self::default().reason
        } else {
            format!("未命中优先级规则组「{}」", found.group_name)
        };
        let levels = found
            .levels
            .iter()
            .map(|level| {
                let checks: Vec<String> = level
                    .checks
                    .iter()
                    .map(|(name, verdict)| format!("{name} {verdict}"))
                    .collect();
                json!({
                    "priority": level.priority,
                    "expression": level.expression,
                    "reason": checks.join("，"),
                })
            })
            .collect();
        Self { reason, levels }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GroupDef {
    name: String,
    rule_string: String,
    media_type: String,
    category: String,
    /// 保存的媒体类型原值，区分未设置与空文本
    raw_media_type: Option<String>,
}

/// 所选规则组在本次搜索中的适用情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleGroupStatus {
    /// 规则组名称
    pub name: String,
    /// 没有使用的原因；适用时为 `None`
    pub reason: Option<&'static str>,
    /// 限定的媒体类型
    pub media_type: Option<String>,
    /// 限定的分类
    pub categories: Vec<String>,
}

/// 一轮过滤使用的规则配置快照。
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    groups: Vec<GroupDef>,
    matcher: RuleMatcher,
    policy: Option<Policy>,
}

fn field(value: &Value, name: &str) -> String {
    match value.get(name) {
        Some(value) if truthy(Some(value)) => py_str(value),
        _ => String::new(),
    }
}

/// 由保存的自定义规则得到规则编号与匹配条件；编号为空的规则不会生效。
#[must_use]
pub fn custom_rule(rule: &Value) -> (String, RuleSpec) {
    let list = |text: String| {
        if text.is_empty() {
            Vec::new()
        } else {
            vec![text]
        }
    };
    let text = |name: &str| Some(field(rule, name)).filter(|text| !text.is_empty());
    let spec = RuleSpec {
        includes: list(field(rule, "include")),
        excludes: list(field(rule, "exclude")),
        size_range: text("size_range"),
        // 写错的人数不限制。
        seeders: text("seeders").filter(|text| mp_filter::parse_seeders(text).is_ok()),
        publish_time: text("publish_time"),
        ..RuleSpec::default()
    };
    (field(rule, "id"), spec)
}

fn custom_rules(value: &Value) -> HashMap<String, RuleSpec> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(custom_rule)
        .filter(|(id, _)| !id.is_empty())
        .collect()
}

/// 过滤用的种子快照；`match_fields` 为规则指定参与匹配的字段。
#[must_use]
pub fn torrent_snapshot(torrent: &TorrentInfo, matcher: Option<&RuleMatcher>) -> TorrentSnapshot {
    let values = |value: &Value| match value {
        Value::Array(items) => items.iter().map(py_str).collect(),
        other if truthy(Some(other)) => vec![py_str(other)],
        _ => Vec::new(),
    };
    let int = |name: &str| torrent.get(name).and_then(Value::as_i64).unwrap_or(0);
    let float = |name: &str| torrent.get(name).and_then(Value::as_f64);
    TorrentSnapshot {
        site_name: torrent.site_name(),
        site_order: int("site_order"),
        title: torrent.title(),
        description: torrent.description(),
        labels: torrent.get("labels").map(values).unwrap_or_default(),
        extra_fields: matcher
            .into_iter()
            .flat_map(RuleMatcher::match_fields)
            .filter_map(|name| Some((name.clone(), values(torrent.get(name)?))))
            .collect(),
        size: float("size").unwrap_or(0.0),
        seeders: int("seeders"),
        pri_order: int("pri_order"),
        uploadvolumefactor: float("uploadvolumefactor"),
        downloadvolumefactor: float("downloadvolumefactor"),
        pubdate: torrent.str_field("pubdate"),
        pub_minutes: None,
    }
}

fn media_snapshot(media: Option<&MediaInfo>) -> MediaSnapshot {
    let Some(media) = media else {
        return MediaSnapshot::none();
    };
    let values = media
        .fields()
        .iter()
        .filter(|(_, value)| truthy(Some(value)))
        .map(|(name, value)| {
            let values = match value {
                Value::Array(items) if name == "production_countries" => items
                    .iter()
                    .map(|item| py_str(item.get("iso_3166_1").unwrap_or(&Value::Null)))
                    .collect(),
                Value::Array(items) => items.iter().map(py_str).collect(),
                other => vec![py_str(other)],
            };
            (name.clone(), values)
        })
        .collect();
    MediaSnapshot::new(true, values)
}

/// 按分类名称匹配媒体生效分类，兼容旧规则保存的目录路径（Python `matches_media_category`）。
///
/// 活动策略中有同名分类时优先比较稳定 ID，旧媒体没有 ID 时按路径关联；同名分类已停用时不匹配。
#[must_use]
pub fn matches_media_category(media: &MediaInfo, category: &str, policy: Option<&Policy>) -> bool {
    let snapshot = effective_snapshot(Some(media));
    let media_type = classification_media_type(media.get("type"));
    let mut named = policy
        .into_iter()
        .flat_map(|policy| &policy.categories)
        .filter(|item| Some(item.media_type.as_str()) == media_type && item.name == category)
        .peekable();
    if named.peek().is_none() {
        return snapshot.path().as_deref() == Some(category);
    }
    named.any(|item| {
        item.enabled
            && match &snapshot.category_id {
                Some(id) => item.id == *id,
                None => item.path == snapshot.category_path,
            }
    })
}

impl RuleSet {
    /// 由保存的规则组、自定义规则与活动分类策略组成。
    #[must_use]
    pub fn new(groups: &Value, rules: &Value, policy: Option<Policy>) -> Self {
        Self {
            groups: groups
                .as_array()
                .into_iter()
                .flatten()
                .map(|group| GroupDef {
                    name: field(group, "name"),
                    rule_string: field(group, "rule_string"),
                    media_type: field(group, "media_type"),
                    category: field(group, "category"),
                    raw_media_type: group
                        .get("media_type")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
                .collect(),
            matcher: build_rule_matcher(&custom_rules(rules)),
            policy,
        }
    }

    /// 读取当前配置。
    ///
    /// # Errors
    ///
    /// 配置无法读取。
    pub async fn load(config: &dyn SearchConfig, policy: Option<Policy>) -> Result<Self, String> {
        let groups = config.get("UserFilterRuleGroups").await?;
        let rules = config.get("CustomFilterRules").await?;
        Ok(Self::new(&groups, &rules, policy))
    }

    /// 适用于媒体的规则组，按指定名称的顺序；同名规则组以最后一个为准。
    fn select(&self, names: &[String], media: Option<&MediaInfo>) -> Vec<&GroupDef> {
        let mut selected: Vec<&GroupDef> = Vec::new();
        for name in names {
            if selected.iter().all(|group| group.name != *name)
                && let Some(group) = self.groups.iter().rfind(|group| group.name == *name)
            {
                selected.push(group);
            }
        }
        selected.retain(|group| {
            group.media_type.is_empty()
                || media.is_some_and(|media| {
                    media.media_type().map(mp_meta::MediaType::as_str)
                        == Some(group.media_type.as_str())
                        && (group.category.is_empty()
                            || matches_media_category(media, &group.category, self.policy.as_ref()))
                })
        });
        selected
    }

    /// 按选择顺序说明各规则组是否适用（Python `explain_rule_groups`）。
    #[must_use]
    pub fn explain(&self, names: &[String], media: Option<&MediaInfo>) -> Vec<RuleGroupStatus> {
        let effective = self.select(names, media);
        let mut out: Vec<RuleGroupStatus> = Vec::new();
        for name in names {
            if out.iter().any(|status| status.name == *name) {
                continue;
            }
            let group = self.groups.iter().rfind(|group| group.name == *name);
            let reason = match group {
                None => Some("rule_group_missing"),
                Some(_) if effective.iter().all(|group| group.name != *name) => {
                    Some("rule_group_not_applicable")
                }
                Some(_) => None,
            };
            out.push(RuleGroupStatus {
                name: name.clone(),
                reason,
                media_type: group.and_then(|group| group.raw_media_type.clone()),
                categories: group
                    .map(|group| group.category.clone())
                    .filter(|category| !category.is_empty())
                    .into_iter()
                    .collect(),
            });
        }
        out
    }

    /// 检查适用规则组的规则内容，返回规则组名称与配置错误（Python `diagnose_rule_groups`）。
    #[must_use]
    pub fn diagnose(
        &self,
        names: &[String],
        media: Option<&MediaInfo>,
    ) -> Vec<(String, RuleStringValidationError)> {
        let ids = self.matcher.rule_ids();
        self.select(names, media)
            .into_iter()
            .filter_map(|group| {
                let error = describe_rule_string_error(&group.rule_string, &ids)?;
                Some((group.name.clone(), error))
            })
            .collect()
    }

    /// 按保存顺序检查全部规则组的规则内容，不看是否适用于某个媒体；第二项为 `None` 表示没有问题。
    ///
    /// 没有规则内容的规则组不参与过滤，也没有问题可报。
    #[must_use]
    pub fn check_groups(&self) -> Vec<(String, Option<RuleStringValidationError>)> {
        let ids = self.matcher.rule_ids();
        self.groups
            .iter()
            .map(|group| {
                let error = (!py_strip(&group.rule_string).is_empty())
                    .then(|| describe_rule_string_error(&group.rule_string, &ids))
                    .flatten();
                (group.name.clone(), error)
            })
            .collect()
    }

    /// 按规则组依次筛选种子，返回保留的下标与优先级；没有适用的规则组时为 `None`，表示原样保留。
    ///
    /// # Errors
    ///
    /// 规则表达式或正则无效。
    pub fn filter(
        &self,
        names: &[String],
        torrents: &[TorrentInfo],
        media: Option<&MediaInfo>,
        options: &ParseOptions,
    ) -> Result<Option<Vec<(usize, i64)>>, String> {
        let found = self.run(names, torrents, media, options, false)?;
        Ok(found.map(|found| found.matches))
    }

    /// 与 [`Self::filter`] 相同，并说明每个落选的种子是被哪个规则组淘汰的、逐档差在哪里。
    ///
    /// # Errors
    ///
    /// 规则表达式或正则无效。
    pub fn filter_explained(
        &self,
        names: &[String],
        torrents: &[TorrentInfo],
        media: Option<&MediaInfo>,
        options: &ParseOptions,
    ) -> Result<Option<Explained>, String> {
        self.run(names, torrents, media, options, true)
    }

    fn run(
        &self,
        names: &[String],
        torrents: &[TorrentInfo],
        media: Option<&MediaInfo>,
        options: &ParseOptions,
        rejections: bool,
    ) -> Result<Option<Explained>, String> {
        let selected = self.select(names, media);
        if selected.is_empty() {
            return Ok(None);
        }
        let groups: Vec<FilterGroup> = selected
            .into_iter()
            .filter_map(|group| FilterGroup::new(&group.name, &group.rule_string))
            .collect();
        if groups.is_empty() {
            // 适用的规则组全部没有规则内容时，Python 的加速路径（默认启用）不保留任何资源。
            return Ok(Some(Explained::default()));
        }
        let snapshots: Vec<TorrentSnapshot> = torrents
            .iter()
            .map(|torrent| torrent_snapshot(torrent, Some(&self.matcher)))
            .collect();
        let collect = Collect {
            traces: tracing::enabled!(tracing::Level::DEBUG),
            rejections,
        };
        let output = mp_filter::filter_torrents(
            &groups,
            &snapshots,
            &self.matcher,
            &media_snapshot(media),
            options,
            collect,
        )
        .map_err(|error| error.to_string())?;
        for line in &output.traces {
            tracing::debug!("{line}");
        }
        Ok(Some(Explained {
            matches: output
                .matches
                .iter()
                .map(|matched| (matched.index, matched.pri_order))
                .collect(),
            rejections: output
                .rejections
                .into_iter()
                .map(|found| (found.index, RuleRejection::new(&found)))
                .collect(),
        }))
    }
}
