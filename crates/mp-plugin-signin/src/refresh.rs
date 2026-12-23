//! 站点自动更新（`SiteRefresh`）：签到发现 Cookie 失效时，用配置里的账号登录一次，换上新的 Cookie 与 UA。
//!
//! 什么时候登录、什么时候停手，规则见 crate 说明。

mod accounts;
mod guard;

use std::sync::{Arc, Mutex, PoisonError};

use mp_message::Message;
use mp_message::message::MTYPE_SITE;
use mp_plugin::{Form, Manifest, Plugin, PluginContext, PluginResult, Registration, Subscription};
use mp_runtime::event::{BoxFuture, Event, EventType};
use mp_site::{SiteRecord, repository};
use mp_site_access::SiteAccess;
use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::evidence::{has_login_evidence, has_login_form, is_challenge_page};
use crate::web::{Site, Visit};
use crate::{Shared, flag};
pub(crate) use accounts::host_of;
use accounts::{Accounts, Found};
pub(crate) use guard::Guard;
use guard::{LIMIT, Refusal};

/// 标识。
pub(crate) const ID: &str = "SiteRefresh";
/// 触发本插件的动作。
pub(crate) const ACTION: &str = "site_refresh";

/// 登记信息。
pub static MANIFEST: Manifest = Manifest {
    desc: "使用浏览器模拟登录站点获取Cookie和UA。",
    icon: "Chrome_A.png",
    author: "thsrite",
    author_url: "https://github.com/thsrite",
    order: 2,
    auth_level: 2,
    events: &[Subscription {
        event: EventType::PluginAction,
        method: "site_refresh",
    }],
    ..Manifest::new(ID, "站点自动更新", "1.2")
};

/// 上一次加载时的账号，用来看出所有者改了哪个站点；只在内存里。
#[derive(Default)]
pub(crate) struct Known(Mutex<Option<Accounts>>);

pub(crate) fn registration(shared: Arc<Shared>) -> Registration {
    Registration::new(&MANIFEST, move |ctx, config| {
        create(Arc::clone(&shared), ctx, config)
    })
}

struct SiteRefresh {
    ctx: PluginContext,
    shared: Arc<Shared>,
    enabled: bool,
    notify: bool,
    accounts: Accounts,
}

async fn create(
    shared: Arc<Shared>,
    ctx: PluginContext,
    config: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let text = config.get("siteconf").and_then(Value::as_str);
    let accounts = Accounts::parse(text.unwrap_or_default());
    if let Err(cause) = forget_changed(&shared, &accounts).await {
        error!("读取自动登录的停手记录失败：{cause}");
    }
    Ok(Arc::new(SiteRefresh {
        ctx,
        shared,
        enabled: flag(&config, "enabled"),
        notify: flag(&config, "notify"),
        accounts,
    }))
}

/// 所有者改了哪些站点的账号，就清掉它们的停手记录。
async fn forget_changed(shared: &Shared, accounts: &Accounts) -> PluginResult<()> {
    let known = || {
        let known = &shared.known.0;
        known.lock().unwrap_or_else(PoisonError::into_inner)
    };
    let before = known().clone();
    if let Some(before) = before.filter(|before| before != accounts) {
        let mut changed = Vec::new();
        for id in shared.guard.sites().await? {
            if let Some(site) = shared.site(id).await?
                && !before.same_for(accounts, &site.url)
            {
                info!(
                    "站点 {} 的账号配置已修改，重新开始计算自动登录次数",
                    site.name
                );
                changed.push(id);
            }
        }
        shared.guard.reset(&changed).await?;
    }
    *known() = Some(accounts.clone());
    Ok(())
}

/// 用现在的 Cookie 打开首页看到的情形。
enum Home {
    LoggedIn,
    /// 看得见的登录表单：Cookie 确实失效了。
    Expired,
    /// 看不出来；附原因。
    Unclear(String),
}

async fn home(access: &SiteAccess, site: &Site) -> Home {
    let unclear = |reason: &str| Home::Unclear(reason.to_owned());
    match site.visit(access, &site.url).await {
        Visit::Unreachable => unclear("打不开网站"),
        Visit::Blocked => unclear("遇到人机验证"),
        Visit::Status(status) => Home::Unclear(format!("状态码 {status}")),
        Visit::NoBrowser(reason) => Home::Unclear(reason),
        Visit::Page { away: true, .. } => unclear("首页跳转到了别的网站"),
        Visit::Page { html, .. } => {
            if is_challenge_page(&html) {
                unclear("遇到人机验证")
            } else if has_login_evidence(&html) {
                Home::LoggedIn
            } else if has_login_form(&html) {
                Home::Expired
            } else {
                unclear("首页既没有登录状态，也没有登录表单")
            }
        }
    }
}

/// 一次自动登录要用的东西；放进独立任务里做完，插件停用也不会丢掉结果。
struct Attempt {
    ctx: PluginContext,
    shared: Arc<Shared>,
    accounts: Accounts,
    notify: bool,
}

impl Attempt {
    async fn run(self, id: i64) -> PluginResult<()> {
        let lock = self.shared.logins.of(id);
        let Ok(_alone) = lock.try_lock() else {
            info!("站点 {id} 正在自动登录，不重复登录");
            return Ok(());
        };
        let Some(site) = self.shared.site(id).await? else {
            error!("未获取到site_id {id} 对应的站点数据");
            return Ok(());
        };
        let name = &site.name;
        if site.is_active == Some(false) {
            info!("站点 {name} 已停用，不自动登录");
            return Ok(());
        }
        let credentials = match self.accounts.find(&site.url) {
            Found::Account(credentials) => credentials,
            Found::None(reason) => {
                error!("站点 {name} 没有可用的账号，不自动登录：{reason}");
                return Ok(());
            }
        };
        let today = self.shared.today(&self.ctx);
        if let Some(refusal) = self.shared.guard.check(id, &today).await? {
            return self.refuse(&site, refusal).await;
        }

        let access = self.shared.host.access();
        match home(&access, &Site::new(site.to_schema(), &access)).await {
            Home::Expired => {}
            Home::LoggedIn => {
                info!("站点 {name} 现在的 Cookie 仍然有效，不自动登录");
                return self.shared.guard.recovered(&[id]).await;
            }
            Home::Unclear(reason) => {
                warn!("不能确定站点 {name} 的 Cookie 已失效（{reason}），不自动登录");
                return Ok(());
            }
        }
        // 复核期间所有者或 CookieCloud 可能已经换了 Cookie。
        let current = self.shared.site(id).await?;
        if current.is_none_or(|now| now.cookie != site.cookie || now.url != site.url) {
            info!("站点 {name} 的 Cookie 刚刚更新过，不自动登录");
            return Ok(());
        }
        if self.ctx.is_stopping() {
            return Ok(());
        }
        if let Some(refusal) = self.shared.guard.begin(id, &today).await? {
            return self.refuse(&site, refusal).await;
        }

        info!("开始尝试登录站点 {name}");
        let done = self.shared.host.login(site.clone(), credentials).await;
        let done = match done {
            Ok(done) => done,
            Err(cause) => {
                error!("站点 {name} 自动登录出错：{cause}");
                false
            }
        };
        if done {
            info!("站点{name}自动更新Cookie和Ua成功");
            self.shared.guard.recovered(&[id]).await?;
        } else {
            error!("站点{name}自动更新Cookie和Ua失败");
        }
        if self.notify {
            let result = if done { "成功" } else { "失败" };
            let title = format!("站点 {name} Cookie已失效。");
            self.tell(title, format!("自动更新Cookie和Ua{result}"))
                .await;
        }
        self.announce(&site).await
    }

    async fn refuse(&self, site: &SiteRecord, refusal: Refusal) -> PluginResult<()> {
        match refusal {
            Refusal::Today => {
                info!("站点 {} 今天已经自动登录过一次，不再登录", site.name);
                Ok(())
            }
            Refusal::Stopped => {
                warn!(
                    "站点 {} 连续 {LIMIT} 次自动登录失败，已停止自动登录",
                    site.name
                );
                self.announce(site).await
            }
        }
    }

    /// 刚停手时通知一次；没有打开“开启通知”也发，否则所有者不知道要自己处理。
    async fn announce(&self, site: &SiteRecord) -> PluginResult<()> {
        if self.shared.guard.announce(site.id).await? {
            let title = format!("站点 {} 已停止自动登录", site.name);
            let text = format!(
                "连续 {LIMIT} 次自动登录失败，为免账号被封，不再自动登录。请手动更新该站点的 Cookie，\
                 或在“站点自动更新”里修改该站点的账号配置。"
            );
            self.tell(title, text).await;
        }
        Ok(())
    }

    async fn tell(&self, title: String, text: String) {
        let message = Message {
            mtype: Some(MTYPE_SITE.to_owned()),
            title: Some(title),
            text: Some(text),
            ..Message::default()
        };
        self.ctx.notify(message).await;
    }
}

impl Shared {
    /// 站点表里的一行。
    pub(crate) async fn site(&self, id: i64) -> PluginResult<Option<SiteRecord>> {
        let mut db = self.pool.acquire().await?;
        let site = repository::get(&mut db, id).await;
        site.map_err(mp_plugin::PluginError::new)
    }
}

impl Plugin for SiteRefresh {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(async {
            if event.event_data["action"] != ACTION {
                return Ok(());
            }
            let Some(id) = event.event_data["site_id"].as_i64().filter(|id| *id != 0) else {
                error!("未获取到site_id");
                return Ok(());
            };
            let attempt = Attempt {
                ctx: self.ctx.clone(),
                shared: Arc::clone(&self.shared),
                accounts: self.accounts.clone(),
                notify: self.notify,
            };
            crate::finish(attempt.run(id)).await
        })
    }
}

fn form() -> Form {
    let switch = |model: &str, label: &str| {
        json!({"component": "VCol", "props": {"cols": 12, "md": 6}, "content": [
            {"component": "VSwitch", "props": {"model": model, "label": label}}
        ]})
    };
    let wide = |content: Value| {
        json!({"component": "VRow", "content": [
            {"component": "VCol", "props": {"cols": 12}, "content": [content]}
        ]})
    };
    let conf = json!({"component": "VForm", "content": [
        {"component": "VRow", "content": [switch("enabled", "启用插件"), switch("notify", "开启通知")]},
        wide(json!({"component": "VTextarea", "props": {
            "model": "siteconf",
            "label": "站点配置",
            "rows": 5,
            "placeholder": "每一行一个站点，配置方式：\n域名domain|用户名|用户密码(|二次验证秘钥)\n",
        }})),
        wide(json!({"component": "VAlert", "props": {
            "type": "info",
            "variant": "tonal",
            "text": "站点签到提示Cookie过期时自动触发。每个站点一天最多登录一次，连续三次失败后停止，修改该站点的账号\
                     或 Cookie 恢复有效后重新开始。域名写站点地址里的主机名，密码里不能有竖线。不是所有站点都支持，失败请手动更新。",
        }})),
    ]});
    Form {
        conf: vec![conf],
        model: Map::from_iter([
            ("enabled".to_owned(), json!(false)),
            ("notify".to_owned(), json!(false)),
            ("siteconf".to_owned(), json!("")),
        ]),
    }
}
