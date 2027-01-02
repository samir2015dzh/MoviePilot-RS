//! 订阅匹配阶段的重新识别结果写回种子缓存（官方 067e8f770 的 `persist_recognition_state`）。

use std::collections::HashMap;

use mp_download::submission::DownloadContext;

use super::{CacheKind, TorrentsChain, cache_key};

impl TorrentsChain {
    /// 把 `contexts` 的识别结论写回缓存里的同一资源，返回写回的条数。
    ///
    /// 匹配用的是缓存副本，不写回时下一轮又从旧的失败次数数起，认不出的资源会一直重复识别。提交时重读快照，只改标题
    /// 与副标题没变的条目，不影响期间其他站点的刷新。
    ///
    /// # Errors
    ///
    /// 缓存无法读取或保存。
    pub async fn remember_recognition(
        &self,
        contexts: &[DownloadContext],
        kind: CacheKind,
    ) -> Result<usize, String> {
        let updates: HashMap<_, _> = contexts
            .iter()
            .filter_map(|context| Some((cache_key(context.torrent.as_ref()?), context)))
            .collect();
        if updates.is_empty() {
            return Ok(0);
        }
        let _guard = self.runtime.mutation.lock().await;
        let mut snapshot = self.torrents(kind).await?;
        let mut changed = 0;
        for current in snapshot.0.iter_mut().flat_map(|(_, contexts)| contexts) {
            let Some(torrent) = &current.torrent else {
                continue;
            };
            let Some(source) = updates.get(&cache_key(torrent)) else {
                continue;
            };
            let same = source.torrent.as_ref().is_some_and(|other| {
                other.title() == torrent.title() && other.description() == torrent.description()
            });
            if !same
                || (current.media_recognize_fail_count == source.media_recognize_fail_count
                    && current.candidate_recognized == source.candidate_recognized
                    && current.media == source.media)
            {
                continue;
            }
            current.media.clone_from(&source.media);
            current.match_source.clone_from(&source.match_source);
            current.candidate_recognized = source.candidate_recognized;
            current.media_info_is_target = source.media_info_is_target;
            current.media_recognize_fail_count = source.media_recognize_fail_count;
            changed += 1;
        }
        if changed > 0 {
            self.save(snapshot, kind).await?;
        }
        Ok(changed)
    }
}
