//! RSS 与 Atom 报文解析（Python `RssHelper` 的解析部分）。
//!
//! 生产环境先用上游 Rust 扩展（[`parse_fast`]）；扩展放弃的报文（裸 `&`、标签不成对、属性写错等）改用 lxml
//! 容错解析（[`parse_lenient`]）。两条路径的取值规则不同，各自照搬。

use jiff::tz::TimeZone;

use crate::date;
use crate::scan::{Event, ScanError, Scanner, Tag, push_reference};
use crate::xml::{Tree, TreeNode};

/// 单份报文最多处理的条目数。
pub const MAX_ITEMS: usize = 1000;

/// 一条订阅资源。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RssItem {
    /// 标题
    pub title: String,
    /// 种子链接；报文没有附件时取页面链接
    pub enclosure: String,
    /// 字节数，未知时为 0
    pub size: f64,
    /// 描述
    pub description: String,
    /// 页面链接
    pub link: String,
    /// 发布时间（`YYYY-MM-DD HH:MM:SS`）；宿主本地时间
    pub pubdate: Option<String>,
    /// 发布者昵称
    pub nickname: Option<String>,
}

/// `is_rss_document`：第一个元素是 RSS、Atom 或 RDF 根元素。
#[must_use]
pub fn is_rss_document(content: &str) -> bool {
    crate::xml::first_element(content)
        .is_some_and(|name| matches!(name.to_lowercase().as_str(), "rss" | "feed" | "rdf"))
}

/// 解析已确认是订阅的报文；超过 [`MAX_ITEMS`] 的条目被丢弃。报文无法解析时为 `None`。
#[must_use]
pub fn parse_items(xml: &str, tz: &TimeZone) -> Option<Vec<RssItem>> {
    if mp_config::py_strip(xml).starts_with('<') {
        match parse_fast(xml, MAX_ITEMS + 1, tz) {
            Ok(mut items) => {
                if items.len() > MAX_ITEMS {
                    tracing::warn!("RSS条目过多: 超过{MAX_ITEMS}，仅处理前{MAX_ITEMS}个");
                    items.truncate(MAX_ITEMS);
                }
                return Some(items);
            }
            Err(error) => tracing::debug!("RSS 快速解析失败，改用容错解析：{error}"),
        }
    }
    parse_lenient(xml, tz)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Title,
    Description,
    Link,
    Published,
    Creator,
}

/// 正在收集的条目；保存未去空白的原文，首个非空值生效。
#[derive(Debug, Default)]
struct Draft {
    title: String,
    description: String,
    link: String,
    enclosure: String,
    size: i64,
    published: String,
    creator: String,
}

impl Draft {
    fn slot(&mut self, field: Field) -> &mut String {
        match field {
            Field::Title => &mut self.title,
            Field::Description => &mut self.description,
            Field::Link => &mut self.link,
            Field::Published => &mut self.published,
            Field::Creator => &mut self.creator,
        }
    }

    /// 处理条目内的开始标签，返回需要收集文本的字段。
    fn open(&mut self, tag: Tag<'_>) -> Result<Option<Field>, ScanError> {
        Ok(match tag.local_name().as_str() {
            "title" => Some(Field::Title),
            "description" | "summary" => Some(Field::Description),
            "pubdate" | "published" | "updated" => Some(Field::Published),
            "creator" => Some(Field::Creator),
            "link" => self.link(tag)?,
            "enclosure" => {
                if self.enclosure.is_empty() {
                    let url = tag.attribute("url")?;
                    self.attach(url.as_deref(), tag)?;
                }
                None
            }
            _ => None,
        })
    }

    fn attach(&mut self, url: Option<&str>, tag: Tag<'_>) -> Result<(), ScanError> {
        if let Some(url) = url {
            url.trim().clone_into(&mut self.enclosure);
        }
        if let Some(length) = tag.attribute("length")? {
            self.size = length.trim().parse().unwrap_or(0);
        }
        Ok(())
    }

    /// 带 `href` 的链接按 `rel` 归类，不带的收集标签文本。
    fn link(&mut self, tag: Tag<'_>) -> Result<Option<Field>, ScanError> {
        let rel = tag.attribute("rel")?.unwrap_or_default();
        let Some(href) = tag.attribute("href")? else {
            return Ok(Some(Field::Link));
        };
        match rel.trim().to_ascii_lowercase().as_str() {
            "" | "alternate" => {
                if self.link.is_empty() {
                    href.trim().clone_into(&mut self.link);
                }
            }
            "enclosure" if self.enclosure.is_empty() => self.attach(Some(&href), tag)?,
            _ => {}
        }
        Ok(None)
    }

    /// 完成条目；缺标题，或既没有链接也没有附件时丢弃。
    fn finish(self, tz: &TimeZone) -> Result<Option<RssItem>, ScanError> {
        let title = self.title.trim().to_owned();
        let link = self.link.trim().to_owned();
        let mut enclosure = self.enclosure;
        if enclosure.is_empty() {
            enclosure.clone_from(&link);
        }
        if title.is_empty() || enclosure.is_empty() {
            return Ok(None);
        }
        let published = date::parse(&self.published, tz)
            .map_err(|date::YearOutOfRange| "year must be in 1..9999".to_owned())?;
        let creator = self.creator.trim();
        #[expect(clippy::cast_precision_loss, reason = "Python 同样转换为浮点数")]
        let size = self.size as f64;
        Ok(Some(RssItem {
            title,
            enclosure,
            size,
            description: self.description.trim().to_owned(),
            link,
            pubdate: published.map(date::text),
            nickname: (!creator.is_empty()).then(|| creator.to_owned()),
        }))
    }
}

/// 上游扩展的 `parse_rss_items_fast`：报文有语法错误时返回原因，已读到的条目作废。
///
/// # Errors
///
/// 语法错误或发布时间超出可表示的年份。
pub fn parse_fast(xml: &str, max_items: usize, tz: &TimeZone) -> Result<Vec<RssItem>, String> {
    let mut scanner = Scanner::new(xml);
    let mut items = Vec::new();
    let mut depth = 0_usize;
    let mut item: Option<(usize, Draft)> = None;
    // 正在收集文本的字段：期间不再识别其他文本字段，链接与附件的属性照常读取。
    let mut field: Option<(usize, Field)> = None;
    while let Some(event) = scanner.next()? {
        match event {
            Event::Start(tag) => {
                depth += 1;
                if let Some((_, draft)) = &mut item {
                    // 已有值的字段不再收集，内部的标签照常处理。
                    let wanted = draft.open(tag)?.filter(|kind| draft.slot(*kind).is_empty());
                    if let Some(kind) = wanted.filter(|_| field.is_none()) {
                        field = Some((depth, kind));
                    }
                } else if matches!(tag.local_name().as_str(), "item" | "entry") {
                    item = Some((depth, Draft::default()));
                }
            }
            Event::Empty(tag) => {
                if let Some((_, draft)) = &mut item {
                    draft.open(tag)?;
                }
            }
            Event::Text(text) => {
                if let (Some((_, draft)), Some((_, kind))) = (&mut item, field) {
                    draft.slot(kind).push_str(text);
                }
            }
            Event::Reference(name) => {
                if let (Some((_, draft)), Some((_, kind))) = (&mut item, field) {
                    push_reference(draft.slot(kind), name)?;
                }
            }
            Event::End => {
                field = field.filter(|(at, _)| *at != depth);
                if let Some((_, draft)) = item.take_if(|(at, _)| *at == depth)
                    && let Some(done) = draft.finish(tz)?
                {
                    items.push(done);
                    if items.len() >= max_items {
                        break;
                    }
                }
                depth -= 1;
            }
        }
    }
    Ok(items)
}

/// `isdigit` 成立时按整数转换，否则为 0；上标数字能通过 `isdigit` 却转换失败，整条作废（`None`）。
///
/// 只支持 ASCII 与全角数字，其他文字的数字按 0 处理。
fn digits(text: &str) -> Option<f64> {
    let superscript = |c| {
        matches!(
            c,
            '\u{b2}' | '\u{b3}' | '\u{b9}' | '\u{2070}' | '\u{2074}'..='\u{2079}'
        )
    };
    let mut ascii = String::with_capacity(text.len());
    let mut failed = false;
    if text.is_empty() {
        return Some(0.0);
    }
    for c in text.chars() {
        match c {
            '0'..='9' => ascii.push(c),
            '\u{ff10}'..='\u{ff19}' => ascii.push(char::from_digit(u32::from(c) - 0xff10, 10)?),
            _ if superscript(c) => failed = true,
            _ => return Some(0.0),
        }
    }
    if failed {
        None
    } else {
        Some(ascii.parse().unwrap_or(0.0))
    }
}

/// lxml 容错解析；没有根元素时为 `None`。
#[must_use]
pub fn parse_lenient(xml: &str, tz: &TimeZone) -> Option<Vec<RssItem>> {
    let tree = Tree::parse(xml);
    let root = tree.root()?;
    let nodes: Vec<_> = root
        .descendants()
        .filter(|n| n.is("item") || n.is("entry"))
        .take(MAX_ITEMS + 1)
        .collect();
    if nodes.len() > MAX_ITEMS {
        tracing::warn!("RSS条目过多，仅处理前{MAX_ITEMS}个");
    }
    Some(
        nodes
            .into_iter()
            .take(MAX_ITEMS)
            .filter_map(|node| lenient_item(node, tz))
            .collect(),
    )
}

fn lenient_item(item: TreeNode<'_>, tz: &TimeZone) -> Option<RssItem> {
    // 含损坏字符的文本在 lxml 里取值即出错，整条作废。
    let intact = |text: String| (!text.contains(crate::xml::BROKEN)).then_some(text);
    let text =
        |node: Option<TreeNode<'_>>| intact(node.and_then(TreeNode::text).unwrap_or_default());
    let attribute = |node: Option<TreeNode<'_>>, name: &str| {
        intact(
            node.and_then(|n| n.get(name))
                .unwrap_or_default()
                .to_owned(),
        )
    };
    let first = |names: &[&str]| {
        item.descendants()
            .find(|n| names.iter().any(|name| n.is(name)))
    };
    let title = text(first(&["title"]))?;
    if title.is_empty() {
        return None;
    }
    let link_node = first(&["link"]);
    let mut link = text(link_node)?;
    if link.is_empty() {
        link = attribute(link_node, "href")?;
    }
    let attachment = first(&["enclosure"]);
    let mut enclosure = attribute(attachment, "url")?;
    if enclosure.is_empty() {
        enclosure.clone_from(&link);
    }
    if enclosure.is_empty() {
        return None;
    }
    let size = digits(&attribute(attachment, "length")?)?;
    let dates = ["pubDate", "published", "updated"];
    let published = item
        .children()
        .find(|n| dates.iter().any(|name| n.is(name)))
        .or_else(|| item.descendants().find(|n| dates.contains(&n.local_name())));
    // 认识的写法若换算后超出可表示的年份，Python 会抛错并跳过整条。
    let pubdate = match date::lenient(&text(published)?) {
        Some(time) => Some(time.to_local(tz)?),
        None => None,
    };
    let nickname = text(item.descendants().find(|n| n.local_name() == "creator"))?;
    Some(RssItem {
        title,
        enclosure,
        size,
        description: text(first(&["description", "summary"]))?,
        link,
        pubdate,
        nickname: (!nickname.is_empty()).then_some(nickname),
    })
}
