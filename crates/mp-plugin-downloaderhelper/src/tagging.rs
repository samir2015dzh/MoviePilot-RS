//! 自动标签：BT/PT、站点标签与非全选标签（Python `__tagging_single_for_qbittorrent`）。
//!
//! 本插件对标签的全部写操作都在 [`tag_one`]。

use mp_download::DOWNLOADER_TASK_LOCKS;
use mp_downloader::pyfmt::as_number;
use mp_downloader::qbittorrent::module::TRANSFERRED_TAG;
use mp_downloader::qbittorrent::{Qbittorrent, TextOrList};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::config::Config;
use crate::host::Sites;
use crate::sites::{advise, tracker_of};
use crate::torrent::{has_tag, hash_of, split_tags, tags_of, text};

/// 公共种子的标签。
const BT: &str = "BT";
/// 私有种子的标签。
const PT: &str = "PT";
/// 私有种子会禁用的三种来源。
const PUBLIC_SOURCES: [&str; 3] = ["** [DHT] **", "** [PeX] **", "** [LSD] **"];

/// “下载任务分类与标签”（工单 #99）处理同一个下载器时的站点标签前缀。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Neighbour {
    pub(crate) prefix: String,
}

/// 打标签要用到的材料。
pub(crate) struct Tagger<'a> {
    pub(crate) config: &'a Config,
    pub(crate) sites: &'a dyn Sites,
    /// 主程序自己用的标签（`TORRENT_TAG`）。
    pub(crate) system: &'a [String],
    pub(crate) neighbour: Option<Neighbour>,
}

/// 一次处理的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tagged {
    /// 不用改。
    Unchanged,
    /// 改了标签。
    Changed,
    /// 请求失败。
    Failed,
}

/// 对一个任务的修改。
#[derive(Debug, Default)]
struct Change {
    add: Vec<String>,
    remove: Vec<String>,
}

/// 是不是私有种子：DHT 等来源被禁用；查询失败时为 `None`。
async fn is_private(client: &Qbittorrent, hash: &str) -> Option<bool> {
    let trackers = match client.api()?.torrents_trackers(hash).await {
        Ok(trackers) => trackers,
        Err(cause) => {
            warn!("查询任务 {hash} 的 Tracker 失败，暂不打标签：{cause}");
            return None;
        }
    };
    Some(trackers.iter().any(|tracker| {
        let public = PUBLIC_SOURCES.contains(&text(tracker, "url").as_str());
        public && tracker.get("status").and_then(as_number) == Some(0.0)
    }))
}

/// 是否选了全部文件；大小信息不全时为 `None`。
fn all_selected(torrent: &Value) -> Option<bool> {
    let number = |key: &str| torrent.get(key).and_then(as_number);
    Some(number("size")? >= number("total_size")? || number("availability") == Some(-1.0))
}

impl Tagger<'_> {
    /// 移除后会影响别人的标签：主程序的、用户用来排除任务的，以及 BT/PT。
    fn protected(&self, tag: &str) -> bool {
        let known = [TRANSFERRED_TAG, BT, PT].contains(&tag);
        known
            || self
                .system
                .iter()
                .chain(&self.config.exclude_tags)
                .any(|item| item == tag)
    }

    /// 决定一个任务要改什么；请求失败时为 `None`。
    async fn plan(&self, client: &Qbittorrent, torrent: &Value, hash: &str) -> Option<Change> {
        let config = self.config;
        let tags = tags_of(torrent);
        let has = |tag: &str| tags.iter().any(|known| known == tag);
        let mut change = Change::default();
        if !has(BT) && !has(PT) {
            let private = is_private(client, hash).await?;
            change.add.push(if private { PT } else { BT }.to_owned());
        }
        // BT 种子与站点无关。
        let bt = has(BT) || change.add.iter().any(|tag| tag == BT);
        if let Some(tracker) = tracker_of(torrent).filter(|_| !bt) {
            match advise(config, self.sites, &tracker).await {
                Ok(advice) => self.site_tag(&tags, advice, &mut change),
                Err(cause) => warn!("查询任务 {hash} 的站点失败，暂不处理站点标签：{cause}"),
            }
        }
        let not_all = &config.not_all_tag;
        if !not_all.is_empty() {
            match all_selected(torrent) {
                Some(true) if has(not_all) && !self.protected(not_all) => {
                    change.remove.push(not_all.clone());
                }
                Some(false) if !has_tag(&tags, not_all) => change.add.push(not_all.clone()),
                _ => {}
            }
        }
        Some(change)
    }

    /// 站点标签：加上应有的，移除同前缀、同站点的其他写法。
    fn site_tag(&self, tags: &[String], advice: crate::sites::Advice, change: &mut Change) {
        let Some(tag) = advice.tag else {
            return;
        };
        let prefix = &self.config.tag_prefix;
        if let Some(neighbour) = &self.neighbour
            && prefix.is_empty()
            && !neighbour.prefix.is_empty()
            && advice.by_name.as_ref() == Some(&tag)
        {
            // “下载任务分类与标签”会把不带前缀的站点名当作旧写法移除，加上也留不住。
            return;
        }
        if !has_tag(tags, &tag) {
            change.add.push(tag);
        }
        if prefix.is_empty() {
            // 没有前缀就分不清是不是用户自己写的。
            return;
        }
        let shared = self
            .neighbour
            .as_ref()
            .is_some_and(|item| item.prefix == *prefix);
        let old = advice.others.into_iter().filter(|other| {
            let theirs = shared && advice.by_name.as_ref() == Some(other);
            tags.contains(other) && !theirs && !self.protected(other)
        });
        change.remove.extend(old);
    }

    /// 处理一个任务：先加新标签再移除旧标签，中途失败不会丢标签。`torrent` 的标签同时更新，后面的做种、删种按新标签判断。
    pub(crate) async fn tag_one(
        &self,
        client: &Qbittorrent,
        downloader: &str,
        torrent: &mut Value,
    ) -> Tagged {
        let Some(hash) = hash_of(torrent) else {
            return Tagged::Unchanged;
        };
        let Some(change) = self.plan(client, torrent, &hash).await else {
            return Tagged::Failed;
        };
        if change.add.is_empty() && change.remove.is_empty() {
            return Tagged::Unchanged;
        }
        let ids = TextOrList::Text(hash.clone());
        let write = async {
            if !change.add.is_empty() && !client.set_torrents_tag(&ids, &change.add).await {
                return false;
            }
            let old = TextOrList::List(change.remove.clone());
            change.remove.is_empty() || client.remove_torrents_tag(&ids, &old).await
        };
        let done = DOWNLOADER_TASK_LOCKS.hold([&hash], write).await;
        // 写入失败时也按打算加的标签判断要不要排除，旧标签照样留着：宁可少做种、少删种。
        let mut tags = tags_of(torrent);
        if done {
            tags.retain(|tag| !change.remove.contains(tag));
        }
        for tag in change.add.iter().flat_map(|tag| split_tags(tag)) {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        torrent["tags"] = json!(tags.join(", "));
        if !done {
            return Tagged::Failed;
        }
        info!(
            "下载器[{downloader}] - 自动标签：{} {hash}，添加 {}，移除 {}",
            text(torrent, "name"),
            change.add.join(","),
            change.remove.join(",")
        );
        Tagged::Changed
    }
}
