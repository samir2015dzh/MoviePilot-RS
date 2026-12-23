//! 把分集图写进媒体目录，与视频同名。
//!
//! 先确认视频看得见，再由它得到目录：目录从不新建。写入走本地存储的“临时文件加改名”。

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use mp_scrape::ScrapeStorage;
use mp_scrape::fetch::TempFile;
use mp_storage::fileitem::LOCAL;
use mp_storage::{FileItem, pathutil};
use tracing::{info, warn};

use crate::config::Config;
use crate::image::Image;

/// 当作同名图片的后缀。
const SUFFIXES: [&str; 4] = [".jpg", ".jpeg", ".png", ".webp"];

/// 图片要写到的位置。
#[derive(Debug)]
pub struct Target {
    folder: FileItem,
    /// 视频文件名去掉后缀。
    stem: OsString,
    /// 已有的同名图片的后缀。
    existing: Vec<&'static str>,
}

/// 由 Emby 的路径换算本机路径：按整段匹配，用最长的一条。第二项是命中的本机前缀。
fn mapped(path: &str, mappings: &[(String, String)]) -> (String, Option<String>) {
    for (source, target) in mappings {
        let Some(rest) = path.strip_prefix(source.as_str()) else {
            continue;
        };
        if rest.is_empty() || rest.starts_with('/') {
            return (format!("{target}{rest}"), Some(target.clone()));
        }
    }
    (path.to_owned(), None)
}

/// 绝对路径，而且没有 `.`、`..`。
fn is_plain(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && path.split('/').all(|part| part != "." && part != "..")
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

/// 解开符号链接之后，`folder` 是否还在 `root` 里。
async fn is_inside(folder: PathBuf, root: String) -> bool {
    let checked = tokio::task::spawn_blocking(move || {
        let folder = std::fs::canonicalize(folder)?;
        Ok::<_, std::io::Error>(folder.starts_with(std::fs::canonicalize(root)?))
    });
    matches!(checked.await, Ok(Ok(true)))
}

fn sibling(folder: &FileItem, stem: &OsString, rest: &str) -> PathBuf {
    let mut name = stem.clone();
    name.push(rest);
    pathutil::py_path(folder.path_os()).join(name)
}

/// 找到图片要写到的位置；`path` 是 Emby 记录的视频路径，`extensions` 是视频后缀。
///
/// # Errors
///
/// 看不见视频、路径不对，或者存储不是本地的。
pub async fn locate(
    storage: &dyn ScrapeStorage,
    config: &Config,
    extensions: &[String],
    path: Option<&str>,
) -> Result<Target, String> {
    if config.storage != LOCAL {
        return Err(format!("只能写入本地存储，不支持 {}", config.storage));
    }
    let path = path
        .filter(|path| !path.is_empty())
        .ok_or("媒体项没有路径")?;
    let (path, root) = mapped(path, &config.mappings);
    if !is_plain(&path) {
        return Err(format!("不是有效的本机路径：{path}"));
    }
    let suffix = Path::new(&path)
        .extension()
        .and_then(|suffix| suffix.to_str());
    let suffix = suffix.map(|suffix| format!(".{}", suffix.to_lowercase()));
    if !suffix.is_some_and(|suffix| {
        extensions
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&suffix))
    }) {
        return Err(format!("不是视频文件：{path}"));
    }
    let video = storage.get_file_item(LOCAL, Path::new(&path)).await;
    let video = video
        .filter(|video| video.has_path() && !video.is_dir())
        .ok_or_else(|| format!("看不见媒体文件，请检查路径映射：{path}"))?;
    let folder = storage.get_parent_item(&video).await;
    let folder = folder
        .filter(|folder| folder.has_path() && folder.is_dir())
        .ok_or_else(|| format!("看不见媒体文件所在的目录：{path}"))?;
    if let Some(root) = root
        && !is_inside(pathutil::py_path(folder.path_os()), root).await
    {
        return Err(format!("媒体文件不在映射的目录里：{path}"));
    }
    let stem = Path::new(&path).file_stem().unwrap_or_default().to_owned();
    let mut existing = Vec::new();
    for suffix in SUFFIXES {
        let image = sibling(&folder, &stem, suffix);
        if storage.get_file_item(LOCAL, &image).await.is_some() {
            existing.push(suffix);
        }
        let thumb = sibling(&folder, &stem, &format!("-thumb{suffix}"));
        if storage.get_file_item(LOCAL, &thumb).await.is_some() {
            warn!(
                "媒体目录另有 Thumb 图位的重复分集图，可自行删除：{}",
                thumb.display()
            );
        }
    }
    Ok(Target {
        folder,
        stem,
        existing,
    })
}

impl Target {
    /// 已有同名图片，而且不覆盖。
    #[must_use]
    pub fn is_taken(&self, overwrite: bool) -> bool {
        !self.existing.is_empty() && !overwrite
    }

    /// 写入图片。已有同名、后缀不同的图片时不写：两张并存时不知道 Emby 用哪张，也不删所有者的文件。
    ///
    /// # Errors
    ///
    /// 写入失败。
    pub async fn write(
        &self,
        storage: &dyn ScrapeStorage,
        temp_dir: &Path,
        image: &Image,
    ) -> Result<(), String> {
        if self.existing.iter().any(|suffix| *suffix != image.suffix) {
            info!(
                "已有同名但格式不同的分集图，不覆盖：{}",
                self.folder.as_path().display()
            );
            return Ok(());
        }
        let temp = TempFile::write(temp_dir, image.suffix, &image.bytes).await;
        let temp = temp.map_err(|error| format!("写入临时文件失败：{error}"))?;
        let mut name = self.stem.clone();
        name.push(image.suffix);
        let saved = storage.upload_file(&self.folder, temp.path(), &name).await;
        let saved = saved.ok_or_else(|| format!("分集图写入失败：{}", name.display()))?;
        info!("已保存图片：{}", saved.as_path().display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_match_whole_segments() {
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        let mappings = [
            pair("/media/links", "/data/links"),
            pair("/media", "/library"),
        ];
        let map = |path: &str| mapped(path, &mappings).0;
        assert_eq!(map("/media/a.mkv"), "/library/a.mkv");
        assert_eq!(map("/media/links/a.mkv"), "/data/links/a.mkv");
        assert_eq!(map("/media2/a.mkv"), "/media2/a.mkv");
        assert_eq!(map("/other/media/a.mkv"), "/other/media/a.mkv");
        assert_eq!(
            mapped("/media", &mappings),
            pair_some("/library", "/library")
        );
    }

    fn pair_some(path: &str, root: &str) -> (String, Option<String>) {
        (path.to_owned(), Some(root.to_owned()))
    }

    #[test]
    fn only_plain_absolute_paths() {
        assert!(is_plain("/media/a..b/.hidden/a.mkv"));
        for path in [
            "media/a.mkv",
            "",
            "/media/../etc/a.mkv",
            "/media/..",
            "/media/./a.mkv",
            "C:\\a.mkv",
            "/a\0.mkv",
        ] {
            assert!(!is_plain(path), "{path:?}");
        }
    }
}
