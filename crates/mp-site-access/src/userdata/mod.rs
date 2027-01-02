//! 站点用户数据：账户、流量、做种与未读消息（工单 #68；Python `app/modules/indexer/parser/` 与
//! `IndexerModule.refresh_userdata`）。
//!
//! 每种站点一个解析器，按站点声明的 `schema` 选取；解析不到用户时依次改用 Gazelle、NexusPHP、Unit3D 三种通用
//! 模型。网页按 lxml 的规则解析（`mp-lxml`），解析器的定位表达式与 Python 相同。
//!
//! 与 Python 的有意差异：
//!
//! - 站点在响应里新设的 Cookie 不带到后续请求，每次请求都只带站点配置的 Cookie。
//! - 做种或消息列表的下一页指回已读过的页面、或按页码翻页时内容与上一页相同，就停止翻页；Python 会一直请求下去。
//! - 极速之星与知行的页面 Python 用 `html.parser` 解析，这里同样按 lxml 的规则；只在标签没有正常闭合时有差别。
//! - 分享率、积分等文本写成 `inf`、`nan` 时结果为 null，Python 会得到无法写进 JSON 的数值。
//! - 正文只有空白或注释的响应当作空页面，Python 会因人机验证检查报错而放弃整个站点。

mod api;
mod bitpt;
mod colapt;
mod discuz;
mod file_list;
mod fluxtorrent;
mod gazelle;
mod hdarea;
mod hddolby;
mod ipt;
mod mtorrent;
mod nexus;
mod piggo;
mod rousi;
mod session;
mod small_horse;
mod sunnypt;
mod text;
mod tnode;
mod torrent_leech;
mod unit3d;
mod yema;
mod zhixing;

use std::collections::HashSet;

use mp_torrent::pyurl::urljoin;
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};

use crate::module::SiteAccess;
use crate::page::resolve_page_url;
use crate::time::now;
use crate::value::{site_name, text_or_empty, truthy};
use session::{Mode, Page, ParseError, Session, Step, UnreadMessage};

/// 声明的模型解析不到用户时依次尝试的通用模型（Python 按模块名顺序加载解析器）。
const FALLBACK_SCHEMAS: [&str; 3] = ["Gazelle", "NexusPhp", "Unit3d"];

/// 站点用户数据（`SiteUserData` 的字段；键名、顺序与 Python 相同）。
pub type UserData = Map<String, Value>;

/// 站点用户数据解析器。默认的 [`SiteParser::parse`] 依次读取首页、基础信息、详情、消息、流量与做种列表。
trait SiteParser: Send {
    /// 初始化认证方式与页面地址。
    fn configure(&mut self, _s: &mut Session<'_>) {}

    /// 首页是否已登录；未登录时停止解析。
    fn logged_in(&mut self, s: &mut Session<'_>, html: &str) -> Step<bool> {
        Ok(s.check_login(html))
    }

    /// 从首页识别用户，并设置后续页面。
    fn site_page(&mut self, s: &mut Session<'_>, html: &str) -> Step;

    /// 用户基础信息。
    fn base_info(&mut self, s: &mut Session<'_>, html: &str) -> Step;

    /// 用户详情：加入时间、等级等。
    fn detail_info(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    /// 流量与分享率。
    fn traffic_info(&mut self, _s: &mut Session<'_>, _html: &str) -> Step {
        Ok(())
    }

    /// 一页做种列表；返回下一页地址。
    fn seeding_info(
        &mut self,
        _s: &mut Session<'_>,
        _html: &str,
        _multi_page: bool,
    ) -> Step<Option<String>> {
        Ok(None)
    }

    /// 一页未读消息列表，把消息地址追加到 `links`；返回下一页地址。
    fn unread_links(
        &mut self,
        _s: &mut Session<'_>,
        _html: &str,
        _links: &mut Vec<String>,
    ) -> Step<Option<String>> {
        Ok(None)
    }

    /// 单条消息的标题、时间与正文。
    fn message_content(&mut self, _s: &mut Session<'_>, _html: &str) -> Step<UnreadMessage> {
        Err(ParseError::structure())
    }

    /// 读取未读消息。
    fn unread_messages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(read_messages(self, s))
    }

    /// 读取做种列表。
    fn seeding_pages<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(read_seeding(self, s))
    }

    /// 完整解析流程。
    fn parse<'a>(&'a mut self, s: &'a mut Session<'_>) -> BoxFuture<'a, Step> {
        Box::pin(run(self, s))
    }
}

/// `SiteParserBase.parse`。
async fn run<P: SiteParser + ?Sized>(p: &mut P, s: &mut Session<'_>) -> Step {
    if s.mode == Mode::ApiKey {
        if s.apikey.is_empty() && s.token.is_empty() {
            tracing::warn!("{} 未设置cookie 或 apikey/token，跳过后续操作", s.name);
            return Ok(());
        }
    } else {
        let url = s.site_url.clone();
        s.index = s.fetch(&url, &Page::default()).await?;
        let index = std::mem::take(&mut s.index);
        let logged_in = p.logged_in(s, &index)?;
        s.index = index;
        if !logged_in {
            return Ok(());
        }
    }
    let index = std::mem::take(&mut s.index);
    p.site_page(s, &index)?;
    let basic = s.pages.basic.clone();
    if let Some(path) = basic.target() {
        let html = s.fetch_page(path, &basic).await?;
        p.base_info(s, &html)?;
    } else {
        p.base_info(s, &index)?;
    }
    s.index = index;
    let detail = s.pages.detail.clone();
    if let Some(path) = detail.target() {
        if s.pages.detail_requires_userid && !s.has_userid() {
            tracing::warn!("{} 未解析到有效用户 ID，跳过用户详情页请求", s.name);
        } else {
            let html = s.fetch_page(path, &detail).await?;
            p.detail_info(s, &html)?;
        }
    }
    if s.messages {
        p.unread_messages(s).await?;
    }
    let traffic = s.pages.traffic.clone();
    if let Some(path) = traffic.target() {
        let html = s.fetch_page(path, &traffic).await?;
        p.traffic_info(s, &html)?;
    }
    p.seeding_pages(s).await
}

/// `_pase_unread_msgs`：依次读取用户消息与系统消息的未读列表，再读取每条消息。
async fn read_messages<P: SiteParser + ?Sized>(p: &mut P, s: &mut Session<'_>) -> Step {
    let mut links = Vec::new();
    if s.user.message_unread > 0 || s.read_force {
        let mut pages: Vec<String> = [s.pages.user_mail.clone(), s.pages.system_mail.clone()]
            .into_iter()
            .flatten()
            .filter(|page| !page.is_empty())
            .collect();
        pages.dedup();
        for first in pages {
            let mut seen = HashSet::new();
            let mut next = Some(first);
            while let Some(path) = next.filter(|path| !path.is_empty()) {
                if !seen.insert(path.clone()) {
                    break;
                }
                let page = Page {
                    params: s.pages.mail_params.clone(),
                    headers: s.pages.mail_headers.clone(),
                    ..Page::default()
                };
                let html = s.fetch_page(&path, &page).await?;
                next = p.unread_links(s, &html, &mut links)?;
            }
        }
    }
    // 消息数量未知时以读到的未读消息数为准
    if !links.is_empty() && s.user.message_unread == 0 {
        s.user.message_unread = i64::try_from(links.len()).unwrap_or(i64::MAX);
    }
    for link in links {
        let page = Page {
            params: s.pages.mail_content_params.clone(),
            headers: s.pages.mail_content_headers.clone(),
            ..Page::default()
        };
        let html = s.fetch_page(&link, &page).await?;
        let message = p.message_content(s, &html)?;
        s.user.message_unread_contents.push(message);
    }
    Ok(())
}

/// `_parse_seeding_pages`。
async fn read_seeding<P: SiteParser + ?Sized>(p: &mut P, s: &mut Session<'_>) -> Step {
    let page = s.pages.seeding.clone();
    let Some(path) = page.target() else {
        return Ok(());
    };
    if !s.has_userid() {
        tracing::warn!("{} 未解析到有效用户 ID，跳过做种信息请求", s.name);
        return Ok(());
    }
    let html = s.fetch_page(path, &page).await?;
    let mut next = p.seeding_info(s, &html, false)?;
    let mut seen = HashSet::new();
    while let Some(path) = next {
        // 解析器可能改写做种入口，下一页相对改写后的入口解析。
        let page = s.pages.seeding.clone();
        let base = s.url(page.url.as_deref().unwrap_or_default())?;
        let url = urljoin(&base, &path)?;
        if !seen.insert(url.clone()) {
            tracing::warn!("{} 做种列表的下一页已读取过，停止翻页", s.name);
            break;
        }
        let html = s.fetch(&url, &page).await?;
        next = p.seeding_info(s, &html, true)?;
    }
    Ok(())
}

/// 按模型名称创建解析器。
fn parser(schema: &str) -> Option<Box<dyn SiteParser>> {
    Some(match schema {
        "Bitpt" => Box::new(bitpt::Bitpt::default()),
        "ColaPT" => Box::new(colapt::ColaPt),
        "DiscuzX" => Box::new(discuz::Discuz),
        "FileList" => Box::new(file_list::FileList),
        "FluxTorrent" => Box::new(fluxtorrent::FluxTorrent),
        "Gazelle" => Box::new(gazelle::Gazelle),
        "HDArea" => Box::new(hdarea::HdArea),
        "HDDolby" => Box::new(hddolby::HdDolby),
        "IPTorrents" => Box::new(ipt::Ipt),
        "MTorrent" => Box::new(mtorrent::MTorrent),
        "NexusPhp" => Box::new(nexus::NexusPhp),
        "NexusProject" => Box::new(nexus::NexusProject),
        "NexusHhanclub" => Box::new(nexus::NexusHhanclub),
        "NexusAudiences" => Box::new(nexus::NexusAudiences::default()),
        "NexusRabbit" => Box::new(nexus::NexusRabbit),
        "Piggo" => Box::new(piggo::Piggo),
        "RousiPro" => Box::new(rousi::Rousi),
        "Small Horse" => Box::new(small_horse::SmallHorse),
        "StarSpace" => Box::new(nexus::StarSpace::default()),
        "SunnyPT" => Box::new(sunnypt::SunnyPt),
        "TNode" => Box::new(tnode::TNode),
        "TorrentLeech" => Box::new(torrent_leech::TorrentLeech),
        "Unit3d" => Box::new(unit3d::Unit3d),
        "Yema" => Box::new(yema::Yema),
        "Zhixing" => Box::new(zhixing::Zhixing::default()),
        _ => return None,
    })
}

/// 以一种模型解析站点；没有对应解析器时为 `None`。
async fn attempt<'a>(
    access: &'a SiteAccess,
    site: &'a Value,
    schema: &str,
    messages: bool,
) -> Step<Option<Session<'a>>> {
    let Some(mut parser) = parser(schema) else {
        return Ok(None);
    };
    let url = resolve_page_url(
        &text_or_empty(site.get("url")),
        &text_or_empty(site.get("userdata_path")),
    )?;
    let mut session = Session::new(access, site, &url, messages)?;
    parser.configure(&mut session);
    parser.parse(&mut session).await?;
    Ok(Some(session))
}

impl SiteAccess {
    /// 刷新站点用户数据（`IndexerModule.refresh_userdata`）。没有对应的解析器或解析出错时为 `None`；
    /// 没有取到用户时返回带 `err_msg` 的数据。
    pub async fn refresh_userdata(&self, site: &Value) -> Option<UserData> {
        match self.userdata(site, self.settings().site_message).await {
            Ok(data) => data,
            Err(error) => {
                tracing::error!("站点 {} 用户数据解析出错：{error}", site_name(site));
                None
            }
        }
    }

    async fn userdata(&self, site: &Value, messages: bool) -> Step<Option<UserData>> {
        let name = site_name(site);
        let schema = text_or_empty(site.get("schema"));
        let public = truthy(site.get("public"));
        tracing::info!("站点 {name} 开始以 {schema} 模型解析数据...");
        let Some(mut session) = attempt(self, site, &schema, messages).await? else {
            if !public {
                tracing::warn!("站点  {name} 未找到站点解析器，schema：{schema}");
            }
            return Ok(None);
        };
        tracing::debug!("站点 {name} 数据解析完成");
        let found = |session: &Session<'_>| truthy(Some(&session.user.userid));
        if !found(&session) && !public && session.allow_fallback {
            // 兼容站点资源的模型标注错误与改版站点
            for other in FALLBACK_SCHEMAS.into_iter().filter(|s| *s != schema) {
                tracing::info!("站点 {name} schema {schema} 解析失败, 尝试 {other} 模型...");
                match attempt(self, site, other, messages).await {
                    Ok(Some(other_session)) if found(&other_session) => {
                        tracing::info!("站点 {name} 改用 {other} 模型解析成功");
                        session = other_session;
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!("站点 {name} 以 {other} 解析失败: {error}");
                    }
                }
            }
        }
        if !found(&session) && !public {
            session
                .user
                .err_msg
                .get_or_insert_with(|| "未获取到站点用户信息，请检查 Cookie 是否有效".to_owned());
        }
        self.project(site, session).map(Some)
    }

    /// 按 `SiteUserData` 校验并输出字段。
    fn project(&self, site: &Value, session: Session<'_>) -> Step<UserData> {
        let user = session.user;
        for (field, value) in [
            ("username", &user.username),
            ("user_level", &user.user_level),
            ("join_at", &user.join_at),
        ] {
            if !value.is_null() && !value.is_string() {
                return Err(ParseError(format!("{field} 应为文本")));
            }
        }
        if !(user.userid.is_null() || user.userid.is_string() || user.userid.is_i64()) {
            return Err(ParseError("userid 应为文本或整数".to_owned()));
        }
        let domain = mp_site::domain::site_domain(site.get("url").and_then(Value::as_str))
            .map_err(|error| ParseError(error.to_string()))?;
        let day = now(self.tz()).date().to_string();
        let messages: Vec<Value> = user
            .message_unread_contents
            .into_iter()
            .map(|message| {
                let mut row = json!([message.head, message.date, message.content]);
                if let (Some(source), Some(row)) = (message.source, row.as_array_mut()) {
                    row.push(source.into());
                }
                row
            })
            .collect();
        let Value::Object(data) = json!({
            "domain": domain,
            "name": null,
            "username": user.username,
            "userid": user.userid,
            "user_level": user.user_level,
            "join_at": user.join_at,
            "bonus": user.bonus,
            "upload": user.upload,
            "download": user.download,
            "ratio": user.ratio,
            "seeding": user.seeding,
            "leeching": user.leeching,
            "seeding_size": user.seeding_size,
            "leeching_size": user.leeching_size,
            "seeding_info": user.seeding_info,
            "message_unread": user.message_unread,
            "message_unread_contents": messages,
            "err_msg": user.err_msg,
            "updated_day": day,
            "updated_time": null,
        }) else {
            return Err(ParseError::structure());
        };
        Ok(data)
    }
}

/// 页面 `<head>` 中声明的第一个图标地址。
///
/// # Errors
///
/// 页面带编码声明，无法解析。
pub(crate) fn icon_link(text: &str) -> Result<Option<String>, String> {
    let page = session::page(text).map_err(|error| error.to_string())?;
    let Some(page) = page else {
        return Ok(None);
    };
    page.root()
        .strings(r#"//head/link[contains(@rel, "icon")]/@href"#)
        .map(|links| links.into_iter().next())
        .map_err(|error| error.to_string())
}
