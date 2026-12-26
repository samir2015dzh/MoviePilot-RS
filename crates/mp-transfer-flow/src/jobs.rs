//! 进程内整理作业视图（Python `app/application/transfer/jobs.py` 的 `JobManager`）。
//!
//! 按媒体身份与季（未识别时按解析名称与季，没有元数据时按源文件）聚合任务；只维护内存视图与状态，
//! 不读写持久任务。整理队列页面（`/transfer/queue/page`）由 [`JobView::list_jobs_page`] 投影。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_storage::FileItem;
use serde_json::{Map, Value, json};

use crate::files::{FileKey, name_text, path_text, posix};

/// 作业身份。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JobId {
    /// `((media_source, media_id), season)`；没有媒体时身份为 `None`。
    Media(Option<(Option<String>, Option<String>)>, Option<i64>),
    /// `(meta.name, begin_season)`。
    Meta(String, Option<i64>),
    /// `("file", file_key)`。
    File(Option<FileKey>),
}

/// 作业视图需要的任务字段。
#[derive(Debug, Clone, Copy)]
pub struct JobTaskRef<'a> {
    /// 源文件。
    pub fileitem: &'a FileItem,
    /// 元数据。
    pub meta: Option<&'a MetaInfo>,
    /// 媒体信息。
    pub media: Option<&'a MediaInfo>,
    /// 下载器。
    pub downloader: Option<&'a str>,
    /// 下载 hash。
    pub download_hash: Option<&'a str>,
    /// 发起用户（移动整理后下载器清理失败的通知对象）。
    pub username: Option<&'a str>,
    /// 目标目录配置中的下载目录（移动整理后判断源空目录是否位于挂载盘）。
    pub download_path: Option<&'a str>,
}

/// 作业中的一个任务（`TransferJobTask`）。
#[derive(Debug, Clone)]
pub struct JobTask {
    /// 源文件。
    pub fileitem: FileItem,
    /// 元数据。
    pub meta: Option<MetaInfo>,
    /// 状态（`waiting`/`running`/`completed`/`failed`）。
    pub state: String,
    /// 下载器。
    pub downloader: Option<String>,
    /// 下载 hash。
    pub download_hash: Option<String>,
    /// 发起用户。
    pub username: Option<String>,
    /// 目标目录配置中的下载目录（`target_directory.download_path`）。
    pub download_path: Option<String>,
}

/// 作业创建时的媒体来源（`__get_media` 的输入；完整 `GET /transfer/queue` 据此投影 `TransferJob.media`）。
#[derive(Debug, Clone)]
pub enum JobOrigin {
    /// 已识别的媒体信息。
    Media(Box<MediaInfo>),
    /// 未识别时的元数据。
    Meta(Box<MetaInfo>),
    /// 没有元数据时的源文件名称。
    File(Option<String>),
}

impl JobOrigin {
    fn of(task: &JobTaskRef<'_>) -> Self {
        match (task.media, task.meta) {
            (Some(media), _) => Self::Media(Box::new(media.clone())),
            (None, Some(meta)) => Self::Meta(Box::new(meta.clone())),
            (None, None) => Self::File(
                task.fileitem
                    .name
                    .as_ref()
                    .map(|_| name_text(task.fileitem)),
            ),
        }
    }
}

/// 作业（`TransferJob`）。
#[derive(Debug, Clone)]
pub struct Job {
    /// 队列页面展示的媒体摘要（`TransferQueueMediaData`）。
    pub media: Map<String, Value>,
    /// 作业创建时的媒体来源。
    pub origin: JobOrigin,
    /// 季号。
    pub season: Option<i64>,
    /// 任务列表。
    pub tasks: Vec<JobTask>,
}

#[derive(Debug, Default)]
struct State {
    jobs: IndexMap<JobId, Job>,
    season_episodes: HashMap<JobId, Vec<i64>>,
    meta_to_media: HashMap<JobId, HashSet<JobId>>,
    changed_at: HashMap<FileKey, f64>,
    active: HashSet<FileKey>,
}

/// 单调时钟（秒；Python `jobs.monotonic`）。
pub type JobClock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// 作业视图（`JobManager`）。
pub struct JobView {
    state: Mutex<State>,
    clock: JobClock,
}

impl std::fmt::Debug for JobView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobView").finish_non_exhaustive()
    }
}

impl Default for JobView {
    fn default() -> Self {
        let origin = std::time::Instant::now();
        Self::with_clock(Arc::new(move || origin.elapsed().as_secs_f64()))
    }
}

/// `__get_file_key`：缺少路径时为 `None`。
fn job_file_key(item: &FileItem) -> Option<FileKey> {
    let path = path_text(item).filter(|p| !p.is_empty())?;
    let normalized = posix(&path.replace('\\', "/"));
    let trimmed = normalized.trim_end_matches('/');
    Some((
        item.storage
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".into()),
        if trimmed.is_empty() {
            "/".into()
        } else {
            trimmed.into()
        },
    ))
}

fn meta_id(task: &JobTaskRef<'_>) -> JobId {
    match task.meta {
        Some(meta) => JobId::Meta(meta.name(), meta.begin_season),
        None => JobId::File(job_file_key(task.fileitem)),
    }
}

fn media_id(media: Option<&MediaInfo>, season: Option<i64>) -> JobId {
    JobId::Media(
        media.map(|m| {
            (
                m.media_source().map(str::to_owned),
                m.media_id().map(str::to_owned),
            )
        }),
        season,
    )
}

pub(crate) fn job_id(task: &JobTaskRef<'_>) -> JobId {
    if task.media.is_some() {
        return media_id(task.media, task.meta.and_then(|m| m.begin_season));
    }
    meta_id(task)
}

fn text_value(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(other) => Value::String(other.to_string()),
    }
}

fn list_value(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Array(items)) if !items.is_empty() => Value::Array(items.clone()),
        _ => json!([]),
    }
}

/// `__get_media` + `_queue_media_snapshot`：队列页面的媒体摘要。
fn media_snapshot(task: &JobTaskRef<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(media) = task.media {
        let dict = mp_transfer::snapshot::media_to_dict(media);
        out.insert("media_source".into(), text_value(dict.get("media_source")));
        out.insert("media_id".into(), text_value(dict.get("media_id")));
        out.insert("title".into(), text_value(dict.get("title")));
        out.insert("title_year".into(), text_value(dict.get("title_year")));
        out.insert("year".into(), text_value(dict.get("year")));
        out.insert("poster_path".into(), text_value(dict.get("poster_path")));
        out.insert(
            "episode_run_time".into(),
            list_value(dict.get("episode_run_time")),
        );
        out.insert(
            "origin_country".into(),
            list_value(dict.get("origin_country")),
        );
        return out;
    }
    let (title, year, title_year) = match task.meta {
        None => {
            let name = task
                .fileitem
                .name
                .as_ref()
                .map_or(Value::Null, |_| Value::String(name_text(task.fileitem)));
            (name.clone(), Value::Null, name)
        }
        Some(meta) => {
            let name = meta.name();
            let year = meta.year.clone();
            let title_year = format!("{name} ({})", year.as_deref().unwrap_or("None"));
            (
                Value::String(name),
                year.map_or(Value::Null, Value::String),
                Value::String(title_year),
            )
        }
    };
    out.insert("media_source".into(), Value::Null);
    out.insert("media_id".into(), Value::Null);
    out.insert("title".into(), title);
    out.insert("title_year".into(), title_year);
    out.insert("year".into(), year);
    out.insert("poster_path".into(), Value::Null);
    out.insert("episode_run_time".into(), json!([]));
    out.insert("origin_country".into(), json!([]));
    out
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "completed" | "failed")
}

impl State {
    fn is_job_done(&self, id: &JobId) -> bool {
        self.jobs
            .get(id)
            .is_none_or(|job| job.tasks.iter().all(|t| is_terminal(&t.state)))
    }

    fn pop_job(&mut self, id: &JobId) {
        let job = self.jobs.shift_remove(id);
        self.season_episodes.remove(id);
        if let Some(job) = job {
            for task in &job.tasks {
                if let Some(key) = job_file_key(&task.fileitem) {
                    self.changed_at.remove(&key);
                    self.active.remove(&key);
                }
            }
        }
    }

    fn remove_task(
        &mut self,
        item: &FileItem,
        preserve_execution: bool,
        finished_only: bool,
    ) -> Option<(JobTask, JobId)> {
        let key = job_file_key(item)?;
        let ids: Vec<JobId> = self.jobs.keys().cloned().collect();
        for id in ids {
            let Some(job) = self.jobs.get_mut(&id) else {
                continue;
            };
            let Some(position) = job
                .tasks
                .iter()
                .position(|t| job_file_key(&t.fileitem).as_ref() == Some(&key))
            else {
                continue;
            };
            if finished_only
                && (!is_terminal(&job.tasks[position].state) || self.active.contains(&key))
            {
                return None;
            }
            let task = job.tasks.remove(position);
            let empty = job.tasks.is_empty();
            self.changed_at.remove(&key);
            if !preserve_execution {
                self.active.remove(&key);
            }
            if empty {
                self.jobs.shift_remove(&id);
                self.season_episodes.remove(&id);
            }
            if let Some(episodes) = self.season_episodes.get_mut(&id) {
                let remove: HashSet<i64> = task
                    .meta
                    .as_ref()
                    .map(MetaInfo::episode_list)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                episodes.retain(|e| !remove.contains(e));
            }
            return Some((task, id));
        }
        None
    }

    /// `__remove_done_job_groups`：清理已进入终态的独立作业或关联作业组。
    fn remove_done_job_groups(&mut self, ids: HashSet<JobId>) {
        let mut candidates = ids;
        let metas: Vec<JobId> = self.meta_to_media.keys().cloned().collect();
        for meta in metas {
            let Some(medias) = self.meta_to_media.get(&meta) else {
                continue;
            };
            let mut related: HashSet<JobId> = medias.clone();
            related.insert(meta.clone());
            if related.is_disjoint(&candidates) {
                continue;
            }
            if related.iter().all(|id| self.is_job_done(id)) {
                for id in &related {
                    self.pop_job(id);
                }
                self.meta_to_media.remove(&meta);
                candidates.retain(|id| !related.contains(id));
            }
        }
        let referenced: HashSet<JobId> = self
            .meta_to_media
            .iter()
            .flat_map(|(meta, medias)| std::iter::once(meta).chain(medias))
            .cloned()
            .collect();
        for id in candidates {
            if !referenced.contains(&id) && self.is_job_done(&id) {
                self.pop_job(&id);
            }
        }
    }

    fn set_state(&mut self, task: &JobTaskRef<'_>, state: &str, now: f64) -> Option<JobId> {
        let id = job_id(task);
        let job = self.jobs.get_mut(&id)?;
        if let Some(t) = job.tasks.iter_mut().find(|t| t.fileitem == *task.fileitem) {
            state.clone_into(&mut t.state);
            if let Some(key) = job_file_key(&t.fileitem) {
                self.changed_at.insert(key, now);
            }
        }
        Some(id)
    }
}

impl JobView {
    /// 新建空视图。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定单调时钟（契约回放用）。
    #[must_use]
    pub fn with_clock(clock: JobClock) -> Self {
        Self {
            state: Mutex::new(State::default()),
            clock,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add_locked(state: &mut State, task: &JobTaskRef<'_>, task_state: &str, now: f64) -> bool {
        let Some(key) = job_file_key(task.fileitem) else {
            return false;
        };
        let id = job_id(task);
        if state.changed_at.contains_key(&key) {
            tracing::debug!("任务 {} 已存在，跳过重复添加", name_text(task.fileitem));
            return false;
        }
        let entry = JobTask {
            fileitem: task.fileitem.clone(),
            meta: task.meta.cloned(),
            state: task_state.to_owned(),
            downloader: task.downloader.map(str::to_owned),
            download_hash: task.download_hash.map(str::to_owned),
            username: task.username.map(str::to_owned),
            download_path: task.download_path.map(str::to_owned),
        };
        if let Some(job) = state.jobs.get_mut(&id) {
            job.tasks.push(entry);
        } else {
            state.jobs.insert(
                id.clone(),
                Job {
                    media: media_snapshot(task),
                    origin: JobOrigin::of(task),
                    season: task.meta.and_then(|m| m.begin_season),
                    tasks: vec![entry],
                },
            );
        }
        state.changed_at.insert(key, now);
        let episodes = task.meta.map(MetaInfo::episode_list).unwrap_or_default();
        match state.season_episodes.get_mut(&id) {
            Some(existing) if !existing.is_empty() => {
                let merged: BTreeSet<i64> = existing.iter().copied().chain(episodes).collect();
                *existing = merged.into_iter().collect();
            }
            _ => {
                state.season_episodes.insert(id, episodes);
            }
        }
        true
    }

    /// `add_task`：登记任务；同一源文件已在任一作业中时返回假。
    pub fn add_task(&self, task: &JobTaskRef<'_>, task_state: &str) -> bool {
        Self::add_locked(&mut self.lock(), task, task_state, (self.clock)())
    }

    /// `migrate_task`：识别后把任务迁入媒体作业，保留原状态与执行标记。
    pub fn migrate_task(&self, task: &JobTaskRef<'_>) -> bool {
        let removed = self.lock().remove_task(task.fileitem, true, false);
        let previous_state = removed
            .as_ref()
            .map_or_else(|| "waiting".to_owned(), |(t, _)| t.state.clone());
        if !self.add_task(task, &previous_state) {
            return false;
        }
        if let Some((_, source_id)) = removed
            && task.media.is_some()
            && task.meta.is_some()
        {
            let meta = meta_id(task);
            let media = job_id(task);
            if source_id == meta && media != meta {
                self.lock()
                    .meta_to_media
                    .entry(meta)
                    .or_default()
                    .insert(media);
            }
        }
        true
    }

    /// `start_execution`。
    pub fn start_execution(&self, item: &FileItem) {
        if let Some(key) = job_file_key(item) {
            self.lock().active.insert(key);
        }
    }

    /// `finish_execution`。
    pub fn finish_execution(&self, item: &FileItem) {
        if let Some(key) = job_file_key(item) {
            self.lock().active.remove(&key);
        }
    }

    /// `running_task`。
    pub fn running_task(&self, task: &JobTaskRef<'_>) {
        self.lock().set_state(task, "running", (self.clock)());
    }

    /// `finish_task`。
    pub fn finish_task(&self, task: &JobTaskRef<'_>) {
        self.lock().set_state(task, "completed", (self.clock)());
    }

    /// `fail_task`。
    pub fn fail_task(&self, task: &JobTaskRef<'_>) {
        let mut state = self.lock();
        if let Some(id) = state.set_state(task, "failed", (self.clock)())
            && let Some(episodes) = state.season_episodes.get_mut(&id)
        {
            let remove: HashSet<i64> = task
                .meta
                .map(MetaInfo::episode_list)
                .unwrap_or_default()
                .into_iter()
                .collect();
            episodes.retain(|e| !remove.contains(e));
        }
    }

    /// `fail_unfinished_task`：把同一源文件的非终态任务标为失败。
    pub fn fail_unfinished_task(&self, item: &FileItem) {
        let Some(key) = job_file_key(item) else {
            return;
        };
        let now = (self.clock)();
        let mut guard = self.lock();
        let state = &mut *guard;
        for (id, job) in &mut state.jobs {
            if let Some(task) = job
                .tasks
                .iter_mut()
                .find(|t| job_file_key(&t.fileitem).as_ref() == Some(&key))
            {
                if !is_terminal(&task.state) {
                    task.state = "failed".into();
                    state.changed_at.insert(key.clone(), now);
                    if let Some(episodes) = state.season_episodes.get_mut(id) {
                        let remove: HashSet<i64> = task
                            .meta
                            .as_ref()
                            .map(MetaInfo::episode_list)
                            .unwrap_or_default()
                            .into_iter()
                            .collect();
                        episodes.retain(|e| !remove.contains(e));
                    }
                }
                return;
            }
        }
    }

    /// `remove_task`：按源文件移除任务；`finished_only` 时只移除已退出执行的终态任务。
    pub fn remove_task(&self, item: &FileItem, finished_only: bool) -> Option<JobTask> {
        self.lock()
            .remove_task(item, false, finished_only)
            .map(|(task, _)| task)
    }

    /// `try_remove_job`：关联作业全部终态时整体移除。
    pub fn try_remove_job(&self, task: &JobTaskRef<'_>) {
        let mut state = self.lock();
        let meta = meta_id(task);
        let media = media_id(task.media, task.meta.and_then(|m| m.begin_season));
        let mut related: HashSet<JobId> =
            state.meta_to_media.get(&meta).cloned().unwrap_or_default();
        if task.media.is_some() {
            related.insert(media);
        }
        let meta_done = state.is_job_done(&meta);
        let media_done = related.iter().all(|id| state.is_job_done(id));
        if meta_done && media_done {
            let mut remove = related;
            remove.insert(meta.clone());
            remove.insert(job_id(task));
            for id in &remove {
                state.pop_job(id);
            }
            state.meta_to_media.remove(&meta);
        }
    }

    /// `is_finished`：作业已全部终态且有成功记录。
    pub fn is_finished(&self, task: &JobTaskRef<'_>) -> bool {
        let state = self.lock();
        let meta = meta_id(task);
        let media = media_id(task.media, task.meta.and_then(|m| m.begin_season));
        let meta_finished = state.is_job_done(&meta);
        let media_finished = state.jobs.get(&media).is_none_or(|job| {
            job.tasks.iter().all(|t| is_terminal(&t.state))
                && job.tasks.iter().any(|t| t.state == "completed")
        });
        meta_finished && media_finished
    }

    /// `get_all_torrent_hashes`。
    pub fn torrent_hashes(&self) -> BTreeSet<Option<String>> {
        self.lock()
            .jobs
            .values()
            .flat_map(|job| job.tasks.iter().map(|t| t.download_hash.clone()))
            .collect()
    }

    /// `is_torrent_done`。
    pub fn is_torrent_done(&self, download_hash: &str) -> bool {
        !self.lock().jobs.values().any(|job| {
            job.tasks.iter().any(|t| {
                t.download_hash.as_deref() == Some(download_hash) && !is_terminal(&t.state)
            })
        })
    }

    /// `is_torrent_success`：同一种子的任务（跨作业）全部成功。
    pub fn is_torrent_success(&self, download_hash: &str) -> bool {
        !self.lock().jobs.values().any(|job| {
            job.tasks.iter().any(|t| {
                t.download_hash.as_deref() == Some(download_hash) && t.state != "completed"
            })
        })
    }

    /// `is_success`：任务所属的元数据作业与媒体作业全部成功（不存在的作业视为成功）。
    pub fn is_success(&self, task: &JobTaskRef<'_>) -> bool {
        let state = self.lock();
        let all_completed = |id: &JobId| {
            state
                .jobs
                .get(id)
                .is_none_or(|job| job.tasks.iter().all(|t| t.state == "completed"))
        };
        all_completed(&meta_id(task))
            && all_completed(&media_id(
                task.media,
                task.meta.and_then(|m| m.begin_season),
            ))
    }

    /// `success_tasks`：媒体作业中所有成功的任务。
    pub fn success_tasks(&self, media: Option<&MediaInfo>, season: Option<i64>) -> Vec<JobTask> {
        self.lock()
            .jobs
            .get(&media_id(media, season))
            .map(|job| {
                job.tasks
                    .iter()
                    .filter(|t| t.state == "completed")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `season_episodes`：媒体作业的集数清单。
    pub fn season_episodes(&self, media: Option<&MediaInfo>, season: Option<i64>) -> Vec<i64> {
        let id = media_id(media, season);
        let episodes = self.lock().season_episodes.get(&id).cloned();
        episodes.unwrap_or_default()
    }

    /// `total`。
    pub fn total(&self) -> usize {
        self.lock().jobs.values().map(|job| job.tasks.len()).sum()
    }

    /// `pending_total`：未到终态的任务数。
    pub fn pending_total(&self) -> usize {
        self.lock()
            .jobs
            .values()
            .flat_map(|job| &job.tasks)
            .filter(|t| !is_terminal(&t.state))
            .count()
    }

    /// `expire_stale_running_tasks`：把外部接管后长期无状态心跳的运行中任务标为失败并清理作业视图。
    ///
    /// 主程序整理线程仍在直接执行的任务不会被清理；`timeout_seconds` 小于等于 0 时禁用。返回已失活任务的源
    /// 文件与无心跳秒数。
    pub fn expire_stale_running_tasks(&self, timeout_seconds: i64) -> Vec<(FileItem, i64)> {
        if timeout_seconds <= 0 {
            return Vec::new();
        }
        let now = (self.clock)();
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut expired = Vec::new();
        let mut affected = HashSet::new();
        for (id, job) in &mut state.jobs {
            for task in &mut job.tasks {
                let Some(key) = job_file_key(&task.fileitem) else {
                    continue;
                };
                if task.state != "running" || state.active.contains(&key) {
                    continue;
                }
                let updated = state.changed_at.get(&key).copied().unwrap_or(now);
                let elapsed = now - updated;
                #[allow(clippy::cast_precision_loss)]
                if elapsed < timeout_seconds as f64 {
                    continue;
                }
                #[allow(clippy::cast_possible_truncation)]
                let inactive = elapsed as i64;
                "failed".clone_into(&mut task.state);
                state.changed_at.insert(key, now);
                if let Some(episodes) = state.season_episodes.get_mut(id) {
                    let remove: HashSet<i64> = task
                        .meta
                        .as_ref()
                        .map(MetaInfo::episode_list)
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
                    episodes.retain(|e| !remove.contains(e));
                }
                expired.push((task.fileitem.clone(), inactive));
                affected.insert(id.clone());
            }
        }
        state.remove_done_job_groups(affected);
        expired
    }

    /// `clear_non_running_tasks`：移除没有在直接执行的全部任务，返回其中未到终态的数量。
    ///
    /// `running` 另外指明已被 worker 取走、但还没登记开始执行的任务，同样保留。
    pub fn clear_non_running_tasks(&self, running: impl Fn(&FileItem) -> bool) -> usize {
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut waiting = 0;
        let ids: Vec<JobId> = state.jobs.keys().cloned().collect();
        for id in ids {
            let Some(job) = state.jobs.get_mut(&id) else {
                continue;
            };
            let mut episodes: HashSet<i64> = HashSet::new();
            let (active, changed_at) = (&state.active, &mut state.changed_at);
            job.tasks.retain(|task| {
                let key = job_file_key(&task.fileitem);
                if key.as_ref().is_some_and(|key| active.contains(key)) || running(&task.fileitem) {
                    return true;
                }
                if !is_terminal(&task.state) {
                    waiting += 1;
                }
                if let Some(key) = key {
                    changed_at.remove(&key);
                }
                episodes.extend(
                    task.meta
                        .as_ref()
                        .map(MetaInfo::episode_list)
                        .unwrap_or_default(),
                );
                false
            });
            if job.tasks.is_empty() {
                state.jobs.shift_remove(&id);
                state.season_episodes.remove(&id);
            } else if let Some(kept) = state.season_episodes.get_mut(&id) {
                kept.retain(|episode| !episodes.contains(episode));
            }
        }
        let jobs = &state.jobs;
        state.meta_to_media.retain(|_, medias| {
            medias.retain(|media| jobs.contains_key(media));
            !medias.is_empty()
        });
        waiting
    }

    /// `list_jobs`。
    pub fn list_jobs(&self) -> Vec<Job> {
        self.lock().jobs.values().cloned().collect()
    }

    /// `list_jobs_page`：按扁平任务窗口构造轻量队列视图。
    ///
    /// # Errors
    ///
    /// 页码或数量不是正数时返回提示。
    pub fn list_jobs_page(&self, page: i64, count: i64) -> Result<(Vec<Value>, i64), String> {
        if page < 1 || count < 1 {
            return Err("队列分页参数必须为正数".into());
        }
        let state = self.lock();
        let hint = i64::try_from(state.changed_at.len()).unwrap_or(i64::MAX);
        let total_hint = (hint > 0).then_some(hint);
        let start = (page - 1).saturating_mul(count);
        let end = start.saturating_add(count);
        let mut selected = Vec::new();
        let mut total: i64 = 0;
        for job in state.jobs.values() {
            let len = i64::try_from(job.tasks.len()).unwrap_or(i64::MAX);
            let job_start = total;
            total += len;
            if job_start >= end {
                if total_hint.is_some() {
                    break;
                }
                continue;
            }
            if total <= start {
                continue;
            }
            let task_start = usize::try_from((start - job_start).max(0)).unwrap_or(0);
            let task_end = usize::try_from(len.min(end - job_start)).unwrap_or(0);
            if task_start < task_end {
                let tasks: Vec<Value> = job.tasks[task_start..task_end]
                    .iter()
                    .map(|t| {
                        json!({
                            "fileitem": {
                                "path": path_text(&t.fileitem),
                                "storage": t.fileitem.storage,
                                "type": t.fileitem.kind,
                                "name": t.fileitem.name.as_ref().map(|n| n.to_string_lossy().into_owned()),
                                "size": t.fileitem.size,
                            },
                            "state": t.state,
                        })
                    })
                    .collect();
                selected.push(json!({
                    "media": job.media,
                    "season": job.season,
                    "tasks": tasks,
                }));
            }
        }
        Ok((selected, total_hint.unwrap_or(total)))
    }
}
