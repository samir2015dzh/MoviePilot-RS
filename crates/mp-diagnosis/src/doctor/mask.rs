//! 去掉报告文字里的凭据。
//!
//! [`mask_text`] 与 Python `_mask_text` 一致，扫描日志时使用。[`Secrets`] 在输出前再处理一遍，比 Python 严：整行
//! Cookie、`Authorization`、JSON 写法的密钥、Telegram 机器人令牌，以及当前部署设置里全部密钥字段的值。

use std::sync::LazyLock;

use mp_config::Settings;
use mp_resource::fetch::mask_url_credentials;
use regex::{NoExpand, Regex};

const MASK: &str = "<REDACTED>";
/// 短于这个长度的配置值不逐字替换，避免把普通词语当成密钥。
const MIN_SECRET_CHARS: usize = 6;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定正则")
}

/// 遮盖日志行里的令牌、口令、Cookie 与地址中的凭据。
#[must_use]
pub fn mask_text(text: &str) -> String {
    static VALUE: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"(?i)(api[_-]?token|token|password|secret|cookie)(\s*[:=]\s*)[^\s&]+")
    });
    static GITHUB: LazyLock<Regex> =
        LazyLock::new(|| regex(r"\bghp_[A-Za-z0-9]{20,}\b|\bgithub_pat_[A-Za-z0-9_]{20,}\b"));
    let text = VALUE.replace_all(text, format!("${{1}}${{2}}{MASK}"));
    mask_url_credentials(&GITHUB.replace_all(&text, NoExpand(MASK)))
}

/// 部署设置里的密钥值。
#[derive(Clone, Default)]
pub struct Secrets(Vec<String>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({})", self.0.len())
    }
}

impl Secrets {
    /// 收集全部密钥字段与代理口令的当前值；与默认值相同或过短的不收。
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        let defaults = mp_config::SettingValues::defaults(settings.environment());
        let mut values: Vec<String> = mp_config::FIELDS
            .iter()
            // 代理地址只有口令是密钥。
            .filter(|field| field.hides_value() && field.name != "PROXY_HOST")
            .filter_map(|field| {
                let value = settings.get(field.name)?;
                (Some(&value) != defaults.get(field.name).as_ref()).then(|| value.py_str())
            })
            .collect();
        if let Some(password) = settings.proxy_server().and_then(|proxy| proxy.password) {
            values.push(password);
        }
        // 原样写法，也包括没有协议因而解析不出口令的地址。
        let proxy = settings.proxy_host.as_deref().unwrap_or_default();
        if let Some((account, _)) = proxy.rsplit_once('@') {
            let account = account.split_once("://").map_or(account, |(_, rest)| rest);
            values.extend(account.split_once(':').map(|(_, word)| word.to_owned()));
        }
        for value in &mut values {
            *value = mp_config::py_strip(value).to_owned();
        }
        values.retain(|value| value.chars().count() >= MIN_SECRET_CHARS);
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        Self(values)
    }

    /// 遮盖一段要输出的文字；可以包含多行。
    #[must_use]
    pub fn clean(&self, text: &str) -> String {
        static HEADER: LazyLock<Regex> =
            LazyLock::new(|| regex(r"(?im)(\bcookie\s*:[ \t]*)[^\r\n]+"));
        static AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| {
            regex(
                r#"(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|digest|token)\s+)?[^\s"',}]+"#,
            )
        });
        static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
            regex(
                r#"(?i)(["'](?:[a-z0-9]+[-_])*(?:passkey|rsskey|authkey|api[-_]?key|access[-_]?key|secret[-_]?key|secret|password|passwd|pwd|token|cookie)["']\s*:\s*)(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,}"']+)"#,
            )
        });
        static BOT: LazyLock<Regex> = LazyLock::new(|| regex(r"\d{6,}:[A-Za-z0-9_-]{30,}"));
        let mut text = mask_text(text);
        for secret in &self.0 {
            text = text.replace(secret.as_str(), MASK);
        }
        for pattern in [&HEADER, &AUTHORIZATION, &QUOTED] {
            text = pattern
                .replace_all(&text, format!("${{1}}{MASK}"))
                .into_owned();
        }
        BOT.replace_all(&text, NoExpand(MASK)).into_owned()
    }
}
