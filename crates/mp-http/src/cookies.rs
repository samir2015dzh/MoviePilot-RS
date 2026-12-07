//! Cookie 字符串解析与请求内 Cookie 存储。

use indexmap::IndexMap;

/// 有序的 Cookie 名值表，语义同 Python `dict`：重复的名字保留首次出现的位置、取最后的值。
pub type Cookies = IndexMap<String, String>;

/// 把 `Cookie` 请求头字符串解析为名值表（Python `cookie_parse`）。
///
/// 按 `;` 切分，每段只在第一个 `=` 处分开，名与值各自去掉首尾空白；没有 `=` 的段忽略。
/// 值按原样保留（百分号编码可能是签名的一部分，不解码）。
#[must_use]
pub fn cookie_parse(cookies: &str) -> Cookies {
    let mut out = Cookies::new();
    for part in cookies.split(';') {
        if let Some((name, value)) = part.split_once('=') {
            out.insert(
                mp_config::py_strip(name).to_owned(),
                mp_config::py_strip(value).to_owned(),
            );
        }
    }
    out
}

/// 把名值表拼成 `Cookie` 请求头的值。
#[must_use]
pub fn cookie_header(cookies: &Cookies) -> String {
    cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}
