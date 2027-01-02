//! 下载源文件被删除后对下载任务的处理（Python `DownloadChain.download_file_deleted`）。
//!
//! 与 Python 的有意差异：任务里还有别的视频留在磁盘上时保留任务，只把删掉的文件设为不下载。Python 删掉一集就移除整个
//! 任务，其余集跟着停止做种。

use std::path::Path;

use mp_downloader::model::{DownloaderFile, DownloaderTorrent};
use serde_json::{Value, json};

use crate::runtime::DownloaderRuntime;

/// 任务里没有被删掉的视频与被删掉的文件编号。
#[derive(Debug, Default, PartialEq)]
struct Leftover {
    /// 仍在磁盘上的视频
    remaining: Vec<String>,
    /// 随 `src` 删掉的文件编号
    deleted: Vec<Value>,
}

/// 路径最后一段。
fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// `name` 有几段开头的目录（或整个路径）正是 `src` 的结尾。
fn overlap(src: &str, name: &str) -> usize {
    let ends = name.match_indices('/').map(|(at, _)| at);
    ends.chain([name.len()])
        .filter(|end| {
            let root = src.strip_suffix(&name[..*end]);
            root.is_some_and(|root| root.ends_with('/'))
        })
        .max()
        .unwrap_or(0)
}

/// 按任务的文件清单推算内容目录，找出还留在磁盘上的视频。
///
/// 清单里没有 `src` 时无从推算，返回 `None`。`extensions` 为小写的视频后缀（含点）。
fn leftover(
    src: &str,
    files: &[DownloaderFile],
    extensions: &[String],
    exists: impl Fn(&Path) -> bool,
) -> Option<Leftover> {
    let src = src.trim_end_matches('/');
    let end = files.iter().map(|file| overlap(src, &file.name)).max()?;
    let name = files.iter().find(|file| overlap(src, &file.name) == end)?;
    if end == 0 {
        return None;
    }
    let root = &src[..src.len() - end];
    let gone = &name.name[..end];
    let mut out = Leftover::default();
    for file in files {
        let inside = file.name.strip_prefix(gone);
        if inside.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
            out.deleted.extend(file.id.clone());
            continue;
        }
        let lower = file.name.to_lowercase();
        let video = extensions.iter().any(|suffix| lower.ends_with(suffix));
        let path = format!("{root}{}", file.name);
        if video && file.priority != Some(0) && exists(Path::new(&path)) {
            out.remaining.push(path);
        }
    }
    Some(out)
}

impl DownloaderRuntime {
    /// `_download_file_deleted`：下载源文件被删除时处理对应任务，不删文件。
    ///
    /// 任务里没有别的视频留在磁盘上时从查询到的下载器实例移除；还有的保留，只把删掉的文件设为不下载。`extensions` 为
    /// 视频后缀。返回应发出的 `DownloadDeleted` 事件载荷（`hash` 与移除的任务）；没有移除任务时为 `None`。查询到的任务
    /// 没有实例名时按默认实例处理。
    pub async fn download_file_deleted(
        &self,
        event_data: &Value,
        extensions: &[String],
    ) -> Option<Value> {
        let text = |key: &str| event_data.get(key).and_then(Value::as_str);
        let hash = text("hash").filter(|h| !h.is_empty())?.to_owned();
        let src = text("src").unwrap_or_default();
        let hashs = [hash.clone()];
        let torrents = self
            .list_torrents(None, Some(&hashs), None, false)
            .await
            .unwrap_or_default();
        if torrents.is_empty() {
            tracing::info!("没有在下载器中查询到 {hash} 对应的下载任务");
            return None;
        }
        let extensions: Vec<String> = extensions.iter().map(|e| e.to_lowercase()).collect();
        let mut removed: Vec<Value> = Vec::new();
        let mut handled: Vec<Option<String>> = Vec::new();
        for torrent in &torrents {
            let downloader = torrent.downloader.clone().filter(|d| !d.is_empty());
            if handled.contains(&downloader) {
                continue;
            }
            handled.push(downloader.clone());
            if self.keep_seeding(torrent, src, &extensions).await {
                continue;
            }
            tracing::warn!("检测到下载源文件被删除，删除下载任务（不含文件）：{hash}");
            self.remove_torrents(&hashs, false, downloader.as_deref())
                .await;
            removed.push(serde_json::to_value(torrent).unwrap_or(Value::Null));
        }
        (!removed.is_empty()).then(|| json!({ "hash": hash, "torrents": removed }))
    }

    /// 任务里还有别的视频留在磁盘上时保留任务，并把删掉的文件设为不下载，免得重新校验后又下回来。
    async fn keep_seeding(
        &self,
        torrent: &DownloaderTorrent,
        src: &str,
        extensions: &[String],
    ) -> bool {
        let content = torrent.content_path.as_deref().unwrap_or_default();
        // 删掉的就是任务的全部内容。
        if src.is_empty() || base_name(content) == base_name(src) {
            return false;
        }
        let Some(hash) = torrent.hash.as_deref().filter(|hash| !hash.is_empty()) else {
            return false;
        };
        let downloader = torrent.downloader.as_deref();
        let Some(files) = self.qbittorrent().torrent_files(hash, downloader).await else {
            return false;
        };
        let exists = |path: &Path| path.try_exists().unwrap_or(true);
        let Some(left) = leftover(src, &files, extensions, exists) else {
            return false;
        };
        if left.remaining.is_empty() {
            return false;
        }
        tracing::info!(
            "下载源文件被删除，任务 {hash} 还有 {} 个视频在做种，保留任务",
            left.remaining.len()
        );
        if !left.deleted.is_empty() && !self.skip_files(hash, &left.deleted, downloader).await {
            tracing::warn!("没能把删掉的文件设为不下载，任务 {hash} 重新校验后可能再次下载它");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(names: &[&str]) -> Vec<DownloaderFile> {
        let file = |(id, name): (usize, &&str)| DownloaderFile {
            id: Some(json!(id)),
            name: (*name).to_owned(),
            size: None,
            priority: Some(1),
            progress: Some(1.0),
        };
        names.iter().enumerate().map(file).collect()
    }

    #[test]
    fn remaining_videos_are_found_from_the_file_list() {
        let extensions = [".mkv".to_owned(), ".m2ts".to_owned()];
        let find = |src: &str, names: &[&str], exists: fn(&Path) -> bool| {
            leftover(src, &files(names), &extensions, exists)
                .map(|left| (left.remaining, left.deleted))
        };
        let show = ["Show/E01.mkv", "Show/E02.MKV", "Show/E02.nfo"];
        let (remaining, deleted) = find("/d/tv/Show/E01.mkv", &show, |_| true).unwrap();
        assert_eq!(remaining, ["/d/tv/Show/E02.MKV"]);
        assert_eq!(deleted, [json!(0)]);
        // 其余视频也不在了，只剩说明文件。
        let (remaining, _) = find("/d/tv/Show/E01.mkv", &show, |p| p.ends_with("E02.nfo")).unwrap();
        assert!(remaining.is_empty());
        // 删掉的是合集里的一张原盘。
        let discs = [
            "Box/D1/BDMV/1.m2ts",
            "Box/D1/BDMV/2.m2ts",
            "Box/D2/BDMV/1.m2ts",
        ];
        let (remaining, deleted) = find("/d/Box/D1/", &discs, |_| true).unwrap();
        assert_eq!(remaining, ["/d/Box/D2/BDMV/1.m2ts"]);
        assert_eq!(deleted, [json!(0), json!(1)]);
        // 只有名字的一部分相同不算，对不上时不推算。
        assert_eq!(find("/d/tv/MyShow/E09.mkv", &show, |_| true), None);
        assert_eq!(find("/d/Show/E01.mkv", &[], |_| true), None);
        // 没有选中下载的文件不算。
        let mut skipped = files(&show);
        skipped[1].priority = Some(0);
        let left = leftover("/d/Show/E01.mkv", &skipped, &extensions, |_| true).unwrap();
        assert!(left.remaining.is_empty());
    }
}
