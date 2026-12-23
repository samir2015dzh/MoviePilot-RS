//! 站点账号配置：一行一个站点，`域名|用户名|密码(|二次验证密钥)`。
//!
//! 按主机名整段比较，匹配不到就没有账号，绝不退而求其次用别的行；规则见 crate 说明的“账号只用在自己的站点上”。

use mp_site::domain::site_domain;
use mp_sitebridge::browser::BrowserCredentials;
use mp_torrent::pyurl::{Netloc, urlsplit_raw};

/// 四段写法里最后一段能当作密钥的最短长度，与登录时的判断一致。
const SECRET_LENGTH: usize = 16;

/// 一行账号；没有实现 `Debug`，免得密码进日志。
#[derive(Clone, PartialEq, Eq)]
struct Account {
    /// 第几行，从 1 开始。
    line: usize,
    /// 域名那一段里的主机名。
    host: String,
    /// 用户名、密码与二次验证密钥；写法有问题时是原因。
    credentials: Result<(String, String, String), &'static str>,
}

/// 全部账号，按书写次序。
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Accounts(Vec<Account>);

/// 给一个站点找账号的结果。
pub(crate) enum Found {
    /// 账号。
    Account(BrowserCredentials),
    /// 不能登录的原因，可以写进日志。
    None(String),
}

/// 地址或域名里的主机名：小写，去掉 `www.` 与末尾的点；取不出来时为空。
pub(crate) fn host_of(address: &str) -> String {
    let address = mp_config::py_strip(address);
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = urlsplit_raw(&format!("//{rest}"))
        .ok()
        .and_then(|url| Netloc(&url.netloc.unwrap_or_default()).hostname())
        .unwrap_or_default();
    let host = host.trim_end_matches('.');
    host.strip_prefix("www.").unwrap_or(host).to_owned()
}

/// 四段写法里的最后一段是不是二次验证：六到八位数字，或 Base32 密钥。密码里带 `|` 时拆出来的半截密码不是这个样子。
fn is_second_factor(text: &str) -> bool {
    let digits = (6..=8).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    let key = text.trim_end_matches('=');
    let base32 = |b: u8| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b);
    digits || (text.len() >= SECRET_LENGTH && !key.is_empty() && key.bytes().all(base32))
}

fn parse(line: &str) -> Result<(String, String, String), &'static str> {
    let parts: Vec<&str> = line.split('|').skip(1).collect();
    let (username, password, code) = match parts[..] {
        [username, password] => (username, password, ""),
        [username, password, code] => {
            let code = mp_config::py_strip(code);
            if !code.is_empty() && !is_second_factor(code) {
                return Err(
                    "第四段不是二次验证密钥，可能是密码里带有竖线，分不清哪一段是密码，没有使用",
                );
            }
            (username, password, code)
        }
        [_, _, _, ..] => return Err("竖线多于三个，分不清哪一段是密码，没有使用"),
        _ => return Err("格式应为 域名|用户名|密码(|二次验证密钥)"),
    };
    if username.is_empty() || password.is_empty() {
        return Err("没有写用户名或密码");
    }
    Ok((username.to_owned(), password.to_owned(), code.to_owned()))
}

impl Accounts {
    /// 解析配置，空行跳过；写错的行记下第几行和域名，内容不进日志。
    pub(crate) fn parse(text: &str) -> Self {
        let lines = text.split('\n').map(|line| line.trim_end_matches('\r'));
        let accounts = lines
            .enumerate()
            .filter(|(_, line)| !mp_config::py_strip(line).is_empty())
            .map(|(index, line)| Account {
                line: index + 1,
                // 没有竖线的一行可能整行都是密码，不当作域名。
                host: line
                    .split_once('|')
                    .map(|(address, _)| host_of(address))
                    .unwrap_or_default(),
                credentials: parse(line),
            });
        let accounts = Self(accounts.collect());
        for account in &accounts.0 {
            if let Err(reason) = account.credentials {
                let host = if account.host.is_empty() {
                    "域名不明"
                } else {
                    &account.host
                };
                tracing::error!("站点配置第 {} 行（{host}）有误：{reason}", account.line);
            }
        }
        accounts
    }

    /// 第一个写着这个站点的行：主机名相同，或写的是站点键（注册域）。
    fn line_for(&self, site_url: &str) -> Option<&Account> {
        let host = host_of(site_url);
        if host.is_empty() {
            return None;
        }
        let key = site_domain(Some(&format!("https://{host}/"))).unwrap_or_default();
        let mut accounts = self.0.iter();
        accounts.find(|account| account.host == host || (!key.is_empty() && account.host == key))
    }

    /// 站点的账号；没有匹配的行，或匹配的行写得有歧义时不给账号，也不再看后面的行。
    pub(crate) fn find(&self, site_url: &str) -> Found {
        match self.line_for(site_url) {
            Some(Account {
                credentials: Ok((username, password, code)),
                ..
            }) => Found::Account(BrowserCredentials {
                username: username.clone(),
                password: password.clone(),
                two_step_code: Some(code.clone()).filter(|code| !code.is_empty()),
            }),
            Some(Account {
                line,
                credentials: Err(reason),
                ..
            }) => Found::None(format!("站点配置第 {line} 行有误：{reason}")),
            None => {
                let host = host_of(site_url);
                let parent =
                    |a: &&Account| a.host.contains('.') && host.ends_with(&format!(".{}", a.host));
                Found::None(match self.0.iter().find(parent) {
                    Some(near) => format!(
                        "站点配置里没有 {host}；第 {} 行写的是上级域名 {}，要用在这个站点请写成 {host}",
                        near.line, near.host
                    ),
                    None => format!("站点配置里没有 {host}"),
                })
            }
        }
    }

    /// 站点用的账号在两份配置里是否一样。
    pub(crate) fn same_for(&self, other: &Self, site_url: &str) -> bool {
        let pick = |accounts: &Self| {
            let account = accounts.line_for(site_url);
            account.map(|account| account.credentials.clone())
        };
        pick(self) == pick(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 找到的用户名；找不到时为空。
    fn user(config: &str, url: &str) -> Option<String> {
        match Accounts::parse(config).find(url) {
            Found::Account(found) => Some(found.username),
            Found::None(_) => None,
        }
    }

    #[test]
    fn hosts_are_compared_whole() {
        let url = "https://pt.example.org/";
        for written in [
            "pt.example.org",
            " PT.Example.org ",
            "www.pt.example.org",
            "https://pt.example.org",
            "http://www.pt.example.org:8443/index.php?a=1",
            "pt.example.org/login.php",
            // 原插件只认注册域，旧配置多半这样写。
            "example.org",
        ] {
            assert_eq!(
                user(&format!("{written}|me|pw"), url).as_deref(),
                Some("me"),
                "{written}"
            );
        }
        // 只是包含、相似或属于别的主机，都不是这个站点。
        for written in [
            "",
            "org",
            "example",
            "e.org",
            "ple.org",
            "t.example.org",
            "other.example.org",
            "a.pt.example.org",
            "pt.example.org.evil.net",
            "example.net",
        ] {
            assert_eq!(user(&format!("{written}|me|pw"), url), None, "{written}");
        }
    }

    #[test]
    fn unmatched_site_never_gets_the_last_line() {
        let config = "a.example|first|pw1\nb.example|last|pw2";
        assert_eq!(user(config, "https://c.example/"), None);
        assert_eq!(user(config, "https://b.example/").as_deref(), Some("last"));
        assert_eq!(user("", "https://c.example/"), None);
        assert_eq!(user(config, ""), None);
    }

    #[test]
    fn multi_level_sites_need_their_full_name() {
        let url = "https://u2.dmhy.org/";
        assert_eq!(user("u2.dmhy.org|me|pw", url).as_deref(), Some("me"));
        assert_eq!(user("dmhy.org|me|pw", url), None);
        let Found::None(reason) = Accounts::parse("dmhy.org|me|pw").find(url) else {
            panic!("不应匹配");
        };
        assert!(reason.contains("第 1 行") && reason.contains("请写成 u2.dmhy.org"));
        assert_eq!(user("u2.dmhy.org|me|pw", "https://dmhy.org/"), None);
    }

    #[test]
    fn first_matching_line_decides() {
        let url = "https://pt.example.org/";
        let config = "example.org|first|pw\npt.example.org|second|pw";
        assert_eq!(user(config, url).as_deref(), Some("first"));
        // 第一行写得有歧义时不往后找，免得用错账号。
        assert_eq!(
            user("example.org|a|b|c|d\nexample.org|second|pw", url),
            None
        );
    }

    #[test]
    fn ambiguous_passwords_are_not_guessed() {
        let url = "https://a.example/";
        let code = |line: &str| match Accounts::parse(line).find(url) {
            Found::Account(found) => Some((found.password, found.two_step_code)),
            Found::None(_) => None,
        };
        let pw = |code: Option<&str>| Some(("pw".to_owned(), code.map(str::to_owned)));
        assert_eq!(code("a.example|me|pw"), pw(None));
        assert_eq!(code("a.example|me|pw\r"), pw(None));
        assert_eq!(code("a.example|me|pw|"), pw(None));
        assert_eq!(code("a.example|me|pw|123456"), pw(Some("123456")));
        let key = "JBSWY3DPEHPK3PXP";
        assert_eq!(code(&format!("a.example|me|pw|{key}")), pw(Some(key)));
        for line in [
            "a.example|me|pw|tail",
            "a.example|me|pw|12345",
            "a.example|me|pw|jbswy3dpehpk3pxp",
            "a.example|me|pw|JBSWY3DP|EHPK3PXP",
            "a.example|me",
            "a.example||pw",
            "a.example|me|",
            "a.example",
        ] {
            assert_eq!(code(line), None, "{line}");
        }
    }

    #[test]
    fn changes_are_seen_per_site() {
        let url = "https://a.example/";
        let old = Accounts::parse("a.example|me|old\nb.example|me|pw");
        let same = Accounts::parse("\nb.example|me|new\nhttps://www.a.example/|me|old");
        assert!(old.same_for(&same, url));
        assert!(!old.same_for(&same, "https://b.example/"));
        assert!(!old.same_for(&Accounts::parse("a.example|me|new"), url));
        assert!(!old.same_for(&Accounts::parse(""), url));
    }
}
