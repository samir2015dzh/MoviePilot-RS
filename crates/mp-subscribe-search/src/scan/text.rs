//! 写入日志与任务说明的进度文案。

use std::collections::BTreeSet;

use jiff::Timestamp;
use mp_download::records::format_ranges;
use mp_media::text::py_str;
use mp_meta::MediaType;
use mp_search::collection::Targets;

use super::{PLUGIN, SearchScan};

/// 等待原因给用户看的说明，接在站点名后面。
pub(super) fn wait_reason(reason: &str) -> &'static str {
    match reason {
        "rate_limit" => "设置的访问次数已用完",
        "busy" => "正在被其他订阅搜索",
        "cooldown" => "两次搜索之间需要间隔一会儿",
        _ => "暂时不能搜索",
    }
}

/// 目标里的集号；整季与电影没有集号。
fn episodes(targets: &Targets) -> Vec<i64> {
    targets
        .iter()
        .filter_map(|target| target.split(':').nth(1)?.parse().ok())
        .collect()
}

impl SearchScan<'_> {
    fn whole(&self) -> &'static str {
        if self.plan.media.media_type() == Some(MediaType::Movie) {
            "影片"
        } else {
            "整季"
        }
    }

    /// 集号范围；没有集号时为影片或整季，没有目标时为空。
    fn label(&self, targets: &Targets) -> String {
        let ranges = format_ranges(&episodes(targets));
        if ranges.is_empty() && !targets.is_empty() {
            return self.whole().to_owned();
        }
        ranges
    }

    /// 仍缺失且因下载冷却暂缓的目标，带原因和最早重试时间；没有时为空。
    #[must_use]
    pub fn cooldown_text(&self) -> String {
        let remaining = self.collection.remaining();
        let deferred = &self.collection.deferred;
        let targets: Targets = deferred.intersection(&remaining).cloned().collect();
        if targets.is_empty() {
            return String::new();
        }
        let records: Vec<_> = targets
            .iter()
            .filter_map(|target| self.cooldowns.get(target))
            .collect();
        let mut reasons: Vec<&str> = Vec::new();
        for (reason, _) in &records {
            let reason = reason.as_deref().filter(|reason| !reason.is_empty());
            let reason = reason.unwrap_or("下载失败");
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        if reasons.is_empty() {
            reasons.push("下载失败");
        }
        let retry = records
            .iter()
            .filter_map(|(_, at)| at.as_deref().filter(|at| !at.is_empty()))
            .min()
            .map_or_else(String::new, |at| format!("，最早 {at} 后可重试"));
        format!(
            "{} 的候选资源暂时跳过（原因：{}）{retry}",
            self.label(&targets),
            reasons.join("；")
        )
    }

    /// 进度摘要：已添加下载、还缺哪些和本轮是否结束分开说。
    #[must_use]
    pub fn progress_text(&self) -> String {
        let remaining = self.label(&self.collection.remaining());
        let submitted = self.label(&self.submitted);
        let added = if submitted.is_empty() {
            "还没有添加下载".to_owned()
        } else {
            format!("已添加下载 {submitted}")
        };
        let missing = if remaining.is_empty() {
            "，不缺了".to_owned()
        } else {
            format!("，还缺 {remaining}")
        };
        let unreleased = if self.full {
            String::new()
        } else {
            format_ranges(&episodes(&self.collection.unreleased()))
        };
        let waiting = if unreleased.is_empty() {
            String::new()
        } else if unreleased == remaining {
            "（站点上还没有，之后的定时检查会继续找）".to_owned()
        } else {
            format!("（其中 {unreleased} 站点上还没有，之后的定时检查会继续找）")
        };
        let cooling = if self.collection.deferred.is_empty() {
            String::new()
        } else {
            format!("。{}", self.cooldown_text())
        };
        if self.ended {
            let skipped: BTreeSet<String> = self
                .collection
                .sources
                .iter()
                .filter(|(key, source)| source.failed && !self.is_plugin(key))
                .map(|(key, _)| self.site_name(key))
                .collect();
            let note = if skipped.is_empty() {
                String::new()
            } else {
                let names: Vec<String> = skipped.into_iter().collect();
                format!("。{} 这次没有搜成", names.join("、"))
            };
            return format!("搜索结束，{added}{missing}{waiting}{note}{cooling}");
        }
        let pages = self.collection.sources.values().map(|s| s.next_page);
        let page = pages.max().unwrap_or(0);
        format!("已搜到第 {page} 页，{added}{missing}{waiting}{cooling}")
    }

    /// 来源对应的站点名，日志里不出现内部的来源键。
    pub(super) fn site_name(&self, key: &str) -> String {
        let site = self.sources.queries.get(key);
        let site = site.map_or(PLUGIN, |query| query.site.as_str());
        if site == PLUGIN {
            return "插件".to_owned();
        }
        let name = self
            .sources
            .sites
            .get(site)
            .and_then(|config| config.get("name"))
            .filter(|name| mp_media::text::truthy(Some(name)));
        name.map_or_else(|| format!("站点 {site}"), py_str)
    }

    /// 宿主时区的「时:分」；无法识别的时间原样返回。
    pub(super) fn local_time(&self, at: &str) -> String {
        at.parse::<Timestamp>().map_or_else(
            |_| at.to_owned(),
            |at| {
                at.to_zoned_datetime(self.chain.deps().clock.tz())
                    .strftime("%H:%M")
                    .to_string()
            },
        )
    }
}
