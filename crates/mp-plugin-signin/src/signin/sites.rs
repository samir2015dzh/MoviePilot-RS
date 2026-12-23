//! 各站的专用签到。只有这六个站有，其余站点走通用签到；请求发到哪里、Cookie 给谁，见 crate 说明里的站点表。

mod btschool;
mod chdbits;
mod hdsky;
mod pterclub;
mod ttg;
mod u2;

use mp_lxml::Document;
use mp_site::domain::split_netloc;
use mp_site_access::{SiteAccess, SiteRequest};

use crate::SigninHost;
use crate::web::{SHORT_TIMEOUT, Site};

/// 签到结果：成功时是说明，失败时是原因。
pub(super) type Outcome = Result<&'static str, String>;

const SIGNED: &str = "签到成功";
const ALREADY: &str = "今日已签到";
const NO_REPLY: &str = "签到失败，请检查站点连通性";
const EXPIRED: &str = "签到失败，Cookie已失效";
const NOT_ACCEPTED: &str = "签到失败，签到接口请求失败";
const NOT_CONFIRMED: &str = "签到失败，未确认签到结果";
/// U2 在九点之前不签到；还没有到时间，不是失败。
pub(super) const TOO_EARLY: &str = "签到失败，9点前不签到";

/// 专用签到。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Handler {
    /// 学校
    Btschool,
    /// 彩虹岛
    Chdbits,
    /// 天空
    Hdsky,
    /// 猫站
    Pterclub,
    /// 听听歌
    Ttg,
    /// U2
    U2,
}

/// 签到时要用的东西。
pub(super) struct Visitor<'a> {
    pub(super) host: &'a dyn SigninHost,
    pub(super) access: &'a SiteAccess,
    pub(super) site: &'a Site,
    /// 程序时区现在几点。
    pub(super) hour: i8,
}

impl Handler {
    /// 按站点地址里的主机名选择：整段相同，忽略 `www.`；猫站另外接受子域名。
    pub(super) fn of(url: &str) -> Option<Self> {
        let netloc = split_netloc(url).ok()?.1.to_lowercase();
        match netloc.replace("www.", "").as_str() {
            "pt.btschool.club" => Some(Self::Btschool),
            "ptchdbits.co" => Some(Self::Chdbits),
            "hdsky.me" => Some(Self::Hdsky),
            "totheglory.im" => Some(Self::Ttg),
            "u2.dmhy.org" => Some(Self::U2),
            _ => {
                let host = crate::refresh::host_of(url);
                (host == "pterclub.net" || host.ends_with(".pterclub.net"))
                    .then_some(Self::Pterclub)
            }
        }
    }

    /// 签到一次。
    pub(super) async fn sign(self, visitor: &Visitor<'_>) -> Outcome {
        match self {
            Self::Btschool => btschool::sign(visitor).await,
            Self::Chdbits => chdbits::sign(visitor).await,
            Self::Hdsky => hdsky::sign(visitor).await,
            Self::Pterclub => pterclub::sign(visitor).await,
            Self::Ttg => ttg::sign(visitor).await,
            Self::U2 => u2::sign(visitor).await,
        }
    }
}

impl Visitor<'_> {
    /// 按站点设置打开页面，取不到时为空文本。
    async fn page(&self, url: &str) -> String {
        self.site.source(self.access, url, self.site.render).await
    }

    /// 提交表单用的请求。
    fn form(&self, url: &str) -> SiteRequest {
        self.site.request(self.access, url, SHORT_TIMEOUT)
    }
}

/// 第一个匹配的属性值或文字。
fn first(document: &Document, xpath: &str) -> Option<String> {
    let found = document.root().strings(xpath).expect("固定的 XPath");
    found.into_iter().next()
}
