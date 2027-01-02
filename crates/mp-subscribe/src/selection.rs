//! 订阅生效的站点范围、附加筛选参数与规则组（Python `app/chain/subscribe/query.py` 的 `get_sub_sites`、
//! `get_subscribed_sites`、`get_params` 与各通道的规则组选择）。

use std::collections::BTreeSet;

use mp_filter::{ExtraFilterParams, normalize_filter_pattern};
use mp_media::text::truthy;
use mp_search::ports::{PgSearchConfig, SearchConfig};
use serde_json::Value;

use crate::chain::SubscribeChain;
use crate::error::{SubscribeError, SubscribeResult};
use crate::metadata::flag;
use crate::model::SubscriptionSnapshot;
use crate::repository::{self, SubscriptionFilter};

/// 不对应任何站点的编号：无法识别的站点编号不能被忽略，否则范围会放宽成全部站点。
const NO_SITE: i64 = -1;

fn site_ids(value: Option<&Value>) -> Vec<i64> {
    let items = value.and_then(Value::as_array).into_iter().flatten();
    items.map(|id| id.as_i64().unwrap_or(NO_SITE)).collect()
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// 一轮匹配或搜索用到的系统配置。
#[derive(Debug, Clone, Default)]
pub struct SubscribeDefaults {
    /// 默认订阅站点 `RssSites`。
    pub sites: Vec<i64>,
    /// 默认附加参数 `SubscribeDefaultParams`。
    pub params: Value,
    /// 普通订阅的规则组 `SubscribeFilterRuleGroups`。
    pub rule_groups: Vec<String>,
    /// 洗版订阅的规则组 `BestVersionFilterRuleGroups`。
    pub best_version_rule_groups: Vec<String>,
}

fn group_names(value: Option<&Value>) -> Vec<String> {
    let items = value.and_then(Value::as_array).into_iter().flatten();
    items.filter_map(text).collect()
}

impl SubscribeDefaults {
    /// 读取当前配置。
    ///
    /// # Errors
    ///
    /// 系统配置无法读取；调用方应跳过本轮，不能当作没有限制。
    pub async fn load(config: &dyn SearchConfig) -> SubscribeResult<Self> {
        let get = async |key| config.get(key).await.map_err(SubscribeError::Config);
        Ok(Self {
            sites: site_ids(Some(&get("RssSites").await?)),
            params: get("SubscribeDefaultParams").await?,
            rule_groups: group_names(Some(&get("SubscribeFilterRuleGroups").await?)),
            best_version_rule_groups: group_names(Some(&get("BestVersionFilterRuleGroups").await?)),
        })
    }

    /// 订阅涉及的站点；为空表示不限制（Python `get_sub_sites`）。
    ///
    /// 订阅指定的站点与默认站点取交集；没有指定或交集为空时使用默认站点。
    #[must_use]
    pub fn subscription_sites(&self, subscribe: &SubscriptionSnapshot) -> Vec<i64> {
        let chosen = site_ids(subscribe.sites.as_ref());
        if chosen.is_empty() {
            return self.sites.clone();
        }
        if self.sites.is_empty() {
            return chosen;
        }
        let shared: Vec<i64> = chosen
            .into_iter()
            .filter(|id| self.sites.contains(id))
            .collect();
        if shared.is_empty() {
            self.sites.clone()
        } else {
            shared
        }
    }

    /// 订阅的附加筛选参数，没有设置的取系统默认（Python `get_params`）。
    ///
    /// 默认参数里的大小与做种数不参与这一层筛选，与 Python 相同。
    #[must_use]
    pub fn filter_params(&self, subscribe: &SubscriptionSnapshot) -> ExtraFilterParams {
        let or_default = |own: &Option<String>, name: &str| {
            let own = own.clone().filter(|value| !value.is_empty());
            own.or_else(|| text(&self.params[name]))
        };
        let pattern = |own: &Option<String>, name: &str| {
            normalize_filter_pattern(name, or_default(own, name).as_deref())
        };
        ExtraFilterParams {
            include: or_default(&subscribe.include, "include"),
            exclude: or_default(&subscribe.exclude, "exclude"),
            quality: pattern(&subscribe.quality, "quality"),
            resolution: pattern(&subscribe.resolution, "resolution"),
            effect: pattern(&subscribe.effect, "effect"),
            size: None,
        }
    }

    /// 订阅的规则组；没有单独设置时按是否洗版取系统默认。
    #[must_use]
    pub fn rule_groups(&self, subscribe: &SubscriptionSnapshot) -> Vec<String> {
        if truthy(subscribe.filter_groups.as_ref()) {
            group_names(subscribe.filter_groups.as_ref())
        } else if flag(subscribe.best_version) {
            self.best_version_rule_groups.clone()
        } else {
            self.rule_groups.clone()
        }
    }
}

impl SubscribeChain {
    /// 当前保存的系统配置。
    pub(crate) fn config(&self) -> PgSearchConfig {
        PgSearchConfig(self.service.pool().clone())
    }

    /// 读取一轮匹配或搜索共用的系统配置。
    ///
    /// # Errors
    ///
    /// 见 [`SubscribeDefaults::load`]。
    pub async fn defaults(&self) -> SubscribeResult<SubscribeDefaults> {
        SubscribeDefaults::load(&self.config()).await
    }

    /// 订阅的当前行；已删除时为 `None`。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn current(&self, id: i64) -> SubscribeResult<Option<SubscriptionSnapshot>> {
        let mut conn = self.service.pool().acquire().await?;
        repository::get(&mut conn, id).await
    }

    /// 订阅中与待定的订阅，可限定媒体类型。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn searchable(
        &self,
        mtype: Option<&str>,
    ) -> SubscribeResult<Vec<SubscriptionSnapshot>> {
        let mut conn = self.service.pool().acquire().await?;
        let mut found =
            repository::list(&mut conn, &SubscriptionFilter::default(), None, None).await?;
        found.retain(|subscribe| {
            matches!(subscribe.state.as_str(), "R" | "P")
                && !repository::is_music(subscribe)
                && mtype.is_none_or(|mtype| subscribe.media_type.as_deref() == Some(mtype))
        });
        Ok(found)
    }

    /// 订阅中与待定的订阅涉及的站点（Python `get_subscribed_sites`）。
    ///
    /// `None` 表示没有需要刷新的订阅；空列表表示沿用默认或全部站点。
    ///
    /// # Errors
    ///
    /// 数据库错误。
    pub async fn subscribed_sites(&self, mtype: Option<&str>) -> SubscribeResult<Option<Vec<i64>>> {
        let subscribes = self.searchable(mtype).await?;
        if subscribes.is_empty() {
            return Ok(None);
        }
        let defaults = self.defaults().await?;
        let mut sites = BTreeSet::new();
        for subscribe in &subscribes {
            let scope = defaults.subscription_sites(subscribe);
            // 有一条不限站点就要刷新全部站点，不能被其他订阅指定的站点缩小范围。
            if scope.is_empty() {
                return Ok(Some(Vec::new()));
            }
            sites.extend(scope);
        }
        Ok(Some(sites.into_iter().collect()))
    }
}
