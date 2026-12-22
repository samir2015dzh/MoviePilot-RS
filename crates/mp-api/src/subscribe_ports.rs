//! 订阅完成、候选提交与文件明细用到的下载链、媒体库查询（工单 #80）。

use std::collections::HashMap;
use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_config::Settings;
use mp_download::batch::{
    BatchHooks, BatchOutcome, SubmitterBatch, batch_download as run_batch_download,
    candidate_cooldowns,
};
use mp_download::pending::PendingReconciliationResult;
use mp_download::submission::{DownloadContext, DownloadSubmitter};
use mp_history::download_failure::DownloadFailureSnapshot;
use mp_history::download_pending::DownloadPendingSnapshot;
use mp_library::LibraryExistence;
use mp_meta::MetaInfo;
use mp_recognize::MediaInfo;
use mp_search::ports::PgSearchConfig;
use mp_subscribe::chain::{DownloadBatch, MediaRequest, SubscriptionDownloads};
use mp_subscribe::files::{FileSources, LibraryFile, ServerMedia};
use mp_subscribe::lookup::BoxFuture;
use mp_subscribe::{SubscribeError, SubscribeResult};
use serde_json::Value;

use crate::AppState;
use crate::recognize::{MediaRecognizer, MetaQuery};
use crate::response::ApiError;

/// 批量下载的排序与停止标志。资源选择事件只供插件使用，保持缺省的不替换。
pub(crate) struct ApiBatchHooks {
    state: AppState,
    config: PgSearchConfig,
}

impl ApiBatchHooks {
    /// 排序读取当前系统配置，搜索停止时批量下载随之停止。
    pub(crate) fn new(state: &AppState, service: &AuthService) -> Self {
        Self {
            state: state.clone(),
            config: PgSearchConfig(service.pool().clone()),
        }
    }
}

impl BatchHooks for ApiBatchHooks {
    /// 排序配置或站点上传量读不到时返回空列表：无法判断优先级，本轮不下载（Python 抛出异常，同样不下载）。
    fn sort_contexts(&self, contexts: Vec<DownloadContext>) -> BoxFuture<'_, Vec<DownloadContext>> {
        Box::pin(async move {
            mp_search::sort_contexts(&self.config, contexts)
                .await
                .unwrap_or_else(|error| {
                    tracing::error!("候选资源排序失败，本轮不下载：{error}");
                    Vec::new()
                })
        })
    }

    fn is_stopped(&self) -> bool {
        self.state
            .search
            .get()
            .is_some_and(|search| search.stop.is_stopped())
    }
}

/// 以单个下载提交链实现的订阅下载端口。
pub struct SubmitterDownloads {
    submitter: Arc<DownloadSubmitter>,
    batch: SubmitterBatch,
}

impl SubmitterDownloads {
    /// 组合；排序读取当前系统配置，搜索停止时批量下载随之停止。
    #[must_use]
    pub fn new(state: &AppState, service: &AuthService, submitter: Arc<DownloadSubmitter>) -> Self {
        let hooks = ApiBatchHooks::new(state, service);
        Self {
            batch: SubmitterBatch::new(Arc::clone(&submitter), Arc::new(hooks)),
            submitter,
        }
    }
}

impl SubscriptionDownloads for SubmitterDownloads {
    fn reconcile_pending<'a>(
        &'a self,
        target_keys: Option<&'a [String]>,
        subscription_id: Option<i64>,
    ) -> BoxFuture<'a, SubscribeResult<PendingReconciliationResult>> {
        Box::pin(async move {
            self.submitter
                .reconcile_pending_downloads(target_keys, subscription_id)
                .await
                .map_err(|error| SubscribeError::Download(error.to_string()))
        })
    }

    fn list_pending<'a>(
        &'a self,
        target_keys: &'a [String],
    ) -> BoxFuture<'a, Vec<DownloadPendingSnapshot>> {
        Box::pin(
            self.submitter
                .list_pending_downloads(Some(target_keys), None),
        )
    }

    fn clear_pending<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.submitter
                .clear_pending_downloads_for_media(Some(media))
                .await;
        })
    }

    fn cooldowns<'a>(
        &'a self,
        contexts: &'a [DownloadContext],
        source: &'a str,
        downloader: Option<&'a str>,
    ) -> BoxFuture<'a, HashMap<String, DownloadFailureSnapshot>> {
        Box::pin(candidate_cooldowns(
            &self.batch,
            contexts,
            Some(source),
            downloader,
        ))
    }

    fn batch_download<'a>(
        &'a self,
        batch: DownloadBatch<'a>,
    ) -> BoxFuture<'a, SubscribeResult<BatchOutcome>> {
        Box::pin(async move {
            run_batch_download(
                &self.batch,
                batch.contexts,
                Some(batch.no_exists),
                batch.options,
                Some(batch.governance),
                batch.allowed_episodes,
            )
            .await
            .map_err(|error| SubscribeError::Download(error.to_string()))
        })
    }
}

/// 文件明细的来源：识别服务、本地媒体库与媒体服务器。
pub(crate) struct ApiFileSources {
    recognizer: Arc<dyn MediaRecognizer>,
    library: LibraryExistence,
    settings: Settings,
}

impl ApiFileSources {
    /// 按当前配置组合。
    pub(crate) async fn compose(
        state: &AppState,
        service: &Arc<AuthService>,
    ) -> Result<Self, ApiError> {
        Ok(Self {
            recognizer: state.recognizer(service),
            library: crate::mediaserver::existence(state, service).await?,
            settings: service.settings().clone(),
        })
    }
}

impl FileSources for ApiFileSources {
    fn tmdb_episodes<'a>(
        &'a self,
        tmdb_id: i64,
        season: i64,
        episode_group: Option<&'a str>,
    ) -> BoxFuture<'a, Vec<Value>> {
        self.recognizer
            .tmdb_episodes(Some(tmdb_id), season, episode_group)
    }

    fn image_url(&self, path: Option<&str>) -> Option<String> {
        self.settings.tmdb_image_url(path, "w500")
    }

    fn recognize<'a>(
        &'a self,
        meta: &'a mut MetaInfo,
        request: MediaRequest<'a>,
    ) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            let found = if let Some((source, id)) = request.media_source.zip(request.media_id) {
                let group = request.episode_group;
                self.recognizer
                    .recognize_media_with_meta(meta, request.mtype, source, id, group)
                    .await
            } else {
                let query = MetaQuery {
                    mtype: request.mtype,
                    episode_group: request.episode_group.map(str::to_owned),
                    ..MetaQuery::default()
                };
                self.recognizer.recognize_by_meta(meta, query).await
            };
            found.unwrap_or_else(|error| {
                tracing::warn!("识别订阅媒体出错：{error}");
                None
            })
        })
    }

    fn media_files<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, Vec<LibraryFile>> {
        Box::pin(async move {
            let files = self.library.media_files(media).await;
            files
                .into_iter()
                .map(|file| LibraryFile {
                    storage: file.storage,
                    path: file
                        .path
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                })
                .collect()
        })
    }

    fn server_names(&self) -> Vec<String> {
        mp_download::existence::ExistenceSource::server_names(&self.library)
    }

    fn media_exists<'a>(
        &'a self,
        media: &'a MediaInfo,
        server: &'a str,
    ) -> BoxFuture<'a, Option<ServerMedia>> {
        Box::pin(async move {
            let found = self.library.server_media(media, server).await?;
            Some(ServerMedia {
                server: found.server,
                server_type: Some(found.server_type),
                item_id: found.itemid,
                seasons: found.seasons.into_iter().collect(),
            })
        })
    }

    fn season_episode_ids<'a>(
        &'a self,
        server: &'a str,
        item_id: &'a str,
        season: i64,
    ) -> BoxFuture<'a, Vec<(i64, String)>> {
        Box::pin(self.library.season_episode_ids(server, item_id, season))
    }
}
