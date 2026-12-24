//! 站点自动签到（`AutoSignIn`）：按周期给选中的站点签到，或打开首页保持登录，结果记入历史并发通知。
//!
//! 哪个站怎么签到、与原插件和所有者现用的 2.6.1 有哪些不同，见 crate 说明。

mod config;
mod history;
mod notice;
mod page;
mod round;
mod schedule;
mod sites;
mod visit;

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use mp_meta::regex::Regex;
use mp_plugin::{
    Api, ApiAuth, ApiReply, ApiRequest, Command, Form, Manifest, Plugin, PluginContext,
    PluginError, PluginResult, Registration, Service, Subscription,
};
use mp_resource::fetch::mask_url_credentials;
use mp_runtime::event::{BoxFuture, Event, EventKind, EventType};
use mp_site::domain::site_domain;
use mp_site::repository;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::Shared;
use crate::web::Site;
use config::Config;
use history::Action;
use round::{Asker, Results, Round};
use schedule::Schedule;

/// 标识。
const ID: &str = "AutoSignIn";
/// 命令触发的动作。
const ACTION: &str = "site_signin";
/// 保存配置后过多久“立即运行一次”。
const ONCE_DELAY: Duration = Duration::from_secs(3);

/// 登记信息。
pub static MANIFEST: Manifest = Manifest {
    desc: "自动模拟登录、签到站点。",
    icon: "signin.png",
    author: "thsrite",
    author_url: "https://github.com/thsrite",
    order: 0,
    auth_level: 2,
    has_page: true,
    events: &[
        Subscription {
            event: EventType::PluginAction,
            method: "sign_in",
        },
        Subscription {
            event: EventType::SiteDeleted,
            method: "site_deleted",
        },
    ],
    commands: &[Command {
        cmd: "/site_signin",
        desc: "站点签到",
        category: "站点",
        event: EventType::PluginAction,
        action: ACTION,
    }],
    apis: &[Api {
        path: "/signin_by_domain",
        auth: ApiAuth::ApiKey,
    }],
    ..Manifest::new(ID, "站点自动签到", "3.0.20")
};

pub(crate) fn registration(shared: Arc<Shared>) -> Registration {
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

/// 任务与插件对象共用的部分；配置会因为站点删除或清理缓存而变，所以要加锁。
struct Inner {
    ctx: PluginContext,
    shared: Arc<Shared>,
    config: RwLock<Config>,
    schedule: Schedule,
    keyword: Option<Regex>,
}

struct AutoSignIn(Arc<Inner>);

async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    raw: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let fresh = raw.is_empty();
    let mut config = Config::new(raw);
    let once = std::mem::take(&mut config.once);
    if !fresh {
        let mut known = config::table_sites(&shared.pool).await?;
        known.extend(config::custom_sites(&ctx).await?);
        config.retain_sites(&known);
        ctx.save_config(&config.to_map()).await?;
    }
    let keyword = match config.retry_keyword.as_str() {
        "" => None,
        keyword => Regex::new(keyword)
            .inspect_err(|_| error!("重试关键词“{keyword}”不是有效的正则表达式，没有使用"))
            .ok(),
    };
    let schedule = if config.enabled {
        Schedule::new(&config.cron, &ctx, &*shared.host).await?
    } else {
        Schedule::default()
    };
    let inner = Arc::new(Inner {
        ctx,
        shared,
        config: RwLock::new(config),
        schedule,
        keyword,
    });
    if once {
        info!("站点自动签到服务启动，立即运行一次");
        let run = Arc::clone(&inner);
        let work = async move { run.run(None).await };
        inner.ctx.later("站点自动签到", ONCE_DELAY, work);
    }
    Ok(Arc::new(AutoSignIn(inner)))
}

impl Inner {
    fn config(&self) -> Config {
        let config = self.config.read().unwrap_or_else(PoisonError::into_inner);
        config.clone()
    }

    /// 改配置并存回去。
    async fn change(&self, change: impl FnOnce(&mut Config)) -> PluginResult<()> {
        let map = {
            let mut config = self.config.write().unwrap_or_else(PoisonError::into_inner);
            change(&mut config);
            config.to_map()
        };
        self.ctx.save_config(&map).await
    }

    /// 先签到，再登录；一次只执行一轮，后来的等前一轮做完，那时多半已经没有要执行的站点。
    async fn run(&self, asker: Option<Asker>) -> PluginResult<()> {
        let now = || {
            self.shared
                .host
                .now()
                .to_zoned_datetime(self.ctx.timezone())
        };
        if let Some((start, end)) = self.schedule.window {
            let hour = i64::from(now().hour());
            if !(start..=end).contains(&hour) {
                error!("当前时间 {hour} 不在 {start}-{end} 范围内，暂不执行任务");
                return Ok(());
            }
        }
        if let Some(asker) = &asker {
            info!("收到命令，开始站点签到 ...");
            asker.reply(&self.ctx, "开始站点签到 ...".to_owned()).await;
        }
        let _turn = tokio::select! {
            biased;
            () = self.ctx.stopped() => return Ok(()),
            turn = self.shared.rounds.lock() => turn,
        };
        let config = self.config();
        let groups = [
            (Action::Sign, !config.sign_sites.is_empty()),
            (Action::Login, !config.login_sites.is_empty()),
        ];
        // 清理缓存只对这一轮的第一组生效。
        let mut fresh = config.clean;
        if fresh && groups.iter().any(|(_, chosen)| *chosen) {
            self.change(|config| config.clean = false).await?;
        }
        let mut round = Round {
            ctx: &self.ctx,
            shared: &self.shared,
            access: self.shared.host.access(),
            config,
            keyword: self.keyword.as_ref(),
            now: now(),
            fresh,
            asker,
        };
        let mut signed = Results::new();
        for (action, _) in groups.into_iter().filter(|(_, chosen)| *chosen) {
            if self.ctx.is_stopping() {
                break;
            }
            round.fresh = std::mem::take(&mut fresh);
            let results = round.run(action, &signed).await?;
            if action == Action::Sign {
                signed = results;
            }
        }
        Ok(())
    }

    /// 接口：签到一个站点。只能是已经添加的站点，地址以站点表里的为准，不会访问参数里的地址。
    async fn sign_one(&self, url: &str) -> PluginResult<ApiReply> {
        let missing = || {
            let url = mask_url_credentials(url);
            Ok(ApiReply::fail(format!("站点【{url}】不存在")))
        };
        let domain = site_domain(Some(url)).unwrap_or_default();
        if domain.is_empty() {
            return missing();
        }
        let known = {
            let mut db = self.shared.pool.acquire().await?;
            repository::get_by_domain(&mut db, &domain).await
        };
        if known.map_err(PluginError::new)?.is_none() {
            return missing();
        }
        let access = self.shared.host.access();
        let unavailable = |cause: String| PluginError(format!("站点资源不可用：{cause}"));
        let sites = access.sites().map_err(|cause| unavailable(cause.clone()))?;
        let site = sites.indexer(&domain).await;
        let site = site.map_err(|cause| unavailable(cause.to_string()))?;
        if site.as_object().is_none_or(Map::is_empty) {
            return missing();
        }
        let site = Site::new(site, &access);
        let lock = self.shared.visits.of(site.number().unwrap_or_default());
        let _turn = lock.lock().await;
        let hour = self
            .shared
            .host
            .now()
            .to_zoned_datetime(self.ctx.timezone())
            .hour();
        let caller = visit::Caller {
            host: &*self.shared.host,
            access: &access,
            hour,
        };
        let result = caller.sign(&site).await;
        let mut message = format!("站点【{}】{}", result.name, result.message);
        if result.expired() {
            message = format!("{message}。{}", visit::RENEW);
        }
        Ok(ApiReply::Reply {
            success: result.success,
            message,
            data: json!({"signin_success": result.success, "login_success": result.logged_in}),
        })
    }

    async fn page(&self) -> PluginResult<Vec<Value>> {
        let config = self.config();
        let table = config::table_sites(&self.shared.pool).await?;
        let custom = config::custom_sites(&self.ctx).await?;
        let mut names = page::Names::default();
        // 站点资源不可用时，用站点表里的名称也够。
        match round::sites(&self.shared.host.access()).await {
            Ok(sites) => names.add(sites.into_iter().map(|site| (site.id, site.name))),
            Err(cause) => warn!("数据页没有读到站点资源：{cause}"),
        }
        let ids = |selected: Vec<Value>| {
            if config::is_all(&selected) {
                let all = table.iter().chain(&custom);
                all.map(|(id, _)| id.clone()).collect()
            } else {
                selected
            }
        };
        let (sign_sites, login_sites) = (ids(config.sign_sites), ids(config.login_sites));
        names.add(table);
        names.add(custom);
        let page = page::Page {
            today: self
                .shared
                .host
                .now()
                .to_zoned_datetime(self.ctx.timezone())
                .date(),
            names,
            data: &self.ctx.all_data().await?,
            sign_sites,
            login_sites,
        };
        Ok(page.render())
    }

    /// 站点删除后去掉它；`*` 或没有写哪个站点，表示全部站点都删了。
    async fn forget(&self, event: &Value) -> PluginResult<()> {
        let site = match &event["site_id"] {
            Value::Null => None,
            id => Some(config::key(id)),
        };
        let site = site.filter(|site| !site.is_empty() && site != "*" && site != "0");
        self.change(|config| config.forget(site.as_deref())).await
    }
}

impl Plugin for AutoSignIn {
    fn enabled(&self) -> bool {
        self.0.config().enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async {
            let mut sites = config::table_sites(&self.0.shared.pool).await?;
            sites.extend(config::custom_sites(&self.0.ctx).await?);
            Ok(page::form(&sites))
        })
    }

    fn page(&self) -> BoxFuture<'_, PluginResult<Vec<Value>>> {
        Box::pin(self.0.page())
    }

    fn services(&self) -> Vec<Service> {
        self.0.schedule.services.clone()
    }

    fn run_service<'a>(&'a self, _: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(self.0.run(None))
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            let data = &event.event_data;
            if event.event_type == EventKind::Broadcast(EventType::SiteDeleted) {
                self.0.forget(data).await
            } else if data["action"] == ACTION {
                self.0.run(Some(Asker::new(data))).await
            } else {
                Ok(())
            }
        })
    }

    fn call_api<'a>(&'a self, request: &'a ApiRequest) -> BoxFuture<'a, PluginResult<ApiReply>> {
        Box::pin(async {
            let Some(url) = request.get("url") else {
                return Ok(ApiReply::Missing("url"));
            };
            // 调用方断开也签到到底，结果要记进访问统计。
            let (inner, url) = (Arc::clone(&self.0), url.to_owned());
            crate::finish(async move { inner.sign_one(&url).await }).await
        })
    }
}
