//! 聊天交互（`mp-interaction`）在接口层的装配：搜索、订阅、下载、站点、整理与命令都接到现有服务，不另有实现（工单 #88）。
//!
//! - 搜索资源经 [`AppState::search_chain`]，缺集经 [`AppState::existence`]；下载经 [`AppState::download_submitter`]，自动择优与
//!   订阅共用批量下载；
//! - 新增订阅经 [`AppState::subscribe_chain_with_library`]；手动搜索写入订阅搜索队列，与页面上的手动搜索相同；
//! - 刷新、同步等由定时服务执行，同一任务不会同时运行两次；
//! - 重新整理经 [`mp_transfer_flow::redo`]，AI 队列经 [`crate::routes::transfer_ai_queue::ai_queue_service`]。

use std::sync::Arc;
use std::time::Duration;

use mp_auth::service::AuthService;
use mp_authorization::ChannelAuthorization;
use mp_download::batch::{BatchOptions, NoExists, SubmitterBatch, batch_download};
use mp_download::submission::identity::ConvertedIdentity;
use mp_download::submission::{
    ConvertOptions, DownloadContext, SubmitArgs, convert_download_identity_to_tmdb,
};
use mp_download::{NoExistsOptions, get_no_exists_info};
use mp_interaction::chain::{ChainParts, Incoming, MessageChain};
use mp_interaction::commands::{
    CommandActions, CommandParts, Commands, DownloadingTask, PluginCommand, PluginCommands,
    RestartNotice,
};
use mp_interaction::context::{ChatChannel, Context};
use mp_interaction::list::ListInteraction;
use mp_interaction::media::{
    DownloadDir, DownloadRequest, Found, MediaActions, MediaInteraction, SubscribeRequest,
};
use mp_interaction::site::{LoginResult, SiteActions, SiteItem, SiteLogin, Sites};
use mp_interaction::subscribe::{SubscribeActions, SubscribeItem, Subscribes};
use mp_interaction::transfer::{RedoIdentity, TransferActions, TransferInteraction};
use mp_message::MessageService;
use mp_message::receive::{InFlight, IncomingHandler, Receiver};
use mp_meta::{MetaInfo, ParseOptions};
use mp_recognize::{MediaInfo, SearchSources, search_meta};
use mp_runtime::clock::Clock;
use mp_runtime::event::{BoxFuture, EventBus};
use mp_search::MediaSearchPlan;
use mp_site::repository::{self, SiteMutation};
use mp_sitebridge::browser::BrowserCredentials;
use mp_subscribe::SubscriptionActor;
use mp_subscribe::create::AddRequest;
use mp_subscribe::repository::SubscriptionFilter;
use mp_subscribe::service::DeletionStatus;
use serde_json::{Map, Value, json};
use sqlx::pool::PoolConnection;
use sqlx::{PgPool, Postgres};

use crate::AppState;
use crate::catalog;
use crate::download_submit::{ApiSubmissionRecognizer, page_url};
use crate::operations::RESTART_UNSUPPORTED;
use crate::response::ApiError;
use crate::restart_notice;
use crate::routes::download::{classified_directories, save_location};
use crate::routes::download_submit::tmdb_recognize_source;
use crate::routes::site::save_login;
use crate::routes::system::frontend_version;
use crate::routes::transfer_ai_queue::ai_queue_service;
use crate::subscribe_ports::ApiBatchHooks;

/// 渠道消息的接收端、消息链与命令。
#[derive(Clone, Debug)]
pub struct Interaction {
    /// 渠道消息的接收端。
    pub receiver: Receiver,
    /// 消息链；网页消息直接交给它。
    pub chain: Arc<MessageChain>,
    /// 命令。
    pub commands: Arc<Commands>,
    /// 在途的命令。
    pub running: InFlight,
}

/// 以接口层的各项服务实现聊天里的操作。
#[derive(Clone, Debug)]
struct ApiActions {
    state: AppState,
    service: Arc<AuthService>,
}

type Outcome<T> = Result<T, String>;

/// 记下原因，返回可以交给日志的说明。
fn failure(error: &impl std::fmt::Display) -> String {
    error.to_string()
}

fn api_failure(error: ApiError) -> String {
    error.message
}

/// 空文本按没有处理。
fn filled(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

impl ApiActions {
    fn pool(&self) -> &PgPool {
        self.service.pool()
    }

    async fn connection(&self) -> Outcome<PoolConnection<Postgres>> {
        self.pool().acquire().await.map_err(|error| failure(&error))
    }

    fn page(&self, page: &str) -> Option<String> {
        page_url(&self.service.settings().app_domain, page)
    }

    /// 执行定时服务并等它结束；没有登记或正在运行时直接返回。
    async fn run(&self, job: &str, kwargs: Option<Map<String, Value>>) {
        if let Some(scheduler) = self.state.scheduler().cloned() {
            scheduler.start(job, kwargs).await;
        }
    }

    /// 聊天里的订阅管理只对管理员开放，可以操作全部订阅。
    fn administrator(&self) -> SubscriptionActor {
        SubscriptionActor {
            name: self.service.settings().superuser.clone(),
            is_superuser: true,
        }
    }
}

/// 内置插件登记的命令。
struct ApiPluginCommands(AppState);

impl PluginCommands for ApiPluginCommands {
    fn commands(&self) -> Vec<PluginCommand> {
        let commands = self.0.plugins().map(mp_plugin::PluginRuntime::commands);
        let describe = |item: mp_plugin::ActiveCommand| PluginCommand {
            name: item.command.cmd.into(),
            description: item.command.desc.into(),
            category: filled(Some(item.command.category.into())),
            plugin_id: item.instance_id,
            event: item.command.event,
            data: Map::from_iter([("action".into(), json!(item.command.action))]),
        };
        commands
            .unwrap_or_default()
            .into_iter()
            .map(describe)
            .collect()
    }
}

impl MediaActions for ApiActions {
    fn search_media<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Outcome<Found>> {
        Box::pin(async move {
            let options = MediaActions::parse_options(self);
            let meta = search_meta(text, &options).map_err(|error| failure(&error))?;
            let configured = self.service.settings().search_source.clone();
            let sources = SearchSources {
                requested: &[],
                configured: &configured,
            };
            let catalog = self.state.media_catalog().map_err(api_failure)?;
            Ok((Some(meta), catalog.search_medias(text, sources).await?))
        })
    }

    fn missing<'a>(
        &'a self,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Outcome<(bool, NoExists)>> {
        Box::pin(async move {
            let library = self.state.existence(&self.service).await;
            let library = library.map_err(api_failure)?;
            let options = NoExistsOptions::default();
            get_no_exists_info(&library, meta, media, NoExists::new(), &options)
                .await
                .map_err(|error| failure(&error))
        })
    }

    fn recognize<'a>(&'a self, media: &'a MediaInfo) -> BoxFuture<'a, Option<MediaInfo>> {
        Box::pin(async move {
            let (source, id) = media.identity()?;
            let mtype = media.media_type()?;
            let catalog = self.state.media_catalog().ok()?;
            match catalog.recognize(&source, &id, mtype, false).await {
                Ok(media) => media,
                Err(error) => {
                    tracing::warn!("补充季集信息时识别失败：{error}");
                    None
                }
            }
        })
    }

    fn search_resources<'a>(
        &'a self,
        media: &'a MediaInfo,
        no_exists: &'a NoExists,
    ) -> BoxFuture<'a, Outcome<Vec<DownloadContext>>> {
        Box::pin(async move {
            let chain = self.state.search_chain(&self.service).await;
            let chain = chain.map_err(api_failure)?;
            let plan = MediaSearchPlan {
                media: media.clone(),
                no_exists: Some(no_exists.clone()),
                ..MediaSearchPlan::default()
            };
            let found = Box::pin(chain.run(&plan)).await;
            let contexts = found.map_err(|error| failure(&error))?.contexts;
            chain
                .sort_contexts(contexts)
                .await
                .map_err(|error| failure(&error))
        })
    }

    fn convert<'a>(
        &'a self,
        meta: &'a MetaInfo,
        media: &'a MediaInfo,
    ) -> BoxFuture<'a, Option<ConvertedIdentity>> {
        Box::pin(async move {
            if !tmdb_recognize_source(&self.state).unwrap_or(false) {
                return None;
            }
            let (source, id) = media.identity()?;
            let converter = ApiSubmissionRecognizer::new(self.state.recognizer(&self.service));
            let options = ConvertOptions {
                source_media: Some(media),
                ..ConvertOptions::default()
            };
            let parse = MediaActions::parse_options(self);
            convert_download_identity_to_tmdb(&converter, meta, &source, &id, options, &parse).await
        })
    }

    fn download<'a>(
        &'a self,
        mut context: DownloadContext,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Outcome<()>> {
        Box::pin(async move {
            let submitter = self.state.download_submitter(&self.service).await;
            let submitter = submitter.map_err(api_failure)?;
            let args = SubmitArgs {
                channel: request.channel.clone(),
                source: request.source.clone(),
                userid: request.userid.clone(),
                username: request.username.clone(),
                save_path: request.save_path.clone(),
                user_specified: true,
                ..SubmitArgs::default()
            };
            submitter
                .download_single(&mut context, &args, None)
                .await
                .map(drop)
                .map_err(|error| failure(&error))
        })
    }

    fn batch_download<'a>(
        &'a self,
        contexts: Vec<DownloadContext>,
        no_exists: NoExists,
        request: &'a DownloadRequest,
    ) -> BoxFuture<'a, Outcome<(Vec<DownloadContext>, NoExists)>> {
        Box::pin(async move {
            let submitter = self.state.download_submitter(&self.service).await;
            let submitter = submitter.map_err(api_failure)?;
            let hooks = Arc::new(ApiBatchHooks::new(&self.state, &self.service));
            let batch = SubmitterBatch::new(submitter, hooks);
            let options = BatchOptions {
                save_path: request.save_path.clone(),
                channel: request.channel.clone(),
                source: request.source.clone(),
                userid: request.userid.clone(),
                username: request.username.clone(),
                ..BatchOptions::default()
            };
            let outcome = batch_download(&batch, contexts, Some(no_exists), &options, None, None)
                .await
                .map_err(|error| failure(&error))?;
            Ok((outcome.downloaded, outcome.no_exists.unwrap_or_default()))
        })
    }

    fn subscribe(&self, request: SubscribeRequest) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(async move {
            let chain = self.state.subscribe_chain_with_library(&self.service);
            let chain = chain.await.map_err(api_failure)?;
            let media = &request.media;
            let text = |name: &str| match media.get(name) {
                None | Some(Value::Null) => String::new(),
                Some(value) => mp_media::text::py_str(value),
            };
            let (source, id) = media.identity().unzip();
            let add = AddRequest {
                year: Some(text("year")),
                mtype: media.media_type(),
                season: request.season,
                channel: request.channel,
                source: request.source,
                userid: Value::from(request.userid),
                username: request.username,
                media_source: source,
                media_id: id,
                options: request.options,
                ..AddRequest::new(text("title"))
            };
            let (_, message) = chain.add(add).await.map_err(|error| failure(&error))?;
            tracing::info!("聊天新增订阅：{message}");
            Ok(())
        })
    }

    fn download_dirs<'a>(
        &'a self,
        media: Option<&'a MediaInfo>,
    ) -> BoxFuture<'a, Outcome<Vec<DownloadDir>>> {
        Box::pin(async move {
            let helper = classified_directories(&self.state, &self.service).await;
            let helper = helper.map_err(api_failure)?;
            let dirs = helper.download_dirs().into_iter();
            Ok(dirs
                .filter(|dir| helper.media_match_rank(dir, media, false).is_some())
                .map(|dir| DownloadDir {
                    name: dir.name.clone().unwrap_or_default(),
                    save_path: Some(save_location(dir).1),
                })
                .collect())
        })
    }

    fn bound_user<'a>(
        &'a self,
        channel: ChatChannel,
        userid: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let names: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(
                "SELECT DISTINCT name FROM \"user\" WHERE is_active IS TRUE \
                 AND json_typeof(settings) = 'object' AND settings ->> $1 = $2 LIMIT 2",
            )
            .bind(channel.binding_key())
            .bind(userid)
            .fetch_all(self.pool())
            .await;
            // 命中多个用户时无法确定是谁（同 Python `find_name_by_bindings`）。
            match names {
                Ok(mut names) if names.len() == 1 => names.pop(),
                Ok(_) => None,
                Err(error) => {
                    tracing::error!("查询绑定用户失败：{error}");
                    None
                }
            }
        })
    }

    fn parse_options(&self) -> Arc<ParseOptions> {
        self.state.recognizer(&self.service).parse_options()
    }

    fn resource_url(&self) -> Option<String> {
        self.page("#/resource")
    }

    fn auto_download_user(&self) -> Option<String> {
        self.service.settings().auto_download_user.clone()
    }
}

impl SiteActions for ApiActions {
    fn list(&self) -> BoxFuture<'_, Outcome<Vec<SiteItem>>> {
        Box::pin(async move {
            let mut conn = self.connection().await?;
            let mut sites = repository::list(&mut conn).await;
            if let Ok(sites) = &mut sites {
                sites.sort_by_key(|site| (site.pri.unwrap_or_default(), site.id));
            }
            let item = |site: mp_site::SiteRecord| {
                let domain = filled(site.domain).unwrap_or_else(|| {
                    mp_site::domain::site_domain(Some(&site.url)).unwrap_or_default()
                });
                SiteItem {
                    id: site.id,
                    name: site.name,
                    active: site.is_active.unwrap_or(false),
                    has_cookie: filled(site.cookie).is_some(),
                    render: site.render.is_some_and(|render| render != 0),
                    domain,
                }
            };
            sites
                .map(|sites| sites.into_iter().map(item).collect())
                .map_err(|error| failure(&error))
        })
    }

    fn set_active(&self, id: i64, active: bool) -> BoxFuture<'_, Outcome<Option<String>>> {
        Box::pin(async move {
            let mut tx = self.pool().begin().await.map_err(|error| failure(&error))?;
            let site = repository::get(&mut tx, id).await;
            let Some(site) = site.map_err(|error| failure(&error))? else {
                return Ok(None);
            };
            let change = SiteMutation::new([("is_active".to_owned(), json!(active))])
                .map_err(|error| failure(&error))?;
            repository::update(&mut tx, id, &change)
                .await
                .map_err(|error| failure(&error))?;
            tx.commit().await.map_err(|error| failure(&error))?;
            Ok(Some(site.name))
        })
    }

    fn update_cookie(
        &self,
        id: i64,
        login: SiteLogin,
    ) -> BoxFuture<'_, Outcome<Option<LoginResult>>> {
        Box::pin(async move {
            let mut conn = self.connection().await?;
            let site = repository::get(&mut conn, id).await;
            let Some(site) = site.map_err(|error| failure(&error))? else {
                return Ok(None);
            };
            drop(conn);
            let name = site.name.clone();
            let credentials = BrowserCredentials {
                username: login.username,
                password: login.password,
                two_step_code: login.two_step_code,
            };
            let update = save_login(&self.state, site, credentials, false).await;
            let update = update.map_err(api_failure)?;
            Ok(Some(LoginResult {
                name,
                error: (!update.success).then_some(update.message),
            }))
        })
    }
}

impl SubscribeActions for ApiActions {
    fn list(&self) -> BoxFuture<'_, Outcome<Vec<SubscribeItem>>> {
        Box::pin(async move {
            let mut conn = self.connection().await?;
            let filter = SubscriptionFilter::default();
            let rows = mp_subscribe::repository::list(&mut conn, &filter, None, None).await;
            let item = |row: mp_subscribe::model::SubscriptionSnapshot| SubscribeItem {
                id: row.id,
                name: row.name,
                kind: row.media_type.unwrap_or_default(),
                year: row.year,
                season: row.season,
                total_episode: row.total_episode,
                lack_episode: row.lack_episode,
                state: Some(row.state),
            };
            rows.map(|rows| rows.into_iter().map(item).collect())
                .map_err(|error| failure(&error))
        })
    }

    fn name(&self, id: i64) -> BoxFuture<'_, Outcome<Option<String>>> {
        Box::pin(async move {
            let mut conn = self.connection().await?;
            let row = mp_subscribe::repository::get(&mut conn, id).await;
            row.map(|row| row.map(|row| row.name))
                .map_err(|error| failure(&error))
        })
    }

    fn delete<'a>(&'a self, _context: &'a Context, id: i64) -> BoxFuture<'a, Outcome<bool>> {
        Box::pin(async move {
            let service = self.state.subscription_service(&self.service).await;
            let status = service.delete(id, &self.administrator()).await;
            status
                .map(|status| matches!(status, DeletionStatus::Deleted))
                .map_err(|error| failure(&error))
        })
    }

    fn search(&self, id: Option<i64>) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(async move {
            let scheduler = self.state.search_scheduler(&self.service);
            let actor = self.administrator();
            let submission = scheduler
                .submit(&actor, id, None)
                .await
                .map_err(|error| failure(&error))?;
            let Some(submission) = submission.filter(|found| !found.targets.is_empty()) else {
                return Ok(());
            };
            let kwargs = Map::from_iter([
                ("limit".to_owned(), json!(submission.targets.len())),
                ("manual_sids".to_owned(), json!(submission.targets)),
            ]);
            self.run("subscribe_search_queue", Some(kwargs)).await;
            Ok(())
        })
    }

    fn refresh(&self) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(async move {
            let kwargs = Map::from_iter([("source".to_owned(), json!("manual"))]);
            self.run("subscribe_refresh", Some(kwargs)).await;
            Ok(())
        })
    }

    fn check(&self) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(async move {
            self.run("subscribe_tmdb", None).await;
            Ok(())
        })
    }
}

impl TransferActions for ApiActions {
    fn redo(
        &self,
        history_id: i64,
        identity: Option<RedoIdentity>,
    ) -> BoxFuture<'_, Outcome<Option<String>>> {
        Box::pin(async move {
            let Some(flow) = self.state.transfer_flow() else {
                return Err("整理服务尚未启动，请稍后重试".into());
            };
            let identity = identity.map(|identity| mp_transfer_flow::redo::RedoIdentity {
                source: identity.source,
                media_id: identity.media_id,
                mtype: Some(identity.kind),
            });
            match flow.redo(history_id, identity).await {
                Ok((true, message)) => Ok(filled(Some(message))),
                Ok((false, message)) => Err(message),
                Err(error) => {
                    tracing::error!("重新整理记录 {history_id} 出错：{error}");
                    Err("操作失败，请稍后重试".into())
                }
            }
        })
    }

    fn enqueue(&self, history_id: i64) -> BoxFuture<'_, Outcome<Option<(bool, String)>>> {
        Box::pin(async move {
            let queue = ai_queue_service(&self.state).map_err(api_failure)?;
            let result = queue.enqueue(history_id, "manual").await;
            result
                .map(|result| Some((result.queued, result.message)))
                .map_err(|error| failure(&error))
        })
    }

    fn history_url(&self) -> Option<String> {
        self.page("#/history")
    }
}

impl CommandActions for ApiActions {
    fn run_job(&self, id: &'static str) -> BoxFuture<'_, ()> {
        Box::pin(self.run(id, None))
    }

    fn downloading(&self) -> BoxFuture<'_, Outcome<Vec<DownloadingTask>>> {
        Box::pin(async move {
            let runtime = self.state.downloader(&self.service).await;
            let runtime = runtime.map_err(api_failure)?;
            let tasks = runtime
                .list_torrents(Some("downloading"), None, None, false)
                .await;
            Ok(tasks
                .unwrap_or_default()
                .into_iter()
                .map(|task| DownloadingTask {
                    title: task.title,
                    size: json!(task.size),
                    progress: task.progress.unwrap_or_default(),
                })
                .collect())
        })
    }

    fn downloading_url(&self) -> Option<String> {
        self.page("#/downloading")
    }

    fn clear_cache(&self) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(crate::maintenance::clear_cache(&self.state, &self.service))
    }

    fn can_restart(&self) -> Outcome<()> {
        if self.state.operations().restart.can_restart() {
            Ok(())
        } else {
            Err(RESTART_UNSUPPORTED.to_owned())
        }
    }

    fn restart(&self, notice: Option<RestartNotice>) -> BoxFuture<'_, Outcome<()>> {
        Box::pin(async move {
            let path = restart_notice::path(&self.service.settings().temp_path());
            // 记不下来只影响完成后的通知，不影响重启。
            if let Some(notice) = &notice
                && let Err(error) = restart_notice::save(&path, notice)
            {
                tracing::error!("保存重启记录失败：{error}");
            }
            let (accepted, reason) = self.state.operations().restart.restart();
            if accepted {
                return Ok(());
            }
            if let Err(error) = restart_notice::clear(&path) {
                tracing::error!("删除重启记录失败：{error}");
            }
            Err(if reason.is_empty() {
                RESTART_UNSUPPORTED.to_owned()
            } else {
                reason
            })
        })
    }

    fn versions(&self) -> (String, String) {
        (
            catalog::app_version().to_owned(),
            frontend_version(&self.service.settings()),
        )
    }
}

/// 装配并注入；需先注入消息服务。渠道消息在 [`Receiver::reload`] 之后才开始接收。
///
/// # Errors
///
/// 消息服务或渠道授权服务尚未注入。
pub fn compose(
    state: &AppState,
    service: &Arc<AuthService>,
    bus: EventBus,
    clock: Arc<dyn Clock>,
) -> Result<Interaction, ApiError> {
    let messages = state.messages()?.clone();
    let gateway = Arc::new(messages.clone());
    let access: Arc<ChannelAuthorization> = state.channel_authorization()?;
    let actions = Arc::new(ApiActions {
        state: state.clone(),
        service: Arc::clone(service),
    });
    let subscribes = Subscribes {
        actions: actions.clone(),
        gateway: gateway.clone(),
    };
    let list = |source| ListInteraction::new(gateway.clone(), source, Arc::clone(&clock));
    let running = InFlight::default();
    let commands = Commands::new(CommandParts {
        gateway: gateway.clone(),
        access: access.clone(),
        actions: actions.clone(),
        sites: list(Box::new(Sites(actions.clone()))),
        subscribes: list(Box::new(subscribes)),
        transfer: TransferInteraction::new(gateway.clone(), actions.clone()),
        bus: bus.clone(),
        in_flight: running.clone(),
        plugins: Some(Arc::new(ApiPluginCommands(state.clone()))),
    });
    commands.listen();
    let chain = Arc::new(MessageChain::new(ChainParts {
        gateway: gateway.clone(),
        access,
        commands: Arc::clone(&commands),
        media: MediaInteraction::new(gateway, actions, clock),
        bus,
        plugins: None,
    }));
    let handler: Arc<dyn IncomingHandler> = chain.clone();
    let interaction = Interaction {
        receiver: Receiver::new(messages, handler),
        chain,
        commands,
        running,
    };
    let _ = state.interaction.set(interaction.clone());
    Ok(interaction)
}

impl Interaction {
    /// 按当前渠道开始接收消息，并在后台把命令清单注册为渠道菜单；渠道重建后再次调用。
    pub async fn reload(&self, messages: &MessageService) {
        self.receiver.reload().await;
        self.register_menu(messages);
    }

    /// 在后台把命令清单注册为渠道菜单；插件启停后命令变化时也要调用。
    pub fn register_menu(&self, messages: &MessageService) {
        let (messages, commands) = (messages.clone(), Arc::clone(&self.commands));
        self.running.spawn(async move {
            messages.register_commands(&commands.menu()).await;
        });
    }

    /// 上次是在聊天里重启的：在后台通知当时的用户重启已完成，只通知一次。
    pub fn announce_restart(&self, state: &AppState, service: &Arc<AuthService>) {
        let actions = ApiActions {
            state: state.clone(),
            service: Arc::clone(service),
        };
        self.running.spawn(async move {
            let path = restart_notice::path(&actions.service.settings().temp_path());
            let notice = tokio::task::spawn_blocking(move || restart_notice::take(&path)).await;
            let Ok(Some(notice)) = notice else {
                return;
            };
            if let Ok(messages) = actions.state.messages() {
                let message = notice.finished(&actions.versions());
                let context = mp_message::RenderContext::default();
                messages.post_message(message, context).await;
            }
        });
    }

    /// 等待在途的消息与命令处理完；超过时限的被取消，返回是否全部自行结束。需先停止接收。
    pub async fn drain(&self, timeout: Duration) -> bool {
        let started = tokio::time::Instant::now();
        let messages = self.receiver.drain(timeout).await;
        let left = timeout.saturating_sub(started.elapsed());
        messages & self.running.drain(left).await
    }

    /// 处理一条网页消息，结束后返回；已停止或在途过多时返回 `false`。客户端中途断开不影响处理。
    pub async fn web(&self, incoming: Incoming) -> bool {
        let (done, finished) = tokio::sync::oneshot::channel();
        let chain = Arc::clone(&self.chain);
        let accepted = self.receiver.in_flight().spawn(async move {
            chain.receive(incoming).await;
            let _ = done.send(());
        });
        // 处理途中被取消时发送端随任务一起丢弃。
        accepted && finished.await.is_ok()
    }
}

impl AppState {
    /// 聊天交互；尚未装配时为 503。
    pub fn interaction(&self) -> Result<&Interaction, ApiError> {
        self.interaction.get().ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "消息服务尚未启动",
            )
        })
    }
}
