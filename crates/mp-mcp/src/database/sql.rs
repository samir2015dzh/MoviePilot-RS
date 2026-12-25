//! 执行前的词法检查（Python `mp-db.py` 的 `_normalize_sql`、`_masked_sql`、`_is_supported_statement`、
//! `_append_limit`），以及 Python 版没有的几项限制。
//!
//! 词法检查只用来给出清楚的说明；真正的只读与凭据保护由数据库会话保证，见 [`super::run`]。

use std::sync::LazyLock;

use mp_config::py_strip;
use regex::Regex;

/// 存有凭据的表：没有带 `show_secrets` 时既不能读也不能写。
///
/// Python 版只有 `systemconfig`；其余由所有者 2026-12-22 决定一并收紧（工单 #114）。逐张核对过全部业务表，
/// 拿不准的列入：
///
/// | 列入 | 内容 |
/// | --- | --- |
/// | `systemconfig` | 下载器、媒体服务器、通知渠道与插件配置里的密码、密钥 |
/// | `site` | Cookie、API 密钥、令牌，RSS 地址里的 passkey |
/// | `user` | 密码摘要、两步验证密钥 |
/// | `userconfig` | 个人配置，键名与内容不受限制 |
/// | `passkey` | 通行密钥的凭据编号与公钥 |
/// | `mcpapikey` | 个人密钥的前缀与摘要 |
/// | `channelbinding` | 渠道一次性关联码的摘要 |
/// | `plugindata`、`plugininstance` | 插件数据与分身配置里的账号、Cookie |
/// | `outboxmessage` | 未投递的下载事件带有站点 Cookie、下载地址与种子内容，见 `mp_outbox` |
/// | `message` | 种子列表的附件带有站点 Cookie 与下载地址；对话原文可能含有口令 |
/// | `downloadfailure` | 资源键取自下载地址的路径，可能带有 passkey；失败原因是原始错误 |
/// | `subscriptionsearchtask`、`subscriptionsearchbatch`、`subscriptionsitebudget` | Python 版写入的失败原因是原始错误，可能带有请求地址 |
/// | `webpushsubscription`、`widgetregistration` | 官方版的推送订阅密钥与桌面小组件凭据 |
/// | `agentchat`、`agenttask`、`agenttaskrun`、`agentinvocation`、`workflow` | 官方版的智能体对话、任务与工作流，原文可能含有口令 |
/// | `channelinboundreceipt`、`channelruletaskgrant` | 官方版的渠道回执与临时授权 |
///
/// | 不列入 | 理由 |
/// | --- | --- |
/// | `downloadhistory`、`downloadfiles` | 媒体、种子标题、任务哈希与路径，不存下载地址 |
/// | `downloadpending`、`searchsession` | 两个版本写入前都去掉了 Cookie、passkey 与下载地址 |
/// | `subscribe`、`subscribehistory`、`subscribeactivity` | 订阅条件与处理结果，不存地址 |
/// | `transferhistory`、`transferpending`、`transferexecutionstep`、`transfersettlementreceipt`、`transferaiqueue` | 本机文件的整理过程；其中的租约与认领令牌只用来排除过期的执行者，不能用来登录 |
/// | `mediaserveritem` | 媒体库条目与路径 |
/// | `downloadtask`、`musicartistalias` | 官方版的任务归属与音乐人别名 |
/// | `siteicon`、`sitestatistic`、`siteuserdata` | 图标、访问耗时与账号数据统计 |
/// | `channelauthorization` | 渠道成员的平台标识与权限 |
/// | `pluginidentity`、`plugininstallation` | 插件来源仓库与安装过程 |
/// | `alembic_version`、`_sqlx_migrations` | 结构版本 |
pub(super) const SECRET_TABLES: [&str; 24] = [
    "systemconfig",
    "site",
    "user",
    "userconfig",
    "passkey",
    "mcpapikey",
    "channelbinding",
    "plugindata",
    "plugininstance",
    "outboxmessage",
    "message",
    "downloadfailure",
    "subscriptionsearchtask",
    "subscriptionsearchbatch",
    "subscriptionsitebudget",
    "webpushsubscription",
    "widgetregistration",
    "agentchat",
    "agenttask",
    "agenttaskrun",
    "agentinvocation",
    "channelinboundreceipt",
    "channelruletaskgrant",
    "workflow",
];
/// 其中同时是关键字或常用别名的名称：单凭出现过这个词不能断定在查这张表（如 `SELECT user`），只由表锁判断。
const COMMON_WORDS: [&str; 3] = ["site", "user", "message"];

/// 只读模式下拒绝的函数：读服务器文件、连接别的数据库、控制服务器，或执行文本形式的语句。
///
/// 前几类不受只读事务约束；最后一类会让词法检查看不到真正执行的内容。
const DENIED_FUNCTIONS: [&str; 21] = [
    "pg_read_",
    "pg_ls_",
    "pg_stat_file",
    "pg_logical_",
    "pg_replication_",
    "pg_create_",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_promote",
    "pg_switch_wal",
    "pg_notify",
    "lo_",
    "dblink",
    "get_raw_page",
    "query_to_xml",
    "table_to_xml",
    "schema_to_xml",
    "database_to_xml",
    "cursor_to_xml",
];
/// 同上，需要名称完全一致（避免误伤普通列名）。
const DENIED_NAMES: [&str; 2] = ["ts_stat", "ts_rewrite"];

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("固定的正则表达式")
}

static WRITE_KEYWORD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(insert|update|delete|drop|alter|truncate|create|replace)\b"));
static READ_STATEMENT: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^\s*(select|with|explain)\b"));
static WORD: LazyLock<Regex> = LazyLock::new(|| pattern("[A-Za-z_][A-Za-z0-9_]*"));
static LIMIT: LazyLock<Regex> = LazyLock::new(|| pattern(r"\blimit\s+\d+\b"));
static PROCEDURAL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^\s*(do|call)\b|\b(function|procedure|routine)\b"));
/// 读写数据库服务器上的文件或启动程序，不随事务撤销。
static SERVER_COPY: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^\s*copy\b"));
static COUNTED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\b(insert|update|delete|merge)\b"));
static DEFINITION: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)^\s*(create|drop|alter|grant|revoke|comment)\b"));

/// 遮蔽字面值与注释后的语句；长度（按字符）与原文一致。
struct Masked {
    /// 字面值、带引号的标识符与注释都换成空白
    code: String,
    /// 只去掉标识符的引号，保留名称
    revealed: String,
    /// 含有 `U&"…"` 写法的标识符
    unicode_identifier: bool,
}

fn quoted_end(sql: &[char], start: usize, quote: char, escaped: bool) -> Option<usize> {
    let closing = if quote == '[' { ']' } else { quote };
    let mut index = start + 1;
    while index < sql.len() {
        if escaped && sql[index] == '\\' {
            index += 2;
        } else if sql[index] == closing {
            if quote != '[' && sql.get(index + 1) == Some(&closing) {
                index += 2;
            } else {
                return Some(index + 1);
            }
        } else {
            index += 1;
        }
    }
    None
}

/// 块注释末尾，支持嵌套。
fn comment_end(sql: &[char], start: usize) -> Option<usize> {
    let mut depth = 1_usize;
    let mut index = start + 2;
    while index < sql.len() && depth > 0 {
        match (sql[index], sql.get(index + 1)) {
            ('/', Some('*')) => {
                depth += 1;
                index += 2;
            }
            ('*', Some('/')) => {
                depth -= 1;
                index += 2;
            }
            _ => index += 1,
        }
    }
    (depth == 0).then_some(index)
}

fn dollar_end(sql: &[char], start: usize) -> Option<usize> {
    let mut end = start + 1;
    while sql.get(end).is_some_and(|c| {
        *c == '_' || c.is_ascii_alphabetic() || (end > start + 1 && c.is_ascii_digit())
    }) {
        end += 1;
    }
    if sql.get(end) != Some(&'$') {
        return Some(start);
    }
    let tag = &sql[start..=end];
    let body = end + 1;
    sql[body..]
        .windows(tag.len())
        .position(|window| window == tag)
        .map(|found| body + found + tag.len())
}

fn is_word(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

/// 引号项或美元引号项的结束位置；不是时返回当前位置，没有闭合时为 `None`。
fn literal_end(sql: &[char], index: usize) -> Option<usize> {
    match sql[index] {
        quote @ ('\'' | '"' | '`' | '[') => {
            let escaped = quote == '\''
                && index > 0
                && matches!(sql[index - 1], 'e' | 'E')
                && (index < 2 || !is_word(sql[index - 2]));
            quoted_end(sql, index, quote, escaped)
        }
        '$' => dollar_end(sql, index),
        _ => Some(index),
    }
}

fn mask(sql: &str) -> Option<Masked> {
    let sql: Vec<char> = sql.chars().collect();
    let mut code = sql.clone();
    let mut revealed = sql.clone();
    let mut unicode_identifier = false;
    let mut index = 0;
    while index < sql.len() {
        let end = match (sql[index], sql.get(index + 1)) {
            ('-', Some('-')) => sql[index..]
                .iter()
                .position(|character| *character == '\n')
                .map_or(sql.len(), |found| index + found),
            ('/', Some('*')) => comment_end(&sql, index)?,
            _ => literal_end(&sql, index)?,
        };
        if end == index {
            index += 1;
            continue;
        }
        code[index..end].fill(' ');
        if matches!(sql[index], '"' | '`' | '[') {
            revealed[index] = ' ';
            revealed[end - 1] = ' ';
            unicode_identifier |= sql[index] == '"'
                && index >= 2
                && sql[index - 1] == '&'
                && matches!(sql[index - 2], 'u' | 'U');
        } else {
            revealed[index..end].fill(' ');
        }
        index = end;
    }
    Some(Masked {
        code: code.into_iter().collect(),
        revealed: revealed.into_iter().collect(),
        unicode_identifier,
    })
}

/// 去除首尾空白，以及注释之前唯一的语句终止符。
#[must_use]
pub fn normalize(sql: &str) -> String {
    let sql = py_strip(sql);
    if let Some(masked) = mask(sql)
        && masked.code.matches(';').count() == 1
        && py_strip(&masked.code).ends_with(';')
        && let Some(position) = masked.code.chars().position(|character| character == ';')
    {
        return sql
            .chars()
            .enumerate()
            .filter(|(index, _)| *index != position)
            .map(|(_, character)| character)
            .collect();
    }
    sql.to_owned()
}

/// 语句在当前模式下能否执行；拒绝时返回说明。
pub fn check(sql: &str, write: bool, show_secrets: bool) -> Result<(), String> {
    const NOT_ALLOWED: &str = "write statements require --write";
    let Some(masked) = mask(sql) else {
        return Err(NOT_ALLOWED.to_owned());
    };
    let words: Vec<String> = WORD
        .find_iter(&masked.revealed)
        .map(|word| word.as_str().to_ascii_lowercase())
        .collect();
    let named = |word: &String| {
        let word = word.as_str();
        SECRET_TABLES.contains(&word) && !COMMON_WORDS.contains(&word)
    };
    if !show_secrets && words.iter().any(named) {
        return Err(secrets_required());
    }
    let single = !py_end(&masked.code)
        .strip_suffix(';')
        .unwrap_or_else(|| py_end(&masked.code))
        .contains(';');
    if !single || py_strip(&masked.code).trim_matches(';').is_empty() {
        return Err(NOT_ALLOWED.to_owned());
    }
    if SERVER_COPY.is_match(&masked.code) {
        return Err("COPY is not allowed".to_owned());
    }
    if write {
        // 过程代码在语句文本里只是字面值，执行后也未必留得下访问痕迹，不能确认它没有读取凭据表。
        if !show_secrets && (masked.unicode_identifier || PROCEDURAL.is_match(&masked.code)) {
            return Err(secrets_required());
        }
        return Ok(());
    }
    if !READ_STATEMENT.is_match(&masked.code) || WRITE_KEYWORD.is_match(&masked.code) {
        return Err(NOT_ALLOWED.to_owned());
    }
    if masked.unicode_identifier {
        return Err("escaped identifiers (U&\"...\") are not allowed".to_owned());
    }
    let denied = |word: &&String| {
        DENIED_FUNCTIONS
            .iter()
            .any(|prefix| word.starts_with(prefix))
            || DENIED_NAMES.contains(&word.as_str())
    };
    match words.iter().find(denied) {
        Some(word) => Err(format!("{word} is not allowed in read-only queries")),
        None => Ok(()),
    }
}

/// 用到凭据表却没有显式允许时的说明。
pub(super) fn secrets_required() -> String {
    format!(
        "statements that may reach credential tables ({}) require show_secrets=true and confirmation",
        SECRET_TABLES.join(", ")
    )
}

fn py_end(text: &str) -> &str {
    text.trim_end_matches(|character: char| py_strip(&character.to_string()).is_empty())
}

/// 给没有 `LIMIT` 的普通 `SELECT` 补上行数上限。
#[must_use]
pub fn append_limit(sql: &str, limit: Option<u8>) -> String {
    let Some(limit) = limit else {
        return sql.to_owned();
    };
    let code = mask(sql).map(|masked| masked.code.to_lowercase());
    let code = code.unwrap_or_default();
    if !py_strip(&code).starts_with("select") || LIMIT.is_match(&code) {
        return sql.to_owned();
    }
    format!("{sql}\nLIMIT {limit}")
}

/// 没有返回行时的 `row_count`：定义类语句没有行数，Python 驱动给出 -1。
pub(super) fn row_count(sql: &str, affected: u64) -> i64 {
    let code = mask(sql).map(|masked| masked.code).unwrap_or_default();
    if affected == 0 && (DEFINITION.is_match(&code) || !COUNTED.is_match(&code)) {
        return -1;
    }
    i64::try_from(affected).unwrap_or(i64::MAX)
}
