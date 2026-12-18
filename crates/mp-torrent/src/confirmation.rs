//! 首次下载确认页（`app/modules/indexer/download.py` 的 `is_download_confirmation`、
//! `parse_download_confirmation`）。
//!
//! Python 用 lxml（libxml2）解析 HTML，这里用 html5ever（`scraper`）；两者对严重畸形的页面（例如表单嵌套）
//! 的容错结果可能不同，站点实际返回的确认页是规范的简单表单。

use ego_tree::NodeRef;
use scraper::{Html, Node};

use crate::pyurl::{self, UrlError};

const MARKERS: [&str; 2] = ["下载种子文件", "下載種子檔案"];

/// `is_download_confirmation`：命中支持的确认提示时为 `true`。
#[must_use]
pub fn is_download_confirmation(content: &[u8]) -> bool {
    MARKERS.iter().any(|marker| {
        content
            .windows(marker.len())
            .any(|w| w == marker.as_bytes())
    })
}

/// 解析出的确认表单：提交地址与字段（保持 Python `dict` 的插入顺序与覆盖语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    /// 提交地址
    pub action: String,
    /// 表单字段
    pub data: Vec<(String, String)>,
}

fn attr<'a>(node: NodeRef<'a, Node>, name: &str) -> Option<&'a str> {
    node.value().as_element().and_then(|e| e.attr(name))
}

fn tag(node: NodeRef<'_, Node>) -> Option<&str> {
    node.value().as_element().map(scraper::node::Element::name)
}

/// lxml `el.text`：第一个子元素之前的文本。
fn leading_text(node: NodeRef<'_, Node>) -> String {
    let mut out = String::new();
    for child in node.children() {
        match child.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(_) => break,
            _ => {}
        }
    }
    out
}

/// lxml `TextareaElement.value`：文本内容（HTML 解析下 textarea 只含文本）。
fn all_text(node: NodeRef<'_, Node>) -> String {
    node.descendants()
        .filter_map(|n| match n.value() {
            Node::Text(text) => Some(&**text),
            _ => None,
        })
        .collect()
}

fn option_value(option: NodeRef<'_, Node>) -> String {
    attr(option, "value").map_or_else(
        || {
            leading_text(option)
                .trim_matches(pyurl::py_isspace)
                .to_owned()
        },
        str::to_owned,
    )
}

fn options(select: NodeRef<'_, Node>) -> Vec<NodeRef<'_, Node>> {
    select
        .descendants()
        .filter(|n| tag(*n) == Some("option"))
        .collect()
}

fn insert(data: &mut Vec<(String, String)>, name: &str, value: String) {
    if let Some(slot) = data.iter_mut().find(|(k, _)| k == name) {
        slot.1 = value;
    } else {
        data.push((name.to_owned(), value));
    }
}

/// lxml `FormElement.form_values()` 转为 `dict`。
fn form_values(form: NodeRef<'_, Node>) -> Vec<(String, String)> {
    let mut data = Vec::new();
    for el in form.descendants().skip(1) {
        let Some(name_tag) = tag(el) else { continue };
        if !matches!(name_tag, "select" | "input" | "textarea") {
            continue;
        }
        let name = attr(el, "name").unwrap_or("");
        if name.is_empty() || attr(el, "disabled").is_some() {
            continue;
        }
        match name_tag {
            "textarea" => insert(&mut data, name, all_text(el)),
            "select" => {
                let opts = options(el);
                if attr(el, "multiple").is_some() {
                    for option in opts.iter().filter(|o| attr(**o, "selected").is_some()) {
                        insert(&mut data, name, option_value(*option));
                    }
                } else {
                    let chosen = opts
                        .iter()
                        .rev()
                        .find(|o| attr(**o, "selected").is_some())
                        .or_else(|| opts.iter().find(|o| attr(**o, "disabled").is_none()));
                    if let Some(option) = chosen {
                        insert(&mut data, name, option_value(*option));
                    }
                }
            }
            _ => {
                let kind = attr(el, "type").unwrap_or("text").to_lowercase();
                let checkable = matches!(kind.as_str(), "checkbox" | "radio");
                let checked = attr(el, "checked").is_some();
                if checkable && !checked {
                    continue;
                }
                if matches!(kind.as_str(), "submit" | "image" | "reset" | "file") {
                    continue;
                }
                let value = if checkable {
                    Some(attr(el, "value").filter(|v| !v.is_empty()).unwrap_or("on"))
                } else {
                    attr(el, "value")
                };
                if let Some(value) = value {
                    insert(&mut data, name, value.to_owned());
                }
            }
        }
    }
    data
}

/// `XPath` `translate(@type, "SUBMIT", "submit")`。
fn translate_submit(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'S' => 's',
            'U' => 'u',
            'B' => 'b',
            'M' => 'm',
            'I' => 'i',
            'T' => 't',
            other => other,
        })
        .collect()
}

/// 表单中第一个带名称、未禁用的提交控件（文档顺序）。
fn first_submit(form: NodeRef<'_, Node>) -> Option<NodeRef<'_, Node>> {
    form.descendants().skip(1).find(|el| {
        let usable = attr(*el, "name").is_some() && attr(*el, "disabled").is_none();
        match tag(*el) {
            Some("input") => {
                usable && attr(*el, "type").is_some_and(|t| translate_submit(t) == "submit")
            }
            Some("button") => usable && attr(*el, "type").is_none_or(|t| t == "submit"),
            _ => false,
        }
    })
}

/// `urlsplit(url)[:2]` 与路径。
fn scheme_netloc_path(url: &str) -> Result<(String, String, String), UrlError> {
    let parts = pyurl::urlsplit_raw(url)?;
    Ok((
        parts.scheme.unwrap_or_default(),
        parts.netloc.unwrap_or_default(),
        parts.path,
    ))
}

/// `parse_download_confirmation`：解析下载确认表单，仅向当前下载端点提交有效控件。
///
/// 地址拼接出错时返回错误（Python 抛出 `ValueError`，由下载流程作为失败原因返回）。
pub fn parse_download_confirmation(
    text: &str,
    url: &str,
) -> Result<Option<Confirmation>, UrlError> {
    let document = Html::parse_document(text);
    let root = document.tree.root();
    for form in root.descendants().filter(|n| tag(*n) == Some("form")) {
        let action = attr(form, "action")
            .unwrap_or("")
            .trim_matches(pyurl::py_isspace);
        let target = if action.is_empty() || action == "?" {
            url.to_owned()
        } else {
            pyurl::urljoin(url, action)?
        };
        let origin = scheme_netloc_path(url)?;
        let destination = scheme_netloc_path(&target)?;
        let method = attr(form, "method").unwrap_or("post").to_lowercase();
        if destination != origin || method != "post" {
            continue;
        }
        let mut data = form_values(form);
        if let Some(submit) = first_submit(form) {
            let name = attr(submit, "name").unwrap_or("");
            insert(
                &mut data,
                name,
                attr(submit, "value").unwrap_or("").to_owned(),
            );
        }
        if !data.is_empty() {
            return Ok(Some(Confirmation {
                action: target,
                data,
            }));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_confirmation_form() {
        let html = r#"<html><body><p>下载种子文件</p>
            <form method="POST" action="download.php?id=1">
              <input type="hidden" name="id" value="1">
              <input type="checkbox" name="agree" checked>
              <input type="checkbox" name="skip">
              <select name="s"><option>a</option><option selected value="b">B</option></select>
              <input type="Submit" name="go" value="确认">
            </form></body></html>"#;
        let parsed = parse_download_confirmation(html, "https://pt.example/download.php?id=1")
            .unwrap()
            .unwrap();
        assert_eq!(parsed.action, "https://pt.example/download.php?id=1");
        assert_eq!(
            parsed.data,
            [
                ("id".to_owned(), "1".to_owned()),
                ("agree".to_owned(), "on".to_owned()),
                ("s".to_owned(), "b".to_owned()),
                ("go".to_owned(), "确认".to_owned()),
            ]
        );
        assert!(is_download_confirmation("<p>下載種子檔案</p>".as_bytes()));
    }

    #[test]
    fn rejects_other_endpoint() {
        let html = r#"<form method="post" action="/other.php"><input name="a" value="1"></form>"#;
        assert_eq!(
            parse_download_confirmation(html, "https://pt.example/download.php").unwrap(),
            None
        );
    }
}
