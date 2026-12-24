//! 结果通知：纯文本正文，以及“优化消息通知样式”打开时的结构化正文。

use std::sync::LazyLock;

use fancy_regex::Regex as Lookaround;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};

use super::visit::{RENEW, SiteResult};
use crate::evidence::{collapse, merge_failures, squeeze};

const REASON_LIMIT: usize = 160;
const NAME_LIMIT: usize = 60;
const LOGIN_FAILURE: &str = "Cookie / Token / 登录状态异常";

/// 登录凭据；`csrf-token` 是页面提交参数，不算。
const CREDENTIAL: &str = r"(?<![a-z_])(?:cookie|(?<!csrf-)token|authorization|api[-_]?key)";
const HTTP_STATUS: &str = r"(?:状态码|http(?:status(?:code)?)?|status(?:code)?)[:：=]?";

/// 失败原因的分类，按次序取第一个命中的；`C` 代表 [`CREDENTIAL`]，`H` 代表 [`HTTP_STATUS`]。明确的原因排在笼统的登录异常之前。
const FAILURES: [(&str, &str); 10] = [
    (
        "站点配置缺失",
        "(?:未配置|未填写|未设置|未提供|缺少)[^；;]*(?:站点(?:地址|信息)|C)|(?:站点(?:地址|信息)|C)(?:为空|未配置|缺失|未填写)",
    ),
    (
        LOGIN_FAILURE,
        concat!(
            "C(?:登录(?:态|状态|信息)|格式)?(?:已|已经)?(?:失效|过期|无效|不正确|不对|错误|权限不足|(?:is)?(?:invalid|expired))|",
            "(?:登录态|登录状态|登录凭据)(?:已|已经)?(?:失效|过期|无效)|",
            "未(?:登录|登陆)|(?:请|需要|必须)(?:先|重新)?(?:登录|登陆)|",
            "(?:invalid|expired)(?:cookie|token)|unauthorized|fullauthenticationisrequired|",
            r"authenticationrequired|H401(?!\d)"
        ),
    ),
    ("Cloudflare 防护验证失败", "cloudflare"),
    ("验证码获取或校验失败", "验证码|captcha|invalid_imagehash"),
    ("网络请求超时", r"超时|timeout|timedout|H408(?!\d)"),
    (
        "网络连接失败",
        concat!(
            "无法(?:打开|访问)(?:网站|签到页)|站点连通性|请求无响应|",
            "connection(?:error|refused|reset|aborted)|nameresolutionerror|failedtoresolve|",
            "(?:连接|域名解析|dns解析)(?:失败|错误)"
        ),
    ),
    ("站点访问被拒绝（HTTP 403）", r"H403(?!\d)"),
    ("站点访问频率受限（HTTP 429）", r"H429(?!\d)"),
    ("站点服务异常（HTTP 5xx）", r"H5\d{2}(?!\d)"),
    (
        "站点页面或接口解析异常",
        concat!(
            "空页面|空响应|接口(?:返回)?数据异常|csrf|",
            "未获取到(?:相关)?签到(?:参数|问题|图片)|未获取到(?:答案选项|匹配答案)|获取签到参数失败"
        ),
    ),
];

fn lookaround(pattern: &str) -> Lookaround {
    let pattern = pattern.replace('C', CREDENTIAL).replace('H', HTTP_STATUS);
    Lookaround::new(&format!("(?i){pattern}")).expect("固定正则")
}

static RULES: LazyLock<Vec<(&str, Lookaround)>> = LazyLock::new(|| {
    let rules = FAILURES.iter();
    rules
        .map(|(label, rule)| (*label, lookaround(rule)))
        .collect()
});
static STATUS: LazyLock<Lookaround> = LazyLock::new(|| lookaround(r"H([1-5]\d{2})(?!\d)"));
static UNKNOWN_LOGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("未识别到登录状态|未确认(?:到)?登录状态").expect("固定正则"));
static UNCONFIRMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "未确认(?:到)?签到(?:结果|成功状态)|接口未确认访问时间更新|",
        "签到(?:页)?状态未知|未返回可确认的结果|签到接口未返回明确的成功或重复签到结果"
    ))
    .expect("固定正则")
});

/// 失败归到哪一类；认不出来的保留原因，站点之间只有原因完全相同才并到一起。
fn failure(message: &str) -> String {
    let reason = collapse(&merge_failures(&[message]));
    let key = squeeze(&reason);
    let hit = |rule: &Lookaround| rule.is_match(&key).unwrap_or(false);
    if let Some((label, _)) = RULES.iter().find(|(_, rule)| hit(rule)) {
        return (*label).to_owned();
    }
    let codes = STATUS.captures_iter(&key).filter_map(Result::ok);
    let mut codes: Vec<&str> = codes
        .filter_map(|found| found.get(1).map(|code| code.as_str()))
        .collect();
    codes.sort_unstable();
    codes.dedup();
    // 签到页 404 可能只是没有签到功能，不妨碍归到登录异常。
    if UNKNOWN_LOGIN.is_match(&key) && codes.iter().all(|code| *code == "404") {
        LOGIN_FAILURE.to_owned()
    } else if !codes.is_empty() {
        format!("HTTP 状态异常（{}）", codes.join(" / "))
    } else if UNCONFIRMED.is_match(&key) {
        "站点返回结果未确认".to_owned()
    } else if reason.is_empty() {
        "未返回具体失败原因".to_owned()
    } else {
        reason
    }
}

fn shorten(text: &str, limit: usize) -> String {
    let text = collapse(text);
    if text.chars().count() <= limit {
        return text;
    }
    let mut short: String = text.chars().take(limit).collect();
    short.push('…');
    short
}

/// 一个站点的结果，以及下次还要不要执行。
pub(super) struct Row<'a> {
    pub(super) result: &'a SiteResult,
    pub(super) again: bool,
}

/// 通知里的两个总数。
#[derive(Debug, Clone, Copy)]
pub(super) struct Count {
    /// 选中的站点。
    pub(super) total: usize,
    /// 下次要执行的站点；没有设置重试关键词时，也包括这次没有执行的。
    pub(super) again: usize,
}

/// 同一状态的站点按原因归并，一个原因一行。
fn lines(rows: &[&Row<'_>]) -> String {
    let mut reasons: IndexMap<String, Vec<String>> = IndexMap::new();
    for row in rows {
        let result = row.result;
        let reason = if result.completed() {
            collapse(&result.message)
        } else {
            failure(&result.message)
        };
        let mut name = shorten(&result.name, NAME_LIMIT);
        if row.again {
            name.push_str(" ↻");
        }
        reasons.entry(reason).or_default().push(name);
    }
    let lines: Vec<String> = reasons
        .into_iter()
        .map(|(reason, names)| {
            let (reason, names) = (shorten(&reason, REASON_LIMIT), names.join("、"));
            if reason.is_empty() {
                names
            } else {
                format!("{reason}：{names}")
            }
        })
        .collect();
    lines.join("\n")
}

/// 结构化正文。宿主没有字段与页脚这两种排版，分别放在第一段与最后一段。
pub(super) fn rich(day: &str, action: &str, rows: &[Row<'_>], count: Count) -> Value {
    let pick = |wanted: fn(&SiteResult) -> bool| -> Vec<&Row<'_>> {
        rows.iter().filter(|row| wanted(row.result)).collect()
    };
    let failed = pick(|result| !result.completed());
    let login_only = pick(|result| result.logged_in && !result.success);
    let succeeded = pick(|result| result.success);
    let Count { total, again } = count;
    let signing = action == "签到";
    let (mode, success, login) = if signing {
        ("自动签到", "确认签到", "仅确认登录 · 签到未确认")
    } else {
        ("模拟登录", "确认登录", "仅确认登录访问")
    };
    let fields = [
        ("日期", day.to_owned()),
        ("方式", mode.to_owned()),
        ("已选", format!("{total} 个")),
        ("本次", format!("{} 个", rows.len())),
        (success, format!("{} 个", succeeded.len())),
        ("仅登录", format!("{} 个", login_only.len())),
        ("失败", format!("{} 个", failed.len())),
        ("下次执行", format!("{again} 个")),
    ];
    let fields = fields.map(|(label, value)| format!("{label}：{value}"));
    let mut blocks = vec![json!({"text": fields.join("\n")})];
    let groups = [
        ("登录或访问失败", failed),
        (login, login_only),
        (&format!("{success}成功"), succeeded),
    ];
    for (title, rows) in groups {
        if !rows.is_empty() {
            let title = format!("{title} · {}", rows.len());
            blocks.push(json!({"title": title, "text": lines(&rows)}));
        }
    }
    let mut footer = if signing {
        "仅登录不计入签到成功。"
    } else {
        "本次执行为登录保号。"
    }
    .to_owned();
    if again > 0 {
        footer.push_str("↻ 表示下次执行。");
    }
    if rows.iter().any(|row| row.result.expired()) {
        footer.push_str(RENEW);
    }
    blocks.push(json!({"text": footer}));
    json!({"title": format!("站点自动{action}"), "blocks": blocks})
}

/// 纯文本正文；`listed` 是要逐个列出的站点，已按状态排好。
pub(super) fn plain(
    action: &str,
    rows: &[Row<'_>],
    listed: &[&SiteResult],
    count: Count,
) -> String {
    let Count { total, again } = count;
    let count =
        |wanted: fn(&SiteResult) -> bool| rows.iter().filter(|row| wanted(row.result)).count();
    let mut lines = vec![
        format!("全部{action}数量: {total} "),
        format!("本次{action}数量: {} ", rows.len()),
        format!("下次{action}数量: {again} "),
    ];
    let success = count(|result| result.success);
    if action == "签到" {
        lines.push(format!("确认签到成功: {success} "));
        let login_only = count(|result| result.logged_in && !result.success);
        lines.push(format!("仅确认登录: {login_only} "));
    } else {
        lines.push(format!("确认登录成功: {success} "));
    }
    let failed = count(|result| !result.completed());
    lines.push(format!("登录或访问失败: {failed} "));
    let listed = listed.iter();
    lines.extend(listed.map(|result| format!("【{}】{}", result.name, result.message)));
    if rows.iter().any(|row| row.result.expired()) {
        lines.push(RENEW.to_owned());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::contract;

    #[test]
    fn failures_match_the_original() {
        for sample in contract()["failures"].as_array().unwrap() {
            let message = sample["message"].as_str().unwrap();
            assert_eq!(json!(failure(message)), sample["category"], "{message}");
        }
    }
}
