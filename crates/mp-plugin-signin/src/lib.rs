//! 内置插件：站点自动签到（工单 #105）。
//!
//! `AutoSignIn` 按周期给选中的站点签到，或打开首页保持登录。规则以官方 `jxxghp/MoviePilot-Plugins` 的 3.0.20（234c794）为准；所有者
//! 现用的是 thsrite 仓的 2.6.1（becff73），它留下的配置与数据直接接着用。
//!
//! 发现 Cookie 失效时只提示，由所有者用 `CookieCloud` 同步或手动更新。原来还有用账号自动登录的“站点自动更新”（`SiteRefresh`），已由
//! 所有者决定去掉（#118）；它留在库里的配置与数据（包括本版本写过的 `login_guard`）不读也不改，退回 Python 版后照旧可用。
//!
//! | 模块 | 内容 |
//! | --- | --- |
//! | `evidence` | 从页面判断有没有登录、有没有签到，只看看得见的内容 |
//! | `web` | 一个站点的请求，Cookie 给谁，凭据脱敏 |
//! | `signin` | 签到：周期、轮次、历史、通知、数据页，`signin/sites` 是六个专用签到 |
//!
//! # 十二个站点怎么签
//!
//! 按站点地址里的主机名决定。专用签到只移植所有者用到的六个，其余站点一律走通用签到：带 Cookie 打开 `attendance.php`，看到明确的
//! 完成提示才算签到成功。没有签到功能的站点会显示“登录成功，签到未确认”。
//!
//! | 站点 | 主机名 | 签到 | 提交几次 |
//! | --- | --- | --- | --- |
//! | 观众 | `audiences.me` | 通用 | 只打开页面 |
//! | 猫站 | `pterclub.net` 及其子域名 | 专用：站点自己地址下的 `attendance-ajax.php` | 只打开一次接口 |
//! | 猫站 | `pterclub.com` | 通用，同 3.0.20 | 只打开页面 |
//! | 彩虹岛 | `ptchdbits.co` | 专用：答一道题，随机选答案，提交后回读一次 | 1 次 |
//! | 彩虹岛 | 其他域名 | 通用，同 3.0.20 | 只打开页面 |
//! | 朋友 | `keepfrds.com` | 通用 | 只打开页面 |
//! | 天空 | `hdsky.me` | 专用：识别验证码；站点明确说验证码不对时才换图 | 最多 3 次 |
//! | 家园 | `hdhome.org` | 通用 | 只打开页面 |
//! | 我堡 | `ourbits.club` | 通用 | 只打开页面 |
//! | 听听歌 | `totheglory.im` | 专用：首页取一次性参数后提交 | 1 次 |
//! | 红豆饭 | `hdfans.org` | 通用 | 只打开页面 |
//! | 高清时间 | `hdtime.org` | 通用 | 只打开页面 |
//! | 学校 | `pt.btschool.club` | 专用：首页没有签到时打开签到地址 | 1 次 |
//! | U2 | `u2.dmhy.org` | 专用：九点以后答一道题，随机选答案，提交后回读，最多 3 次 | 1 次 |
//!
//! 签到没有得到明确结果时再打开一次首页，确认至少登录着。“登录成功，签到未确认”不算签到成功，通知里单独计数。U2 九点以前不签到，不算
//! 登录失败，九点以后的下一次执行会再签。
//!
//! 同一个站点同时只有一次访问，定时、命令与立即运行的各轮排队，接口与正在执行的一轮也按站点排队。停用插件时没有开始的站点不再访问，
//! 也不记作执行过；正在访问的最多等四秒，没有等到的下次重新签，已经签上的站点会回“已签到”。
//!
//! # Cookie 给谁
//!
//! | 情形 | 带不带 Cookie |
//! | --- | --- |
//! | 站点自己的地址，或上表里专用签到的主机名（与站点地址相同才会走专用签到） | 带 |
//! | 在同一个主机、端口与协议内跳转，或同一个主机从 `http` 升到 `https` | 带 |
//! | 跳转到别的主机、端口，或从 `https` 退到 `http` | 不带；到达的页面不当成这个站点的结果，报“网站跳转到了别的地址” |
//! | 天空的验证码图片 | 带，跳转规则相同 |
//! | 验证码识别服务（设置里的 `OCR_HOST`） | 不带，只发图片 |
//!
//! 主机名相近（`hdsky.me.evil.example`）或上级域名（`dmhy.org`）都不走专用签到。
//!
//! # 凭据
//!
//! Cookie 与站点密钥不进日志、通知、数据页、插件数据与接口应答；站点把它们写进应答时先替换掉。
//!
//! # 与原插件不同
//!
//! 修正的：
//!
//! | 原来的情形 | 现在 |
//! | --- | --- |
//! | 当天的历史由 2.6.1 写下，没有结果，3.0.20 会把已经签过的站点再签一遍 | 执行过、不用重试的算做过 |
//! | U2 九点以前执行过一次，登录正常就不再重试，当天漏签 | 九点以后再签 |
//! | 删除站点后，签到与登录任何一组空了就停用插件 | 两组都空才停用 |
//! | 全部站点删除的事件（`*`）出错，配置没有改 | 清空两组 |
//! | 跳转到别的主机时带着 Cookie | 不带 |
//! | 停用时没有轮到的站点也记作执行过 | 不记，下次再签 |
//! | 听听歌、彩虹岛的页面变了，通知里是 Python 的错误原文 | 写明没有找到签到参数、签到问题 |
//! | 接口可以签站点资源里任何一个站点 | 只签站点表里有的 |
//!
//! 没有移植的：
//!
//! - “自动优选”（`auto_cf`）靠另外两个没有移植的插件，输入框去掉，配置里的值原样留着。
//! - `CustomSites` 的自定义站点不签到；选中的标识留在配置里，名称照常显示。
//! - 通知模板变量与通知类型登记，宿主没有对应的部分，通知正文与原插件相同。“优化消息通知样式”的字段与页脚分别放在第一段与最后一段。
//! - 其余站点的专用签到。
//!
//! 数据页的结构与文字相同，样式是自己写的。
//!
//! # 从 2.6.1 换过来会看到什么
//!
//! 站点选择、周期、并发数、重试关键词、通知开关与历史都接着用，当天签过的站点不重复签。
//!
//! | 方面 | 2.6.1 | 现在 | 说明 |
//! | --- | --- | --- | --- |
//! | 通用签到 | 登录着就说“签到成功” | 看到完成提示才算，否则“登录成功，签到未确认” | 以前的“签到成功”不一定真的签上了；数据页里旧的成功标“（历史结果未确认）” |
//! | Cookie 失效 | 看不出登录就说失效 | 看到登录表单才算，否则“未识别到登录状态” | 失效时通知里写明怎么更新 |
//! | 猫站 | 只有 `pterclub.com` 用专用签到，请求写死发往 `pterclub.com` | `pterclub.net` 用专用签到，`pterclub.com` 走通用 | 站点地址建议用 `.net` |
//! | 彩虹岛 | 看到奖励数字就算成功 | 还要回读到已签到 | |
//! | 天空 | 验证码不对就算失败，等下次 | 当场换图，最多提交 3 次；识别结果不是六位的不提交 | |
//! | 听听歌 | 按整页源码找提示 | 只看看得见的文字 | |
//! | 学校 | “每日签到”入口消失就算签到了 | 要看到完成提示 | |
//! | U2 | 看导航栏的链接，提交后有跳转脚本就算成功 | 只认当天的完成提示，提交后回读 | |
//! | 专用签到失败以后 | 直接报失败 | 再打开首页，登录着就报“登录成功，签到未确认” | |
//! | 重试 | 说明里有“错误”或“失败”就重试 | 没有确认登录的都重试；已确认登录、签到未确认的不重试 | 要重试，把关键词写成 `错误\|失败\|未确认` |
//! | 登录组 | 与签到组各访问一遍 | 两组都选的站点沿用签到的结果，通知里只列一次 | |
//! | 通知 | 三个数量与各站点 | 另有确认签到、仅确认登录、失败的数量；默认分组显示 | 关掉“优化消息通知样式”恢复纯文本 |
//! | 周期留空 | 每次重新加载重新抽时刻 | 当天的时刻存下来，重启沿用 | |
//! | “全部” | 没有 | 有，自动包括以后新增的站点 | 退回 2.6.1 前要改掉，见下 |
//! | 接口 | 失败也回 `success: true` | 按结果，另有 `data` | |
//! | 历史 | 保留三四天 | 14 天 | |
//! | 自动优选 | 命中次数够多时触发 | 没有 | 见上 |
//!
//! 2.6.1 有、3.0.20 去掉的行为都在表里，没有恢复：它们会把没有签上的报成签上，或把登录着的当成失效。唯一可能更想要的是“签到未确认也重试”，
//! 改关键词即可。
//!
//! # 退回 2.6.1
//!
//! 用真实的 2.6.1 加载过 3.0.20 写下的配置与数据；这里写下的与 3.0.20 相同，由契约逐步对拍保证：
//!
//! - 逐个选择的站点、周期与历史都读得出，当天签过的不重复签，数据页正常；多出来的 `rich_notify` 被忽略，存回时去掉。
//! - **“全部”不行**：2.6.1 把它当成已删除的站点去掉，存回去的选择是空的，一个站点都不签。退回之前先改成逐个选择。
//! - `random_schedule` 它不读。
//! - `SiteRefresh` 的配置没有动，退回以后旧插件照旧会用 `siteconf` 里的账号自动登录，而且没有次数限制；不想让它登录的站点请先删掉。

mod evidence;
mod signin;
mod web;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use mp_plugin::{PluginError, PluginResult, Registration};
use mp_runtime::event::BoxFuture;
use mp_site_access::SiteAccess;
use serde_json::{Map, Value};
use sqlx::PgPool;

/// 插件要用的宿主能力。
pub trait SigninHost: Send + Sync {
    /// 当前时刻。
    fn now(&self) -> Timestamp;
    /// 等一段时间再重试。
    fn pause(&self, time: Duration) -> BoxFuture<'_, ()>;
    /// 小于 `upper` 的随机数；`upper` 大于 0。
    fn random(&self, upper: usize) -> usize;
    /// 站点访问：站点资源、HTTP、`FlareSolverr` 与访问统计。
    fn access(&self) -> Arc<SiteAccess>;
    /// 验证码识别服务的地址。
    fn ocr_host(&self) -> String;
}

/// 按站点的锁。
#[derive(Default)]
struct Locks(Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    fn of(&self, site: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(site).or_default())
    }
}

/// 重新加载后仍然保留的部分。
struct Shared {
    pool: PgPool,
    host: Arc<dyn SigninHost>,
    /// 正在签到的站点；接口与定时任务互相排队。
    visits: Locks,
    /// 一次只执行一轮。
    rounds: tokio::sync::Mutex<()>,
}

/// 登记插件。
#[must_use]
pub fn registrations(pool: PgPool, host: Arc<dyn SigninHost>) -> Vec<Registration> {
    let shared = Arc::new(Shared {
        pool,
        host,
        visits: Locks::default(),
        rounds: tokio::sync::Mutex::default(),
    });
    vec![signin::registration(shared)]
}

/// 配置里的开关，按 Python 的真值判断。
fn flag(config: &Map<String, Value>, key: &str) -> bool {
    config.get(key).is_some_and(web::truthy)
}

/// 放进独立任务里做完：插件停用时等待的一方会被取消，已经开始的操作不会。
async fn finish<T: Send + 'static>(
    work: impl Future<Output = PluginResult<T>> + Send + 'static,
) -> PluginResult<T> {
    use tracing::Instrument as _;
    let done = tokio::spawn(work.in_current_span()).await;
    done.map_err(|_| PluginError::new("内部错误"))?
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// 从原插件导出的契约，来源见 `tests/signin/contract.rs`。
    pub(crate) fn contract() -> Value {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/signin/scenarios.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
}
