//! 候选元数据与批次归属规划（Python `app/chain/transfer/request.py` 的 `_TransferCandidatePlanner`）。
//!
//! 生成最终整理顺序：主视频优先，同名字幕/音轨跟随并继承主视频元数据，开启附属文件同步时同媒体的附加文件
//! 与每个源目录一张封面也随主视频规划，剩余附加文件最后处理。

use std::collections::{HashMap, HashSet};

use mp_history::download_history::DownloadHistoryRow;
use mp_media::text::{py_str, truthy};
use mp_meta::{MetaInfo, ParseOptions, parse_metainfo_path};
use mp_naming::DirectoryHelper;
use mp_storage::{FileItem, LocalStorage};
use mp_subscribe::query::custom_words_by_source;
use sqlx::PgConnection;

use crate::candidates::{Candidate, ContinueCallback, list_files, resolve_download_history};
use crate::error::{FlowError, FlowResult};
use crate::files::{
    FileKey, FileRules, file_key, file_parent_key, is_blocked_by_exclude_words,
    is_recycle_or_hidden, is_same_media_meta, name_text, parent_of, path_text,
};
use crate::format::FormatParser;

/// `_get_subscribe_custom_words`：下载时保存的识别词快照（按换行拆分）；旧记录没有快照时按下载来源反查订阅。
///
/// # Errors
///
/// 数据库错误；此时不能当作没有识别词，否则会按偏移前的季集入库。
pub async fn subscribe_custom_words(
    conn: &mut PgConnection,
    history: Option<&DownloadHistoryRow>,
) -> FlowResult<Option<Vec<String>>> {
    let Some(history) = history else {
        return Ok(None);
    };
    if let Some(words) = history.custom_words.as_deref().filter(|w| !w.is_empty()) {
        return Ok(Some(words.split('\n').map(str::to_owned).collect()));
    }
    let source = history.note.as_ref().and_then(|note| note.get("source"));
    let Some(source) = source.filter(|source| truthy(Some(source))) else {
        return Ok(None);
    };
    custom_words_by_source(conn, &py_str(source))
        .await
        .map_err(|error| FlowError::Runtime(error.to_string()))
}

/// 候选规划上下文（一次整理请求内只读）。
pub struct CandidatePlanner<'a> {
    /// 显式元数据。
    pub meta: Option<&'a MetaInfo>,
    /// 手动指定的季。
    pub season: Option<i64>,
    /// 集数定位模板。
    pub formater: Option<&'a FormatParser>,
    /// 是否带有集数定位模板。
    pub has_template: bool,
    /// 整理屏蔽词。
    pub exclude_words: &'a [String],
    /// 显式下载 hash。
    pub download_hash: Option<&'a str>,
    /// 是否同步附属文件。
    pub sync_extra_files: bool,
    /// 请求根文件项。
    pub fileitem: &'a FileItem,
    /// 识别选项。
    pub parse_options: &'a ParseOptions,
    /// 扩展名规则。
    pub rules: &'a FileRules,
    /// 源存储。
    pub storage: &'a LocalStorage,
    /// 目录规则（共享下载根目录）。
    pub directories: &'a DirectoryHelper,
    /// 继续处理回调。
    pub continue_callback: ContinueCallback<'a>,
}

impl std::fmt::Debug for CandidatePlanner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CandidatePlanner").finish_non_exhaustive()
    }
}

/// 附加文件继承的元数据表。
pub type InheritedMeta = HashMap<FileKey, MetaInfo>;

impl CandidatePlanner<'_> {
    /// `_apply_meta_overrides`：手动季与集数定位模板覆盖。
    fn apply_overrides(&self, mut meta: MetaInfo, source_path: &str) -> FlowResult<MetaInfo> {
        if let Some(season) = self.season {
            meta.begin_season = Some(season);
        }
        if let Some(formater) = self.formater {
            let name = crate::files::base_name(source_path);
            let (begin, end, part) = formater.split_episode(&name, &meta)?;
            if begin.is_some() {
                meta.begin_episode = begin;
            }
            if part.is_some() {
                meta.part = part;
            }
            if end.is_some() {
                meta.end_episode = end;
            }
        }
        Ok(meta)
    }

    /// `_build_path_meta`。
    fn build_path_meta(&self, source_path: &str, words: Option<&[String]>) -> FlowResult<MetaInfo> {
        let meta = parse_metainfo_path(source_path, words, self.parse_options);
        self.apply_overrides(meta, source_path)
    }

    /// `_build_file_meta`。
    ///
    /// # Errors
    ///
    /// 集数限定无效时返回 [`FlowError::Format`]。
    pub fn build_file_meta(
        &self,
        fileitem: &FileItem,
        words: Option<&[String]>,
    ) -> FlowResult<Option<MetaInfo>> {
        let Some(path) = path_text(fileitem).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        match self.meta {
            Some(meta) => self.apply_overrides(meta.clone(), &path).map(Some),
            None => self.build_path_meta(&path, words).map(Some),
        }
    }

    /// `_build_file_context`：显式元数据优先，其次继承主视频，最后按路径与下载识别词解析。
    ///
    /// # Errors
    ///
    /// 同 [`Self::build_file_meta`]，或反查订阅时数据库出错。
    pub async fn build_file_context(
        &self,
        conn: &mut PgConnection,
        fileitem: &FileItem,
        history: Option<&DownloadHistoryRow>,
        inherited: Option<&MetaInfo>,
    ) -> FlowResult<Option<MetaInfo>> {
        if path_text(fileitem).is_none_or(|p| p.is_empty()) {
            return Ok(None);
        }
        if self.meta.is_some() {
            return self.build_file_meta(fileitem, None);
        }
        if let Some(inherited) = inherited {
            return Ok(Some(inherited.clone()));
        }
        let words = subscribe_custom_words(conn, history).await?;
        self.build_file_meta(fileitem, words.as_deref())
    }

    fn check(&self) -> FlowResult<()> {
        if let Some(callback) = self.continue_callback
            && !callback()
        {
            return Err(FlowError::Interrupted);
        }
        Ok(())
    }

    /// `_is_allowed_transfer_item`：单文件模式额外读取的附加文件沿用模板与屏蔽词。
    fn is_allowed_extra(&self, item: &FileItem) -> FlowResult<bool> {
        self.check()?;
        let Some(path) = path_text(item).filter(|p| !p.is_empty()) else {
            return Ok(false);
        };
        let name = item.name.as_ref().filter(|n| !n.is_empty()).map_or_else(
            || crate::files::base_name(&path),
            |n| n.to_string_lossy().into_owned(),
        );
        if self.has_template
            && let Some(formater) = self.formater
            && !formater.matches(&name)?
        {
            return Ok(false);
        }
        if is_recycle_or_hidden(&path) {
            return Ok(false);
        }
        Ok(!is_blocked_by_exclude_words(&path, self.exclude_words))
    }

    fn is_cover_candidate(&self, item: &FileItem) -> bool {
        self.sync_extra_files && FileRules::is_media_cover(item)
    }

    async fn main_meta(
        &self,
        conn: &mut PgConnection,
        main: &FileItem,
    ) -> FlowResult<Option<MetaInfo>> {
        let path = path_text(main).unwrap_or_default();
        let history =
            resolve_download_history(conn, self.directories, &path, false, self.download_hash)
                .await?;
        let words = subscribe_custom_words(conn, history.as_ref()).await?;
        self.build_file_meta(main, words.as_deref())
    }

    /// `_get_single_file_sibling_items`：单文件整理时读取父目录的主视频与附加文件。
    async fn single_file_siblings(
        &self,
        current: &FileItem,
    ) -> FlowResult<(Vec<FileItem>, Vec<Candidate>)> {
        let Some(path) = path_text(current) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let parent = FileItem {
            storage: current.storage.clone(),
            path: Some(parent_of(&path).into()),
            kind: Some("dir".into()),
            ..FileItem::default()
        };
        let Some(parent) = crate::candidates::get_item(self.storage, &parent).await else {
            return Ok((Vec::new(), Vec::new()));
        };
        let mut mains = Vec::new();
        let mut extras = Vec::new();
        for item in list_files(self.storage, &parent).await {
            if item.kind.as_deref() != Some("file") {
                continue;
            }
            if self.rules.is_media_file_ext(&item) {
                mains.push(item);
                continue;
            }
            if !(self.rules.is_subtitle(&item)
                || self.rules.is_audio(&item)
                || self.is_cover_candidate(&item))
            {
                continue;
            }
            if !self.is_allowed_extra(&item)? {
                continue;
            }
            extras.push((item, false));
        }
        Ok((mains, extras))
    }

    /// `_plan_file_items`：主视频优先，同名附加文件跟随，剩余附加文件最后处理。
    ///
    /// # Errors
    ///
    /// 取消、模板无效或数据库错误。
    #[allow(clippy::too_many_lines)]
    pub async fn plan_file_items(
        &self,
        conn: &mut PgConnection,
        items: Vec<Candidate>,
    ) -> FlowResult<(Vec<Candidate>, InheritedMeta)> {
        let mut inherited: InheritedMeta = HashMap::new();
        if items.is_empty() {
            return Ok((Vec::new(), inherited));
        }
        // `_build_directory_index`
        let mut mains_by_dir: HashMap<FileKey, Vec<FileItem>> = HashMap::new();
        let mut extras_by_dir: HashMap<FileKey, Vec<Candidate>> = HashMap::new();
        for (item, bluray) in &items {
            if item.kind.as_deref() != Some("file") {
                continue;
            }
            let dir_key = file_parent_key(item);
            if !bluray && self.rules.is_media_file_ext(item) {
                mains_by_dir.entry(dir_key).or_default().push(item.clone());
            } else if self.rules.is_subtitle(item)
                || self.rules.is_audio(item)
                || self.is_cover_candidate(item)
            {
                extras_by_dir
                    .entry(dir_key)
                    .or_default()
                    .push((item.clone(), *bluray));
            }
        }
        let mut main_items: Vec<Candidate> = Vec::new();
        for (item, bluray) in &items {
            if *bluray
                || (item.kind.as_deref() == Some("file") && self.rules.is_media_file_ext(item))
            {
                main_items.push((item.clone(), *bluray));
            }
        }
        let single_file_mode = items.len() == 1 && self.fileitem.kind.as_deref() == Some("file");
        if single_file_mode {
            let (current, current_bluray) = items[0].clone();
            if current.kind.as_deref() == Some("file") {
                let (sibling_mains, sibling_extras) = self.single_file_siblings(&current).await?;
                let dir_key = file_parent_key(&current);
                if !current_bluray && self.rules.is_media_file_ext(&current) {
                    main_items = vec![(current.clone(), current_bluray)];
                    mains_by_dir.insert(dir_key.clone(), vec![current.clone()]);
                    extras_by_dir.insert(dir_key, sibling_extras);
                } else if self.rules.is_subtitle(&current) || self.rules.is_audio(&current) {
                    let related = self.rules.related_main_file_key(&current, &sibling_mains);
                    let related_main = sibling_mains
                        .iter()
                        .find(|main| Some(file_key(main)) == related);
                    if let Some(main) = related_main
                        && let Some(meta) = self.main_meta(conn, main).await?
                    {
                        inherited.insert(file_key(&current), meta);
                    }
                    return Ok((items, inherited));
                }
            }
        }
        if main_items.is_empty() {
            let remaining = items
                .into_iter()
                .filter(|(item, _)| !FileRules::is_media_cover(item))
                .collect();
            return Ok((remaining, inherited));
        }
        let mut planned: Vec<Candidate> = Vec::new();
        let mut seen: HashSet<FileKey> = HashSet::new();
        let mut extra_meta_cache: HashMap<(String, Vec<String>), MetaInfo> = HashMap::new();
        let append = |planned: &mut Vec<Candidate>,
                      seen: &mut HashSet<FileKey>,
                      item: &FileItem,
                      bluray: bool|
         -> bool {
            if !seen.insert(file_key(item)) {
                return false;
            }
            planned.push((item.clone(), bluray));
            true
        };
        for (main, main_bluray) in &main_items {
            append(&mut planned, &mut seen, main, *main_bluray);
            if *main_bluray || !self.rules.is_media_file_ext(main) {
                continue;
            }
            let main_path = path_text(main).unwrap_or_default();
            let history = resolve_download_history(
                conn,
                self.directories,
                &main_path,
                *main_bluray,
                self.download_hash,
            )
            .await?;
            let words = subscribe_custom_words(conn, history.as_ref()).await?;
            let Some(main_meta) = self.build_file_meta(main, words.as_deref())? else {
                continue;
            };
            let dir_key = file_parent_key(main);
            let dir_mains = mains_by_dir
                .get(&dir_key)
                .cloned()
                .unwrap_or_else(|| vec![main.clone()]);
            let main_key = file_key(main);
            for (extra, extra_bluray) in extras_by_dir.get(&dir_key).cloned().unwrap_or_default() {
                let extra_key = file_key(&extra);
                if seen.contains(&extra_key) {
                    continue;
                }
                if self.is_cover_candidate(&extra) {
                    if dir_mains.first().map(file_key) == Some(main_key.clone())
                        && append(&mut planned, &mut seen, &extra, extra_bluray)
                    {
                        inherited.insert(extra_key, main_meta.clone());
                    }
                    continue;
                }
                if let Some(related) = self.rules.related_main_file_key(&extra, &dir_mains) {
                    if related == main_key && append(&mut planned, &mut seen, &extra, extra_bluray)
                    {
                        inherited.insert(extra_key, main_meta.clone());
                    }
                    continue;
                }
                if single_file_mode || !self.sync_extra_files {
                    continue;
                }
                let extra_path = crate::files::posix(&path_text(&extra).unwrap_or_default());
                let cache_key = (extra_path.clone(), words.clone().unwrap_or_default());
                let extra_meta = if let Some(found) = extra_meta_cache.get(&cache_key) {
                    found.clone()
                } else {
                    let cached_words = (!cache_key.1.is_empty()).then(|| cache_key.1.clone());
                    let parsed = self.build_path_meta(&extra_path, cached_words.as_deref())?;
                    extra_meta_cache.insert(cache_key, parsed.clone());
                    parsed
                };
                if !is_same_media_meta(&main_meta, &extra_meta) {
                    continue;
                }
                if append(&mut planned, &mut seen, &extra, extra_bluray) {
                    inherited.insert(extra_key, extra_meta);
                }
            }
        }
        // `_append_remaining_items`
        for (item, bluray) in &items {
            if FileRules::is_media_cover(item) && !inherited.contains_key(&file_key(item)) {
                continue;
            }
            append(&mut planned, &mut seen, item, *bluray);
        }
        Ok((planned, inherited))
    }
}

/// 文件名文本（日志用）。
#[must_use]
pub fn item_name(item: &FileItem) -> String {
    name_text(item)
}
