//! 站点字段选择器。
//!
//! 两套求值，与生产环境 Python 调用 Rust 扩展、扩展编译不了时回退 `PyQuery` 的分工一致：
//!
//! - **扩展语义**：移植自上游 moviepilot-rust `src/indexer/selector.rs`（GPL-3.0-or-later）。标准 CSS 交给
//!   `scraper`，额外支持 `PyQuery` 的 `:has("selector")` 写法，`table > tr` 自动补 `tbody` 变体。
//! - **`PyQuery` 语义**：扩展编译不了的选择器（jQuery 伪类 `:eq`、`:gt`、`:lt`、`:first`、`:last`、`:even`、
//!   `:odd`、`:contains`、`:parent`、`:header` 与非字符串写法的 `:has`）按 `PyQuery` 翻译成 `XPath` 后的语义求值：
//!   第一段相对上下文取 `descendant-or-self`，下标在全部匹配里计数；后续各段的下标在同一父元素（`>` 与空格）
//!   或同一上下文（`+`、`~`）的匹配里计数；伪类条件在普通 CSS 条件之后、彼此同时成立。

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use ego_tree::NodeId;
use regex::Regex;
use scraper::{ElementRef, Selector};

static HAS_QUOTED_SELECTOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#":has\(\s*"([^"]+)"\s*\)|:has\(\s*'([^']+)'\s*\)"#).expect("固定正则")
});
static HAS_SELECTOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#":has\(\s*(?:"([^"]+)"|'([^']+)'|([^)]*))\s*\)"#).expect("固定正则")
});
static TABLE_DIRECT_TR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(table[^>,]*?)\s*>\s*(tr(?:[^\s>,]*)?)").expect("固定正则"));

/// 扩展语义的选择器计划。
pub(crate) enum SelectorPlan {
    /// 标准 CSS。
    Direct(Selector),
    /// `base:has(inner) [> suffix]`。
    Has {
        base: Selector,
        inner: Selector,
        suffix: Option<Selector>,
    },
}

/// 一个可求值的选择器：优先扩展语义，扩展编译不了时用 `PyQuery` 语义。
pub(crate) enum SiteSelector {
    /// 扩展能编译的选择器。
    Native(SelectorPlan),
    /// `PyQuery` 语义的选择器。
    Query(JqSelector),
}

impl SiteSelector {
    /// 编译站点选择器；两种语义都编译不了时返回 `None`。
    pub(crate) fn compile(text: &str) -> Option<Self> {
        parse_selector_plan(text)
            .map(Self::Native)
            .or_else(|| JqSelector::compile(text).map(Self::Query))
    }

    /// 是否走扩展语义。
    pub(crate) fn is_native(&self) -> bool {
        matches!(self, Self::Native(_))
    }

    /// 在 `root` 下求值，按文档顺序返回匹配元素。
    pub(crate) fn select<'a>(&self, root: ElementRef<'a>) -> Vec<ElementRef<'a>> {
        match self {
            Self::Native(plan) => select_with_plan(root, plan),
            Self::Query(query) => query.select(root, true),
        }
    }

    /// `root` 下是否有匹配元素。
    pub(crate) fn exists(&self, root: ElementRef<'_>) -> bool {
        match self {
            Self::Native(plan) => !select_with_plan(root, plan).is_empty(),
            Self::Query(query) => !query.select(root, true).is_empty(),
        }
    }
}

/// 字段查询配置（选择器、属性、移除、`contents`、`index`）。
pub(crate) struct QuerySpec {
    pub(crate) selector_text: String,
    pub(crate) selector: SiteSelector,
    pub(crate) attribute: Option<String>,
    remove: Remove,
    pub(crate) contents: Option<i64>,
    pub(crate) index: Option<i64>,
}

enum Remove {
    Native(Vec<Selector>),
    Query(Vec<JqSelector>),
}

impl QuerySpec {
    /// 编译字段查询。扩展语义要求选择器与全部移除选择器都能编译，否则整条按 `PyQuery` 语义编译。
    pub(crate) fn compile(
        selector_text: String,
        attribute: Option<String>,
        remove_selector_texts: &[String],
        contents: Option<i64>,
        index: Option<i64>,
    ) -> Option<Self> {
        let native = parse_selector_plan(&selector_text).and_then(|plan| {
            let removes = remove_selector_texts
                .iter()
                .map(|text| parse_css_selector(text))
                .collect::<Option<Vec<_>>>()?;
            Some((SiteSelector::Native(plan), Remove::Native(removes)))
        });
        let (selector, remove) = if let Some(compiled) = native {
            compiled
        } else {
            let selector = SiteSelector::Query(JqSelector::compile(&selector_text)?);
            let removes = remove_selector_texts
                .iter()
                .map(|text| JqSelector::compile(text))
                .collect::<Option<Vec<_>>>()?;
            (selector, Remove::Query(removes))
        };
        Some(Self {
            selector_text,
            selector,
            attribute,
            remove,
            contents,
            index,
        })
    }

    /// 是否完整走扩展语义。
    pub(crate) fn is_native(&self) -> bool {
        self.selector.is_native()
    }

    /// 查询全部匹配的文本或属性值。
    pub(crate) fn all_values(&self, row: ElementRef<'_>) -> Vec<String> {
        self.selector
            .select(row)
            .into_iter()
            .map(|element| match self.attribute.as_deref() {
                Some(attribute) => element.value().attr(attribute).unwrap_or("").to_string(),
                None => self.element_text(element),
            })
            .collect()
    }

    /// 查询第一个符合 `contents`/`index` 规则的值。
    pub(crate) fn first_value(&self, row: ElementRef<'_>) -> Option<String> {
        let values = self.all_values(row);
        if values.is_empty() {
            return None;
        }
        if let Some(contents) = self.contents {
            let lines: Vec<&str> = values[0].split('\n').collect();
            return pick_indexed_item(&lines, contents).map(|item| (*item).to_string());
        }
        if let Some(index) = self.index {
            return pick_indexed_item(&values, index).cloned();
        }
        values.into_iter().next()
    }

    fn element_text(&self, element: ElementRef<'_>) -> String {
        if !self.selector.is_native()
            && let Remove::Query(selectors) = &self.remove
            && selectors.is_empty()
        {
            return pyquery_text(element, &HashSet::new());
        }
        match &self.remove {
            Remove::Native(selectors) => normalize_element_text(element, |candidate| {
                selectors
                    .iter()
                    .any(|selector| selector.matches(&candidate))
            }),
            Remove::Query(selectors) => {
                let removed: HashSet<NodeId> = selectors
                    .iter()
                    .flat_map(|selector| selector.select(element, true))
                    .map(|matched| matched.id())
                    .filter(|id| *id != element.id())
                    .collect();
                pyquery_text(element, &removed)
            }
        }
    }
}

/// 解析标准 CSS，保留 `table > tr` 的 tbody 兼容扩展（上游 `parse_css_selector`）。
pub(crate) fn parse_css_selector(selector_text: &str) -> Option<Selector> {
    if selector_text == "*" {
        return Selector::parse("*").ok();
    }
    let normalized = normalize_pyquery_selector(selector_text);
    let expanded = expand_table_direct_tr_selector(&normalized);
    if let Ok(selector) = Selector::parse(&expanded) {
        return Some(selector);
    }
    if expanded != normalized
        && let Ok(selector) = Selector::parse(&normalized)
    {
        return Some(selector);
    }
    Selector::parse(selector_text).ok()
}

/// 编译扩展语义的选择器计划（上游 `parse_selector_plan`）。
pub(crate) fn parse_selector_plan(selector_text: &str) -> Option<SelectorPlan> {
    let Some(captures) = HAS_SELECTOR_RE.captures(selector_text) else {
        return parse_css_selector(selector_text).map(SelectorPlan::Direct);
    };
    let matched = captures.get(0)?;
    let prefix = selector_text[..matched.start()].trim();
    let suffix = selector_text[matched.end()..].trim();
    let inner = captures
        .get(1)
        .or_else(|| captures.get(2))
        .or_else(|| captures.get(3))?
        .as_str()
        .trim();
    let base = parse_css_selector(prefix)?;
    let inner = parse_css_selector(inner)?;
    let suffix = if suffix.is_empty() {
        None
    } else {
        Some(parse_css_selector(suffix.trim_start_matches('>').trim())?)
    };
    Some(SelectorPlan::Has {
        base,
        inner,
        suffix,
    })
}

/// 执行扩展语义的选择器计划。
pub(crate) fn select_with_plan<'a>(
    root: ElementRef<'a>,
    plan: &SelectorPlan,
) -> Vec<ElementRef<'a>> {
    match plan {
        SelectorPlan::Direct(selector) => root.select(selector).collect(),
        SelectorPlan::Has {
            base,
            inner,
            suffix,
        } => {
            let bases = root
                .select(base)
                .filter(|element| element.select(inner).next().is_some());
            match suffix {
                Some(suffix) => bases.flat_map(|base| base.select(suffix)).collect(),
                None => bases.collect(),
            }
        }
    }
}

fn normalize_pyquery_selector(selector_text: &str) -> String {
    HAS_QUOTED_SELECTOR_RE
        .replace_all(selector_text, |captures: &regex::Captures<'_>| {
            let inner = captures
                .get(1)
                .or_else(|| captures.get(2))
                .map(|item| item.as_str())
                .unwrap_or_default();
            format!(":has({inner})")
        })
        .into_owned()
}

fn expand_table_direct_tr_selector(selector_text: &str) -> String {
    let expanded = TABLE_DIRECT_TR_RE.replace_all(selector_text, "$1 > tbody > $2");
    if expanded == selector_text {
        return selector_text.to_string();
    }
    format!("{selector_text}, {expanded}")
}

/// 按 Python 列表语义读取正负下标。
pub(crate) fn pick_indexed_item<T>(items: &[T], index: i64) -> Option<&T> {
    let len = i64::try_from(items.len()).ok()?;
    let resolved = if index < 0 { len + index } else { index };
    usize::try_from(resolved)
        .ok()
        .and_then(|resolved| items.get(resolved))
}

/// 拼接元素内的文本节点并折叠空白（上游 `normalize_element_text`）；被移除的子树不计入，元素自身不会被移除。
fn normalize_element_text(
    element: ElementRef<'_>,
    removed: impl Fn(ElementRef<'_>) -> bool,
) -> String {
    let mut rendered = String::new();
    for node in element.descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        let mut parent = node.parent().and_then(ElementRef::wrap);
        let mut skip = false;
        while let Some(current) = parent {
            if current == element {
                break;
            }
            if removed(current) {
                skip = true;
                break;
            }
            parent = current.parent().and_then(ElementRef::wrap);
        }
        if !skip {
            rendered.push_str(text);
        }
    }
    rendered.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `PyQuery` `.text()` 的行内标签，其余标签前后插入换行。
const INLINE_TAGS: [&str; 32] = [
    "a", "abbr", "acronym", "b", "bdo", "big", "br", "button", "cite", "code", "dfn", "em", "i",
    "img", "input", "kbd", "label", "map", "object", "q", "samp", "script", "select", "small",
    "span", "strong", "sub", "sup", "textarea", "time", "tt", "var",
];

enum TextPart {
    Text(String),
    /// 块级元素边界插入的换行（连续多个合并）。
    Block,
    /// `<br>` 换行。
    Separator,
}

/// `PyQuery` `extract_text(squash_space=True)`：块级边界换行、`<br>` 换行，连续空白折叠成一个空格，
/// 被移除的子树不计入（其后的文本保留）。
pub(crate) fn pyquery_text(element: ElementRef<'_>, removed: &HashSet<NodeId>) -> String {
    fn walk(
        node: ego_tree::NodeRef<'_, scraper::Node>,
        removed: &HashSet<NodeId>,
        parts: &mut Vec<TextPart>,
    ) {
        match node.value() {
            scraper::Node::Text(text) => parts.push(TextPart::Text(text.to_string())),
            scraper::Node::Element(element) => {
                if removed.contains(&node.id()) {
                    return;
                }
                let name = element.name();
                let inline = INLINE_TAGS.contains(&name);
                if name == "br" {
                    parts.push(TextPart::Separator);
                } else if !inline {
                    parts.push(TextPart::Block);
                }
                for child in node.children() {
                    walk(child, removed, parts);
                }
                if !inline && name != "br" {
                    parts.push(TextPart::Block);
                }
            }
            _ => {}
        }
    }
    fn squash(parts: Vec<TextPart>) -> Vec<TextPart> {
        let mut output = Vec::with_capacity(parts.len());
        let mut last_block = false;
        for part in parts {
            match part {
                TextPart::Block if last_block => {}
                TextPart::Block => {
                    output.push(TextPart::Block);
                    last_block = true;
                }
                other => {
                    output.push(other);
                    last_block = false;
                }
            }
        }
        output
    }
    fn strip(mut parts: Vec<TextPart>) -> Vec<TextPart> {
        let Some(start) = parts
            .iter()
            .position(|part| matches!(part, TextPart::Text(_)))
        else {
            return parts;
        };
        let end = parts
            .iter()
            .rposition(|part| matches!(part, TextPart::Text(_)))
            .unwrap_or(start);
        parts.truncate(end + 1);
        parts.drain(..start);
        parts
    }
    fn merge(parts: Vec<TextPart>) -> Vec<TextPart> {
        let mut output = Vec::new();
        let mut buffer = String::new();
        let flush = |buffer: &mut String, output: &mut Vec<TextPart>| {
            if !buffer.is_empty() {
                let squashed = squash_html_whitespace(buffer);
                let item = squashed.trim();
                if !item.is_empty() {
                    output.push(TextPart::Text(item.to_string()));
                }
                buffer.clear();
            }
        };
        for part in parts {
            match part {
                TextPart::Text(text) => buffer.push_str(&text),
                other => {
                    flush(&mut buffer, &mut output);
                    output.push(other);
                }
            }
        }
        flush(&mut buffer, &mut output);
        output
    }
    let mut parts = Vec::new();
    walk(*element, removed, &mut parts);
    let parts = strip(squash(merge(strip(squash(parts)))));
    let mut result = String::new();
    for part in parts {
        match part {
            TextPart::Text(text) => result.push_str(&text),
            TextPart::Block | TextPart::Separator => result.push('\n'),
        }
    }
    result.trim().to_string()
}

/// HTML 空白（空格、制表、换页、零宽空格、换行、回车）连续出现时折叠成一个空格。
fn squash_html_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if matches!(ch, ' ' | '\t' | '\x0c' | '\u{200b}' | '\n' | '\r') {
            if !in_space {
                output.push(' ');
            }
            in_space = true;
        } else {
            output.push(ch);
            in_space = false;
        }
    }
    output
}

// ---------------------------------------------------------------------------
// PyQuery 语义
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

enum Condition {
    Parent,
    Header,
}

enum Post {
    Eq(i64),
    Gt(i64),
    Lt(i64),
    First,
    Last,
    Even,
    Odd,
    Contains(String),
    Has(JqSelector),
}

struct Compound {
    css: Selector,
    conditions: Vec<Condition>,
    posts: Vec<Post>,
}

struct Complex {
    steps: Vec<(Combinator, Compound)>,
}

/// `PyQuery` 语义的选择器组（逗号分隔）。
pub(crate) struct JqSelector {
    items: Vec<Complex>,
}

fn split_top_level(text: &str, separators: &[char]) -> Vec<(Option<char>, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth_paren = 0_i32;
    let mut depth_bracket = 0_i32;
    let mut quote: Option<char> = None;
    let mut pending: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            current.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' => {
                depth_paren += 1;
                current.push(ch);
            }
            ')' => {
                depth_paren -= 1;
                current.push(ch);
            }
            '[' => {
                depth_bracket += 1;
                current.push(ch);
            }
            ']' => {
                depth_bracket -= 1;
                current.push(ch);
            }
            _ if depth_paren == 0 && depth_bracket == 0 && separators.contains(&ch) => {
                parts.push((pending, std::mem::take(&mut current)));
                pending = Some(ch);
            }
            _ => current.push(ch),
        }
    }
    parts.push((pending, current));
    parts
}

impl JqSelector {
    /// 按 `PyQuery` 语义编译选择器组；有不支持的写法时返回 `None`。
    pub(crate) fn compile(text: &str) -> Option<Self> {
        let items = split_top_level(text, &[','])
            .into_iter()
            .map(|(_, item)| Complex::compile(item.trim()))
            .collect::<Option<Vec<_>>>()?;
        (!items.is_empty()).then_some(Self { items })
    }

    /// 在 `root` 下求值；`include_self` 为真时第一段可以匹配 `root` 自身。结果按文档顺序去重。
    fn select<'a>(&self, root: ElementRef<'a>, include_self: bool) -> Vec<ElementRef<'a>> {
        let mut seen = HashSet::new();
        let mut matched = Vec::new();
        for item in &self.items {
            for element in item.select(root, include_self) {
                if seen.insert(element.id()) {
                    matched.push(element);
                }
            }
        }
        if self.items.len() > 1 {
            let order = document_order(root);
            matched.sort_by_key(|element| order.get(&element.id()).copied().unwrap_or(usize::MAX));
        }
        matched
    }
}

impl Complex {
    fn compile(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        // 先把组合符两侧的空白规整成单个分隔，再按顶层空白与 > + ~ 切段。
        let mut steps = Vec::new();
        let mut combinator = Combinator::Descendant;
        let mut pending_combinator: Option<Combinator> = None;
        for (_, token) in split_top_level(text, &[' ', '\t', '\n', '\r', '\x0c']) {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            for (separator, piece) in split_top_level(token, &['>', '+', '~']) {
                if let Some(separator) = separator {
                    pending_combinator = Some(match separator {
                        '>' => Combinator::Child,
                        '+' => Combinator::Adjacent,
                        _ => Combinator::Sibling,
                    });
                }
                let piece = piece.trim();
                if piece.is_empty() {
                    continue;
                }
                if !steps.is_empty() {
                    combinator = pending_combinator.take().unwrap_or(Combinator::Descendant);
                } else if pending_combinator.take().is_some() {
                    return None;
                }
                steps.push((combinator, Compound::compile(piece)?));
                combinator = Combinator::Descendant;
            }
        }
        if steps.is_empty() || pending_combinator.is_some() {
            return None;
        }
        Some(Self { steps })
    }

    fn select<'a>(&self, root: ElementRef<'a>, include_self: bool) -> Vec<ElementRef<'a>> {
        let order = document_order(root);
        let mut contexts: Vec<ElementRef<'a>> = Vec::new();
        for (index, (combinator, compound)) in self.steps.iter().enumerate() {
            let groups: Vec<Vec<ElementRef<'a>>> = if index == 0 {
                let candidates = root
                    .descendants()
                    .filter_map(ElementRef::wrap)
                    .filter(|element| include_self || *element != root)
                    .filter(|element| compound.matches_conditions(*element))
                    .collect();
                vec![candidates]
            } else {
                step_groups(&contexts, *combinator, compound)
            };
            let mut seen = HashSet::new();
            let mut next = Vec::new();
            for group in groups {
                let total = group.len();
                for (position, element) in group.into_iter().enumerate() {
                    if compound.matches_posts(element, position, total) && seen.insert(element.id())
                    {
                        next.push(element);
                    }
                }
            }
            next.sort_by_key(|element| order.get(&element.id()).copied().unwrap_or(usize::MAX));
            contexts = next;
            if contexts.is_empty() {
                break;
            }
        }
        contexts
    }
}

/// 后续各段的候选分组：空白与 `>` 按父元素分组，`+`、`~` 按上下文分组。
fn step_groups<'a>(
    contexts: &[ElementRef<'a>],
    combinator: Combinator,
    compound: &Compound,
) -> Vec<Vec<ElementRef<'a>>> {
    match combinator {
        Combinator::Descendant => {
            let mut seen = HashSet::new();
            let mut by_parent: Vec<(NodeId, Vec<ElementRef<'a>>)> = Vec::new();
            let mut parent_index: HashMap<NodeId, usize> = HashMap::new();
            for context in contexts {
                for element in context.descendants().skip(1).filter_map(ElementRef::wrap) {
                    if !seen.insert(element.id()) || !compound.matches_conditions(element) {
                        continue;
                    }
                    let Some(parent) = element.parent() else {
                        continue;
                    };
                    let slot = *parent_index.entry(parent.id()).or_insert_with(|| {
                        by_parent.push((parent.id(), Vec::new()));
                        by_parent.len() - 1
                    });
                    by_parent[slot].1.push(element);
                }
            }
            by_parent.into_iter().map(|(_, group)| group).collect()
        }
        Combinator::Child => contexts
            .iter()
            .map(|context| {
                table_aware_children(*context)
                    .into_iter()
                    .filter(|element| compound.matches_conditions(*element))
                    .collect()
            })
            .collect(),
        Combinator::Adjacent => contexts
            .iter()
            .map(|context| {
                context
                    .next_siblings()
                    .find_map(ElementRef::wrap)
                    .filter(|element| compound.matches_conditions(*element))
                    .into_iter()
                    .collect()
            })
            .collect(),
        Combinator::Sibling => contexts
            .iter()
            .map(|context| {
                context
                    .next_siblings()
                    .filter_map(ElementRef::wrap)
                    .filter(|element| compound.matches_conditions(*element))
                    .collect()
            })
            .collect(),
    }
}

/// 子元素；`table` 的子元素还包含其 `tbody` 下的行。
///
/// `PyQuery` 用 lxml 解析，不会自动补 `tbody`，`table > tr` 能直接选中行；HTML5 解析会补上 `tbody`，
/// 这里把 `tbody` 的子元素视同 `table` 的子元素（与扩展语义里给 `table > tr` 补 `tbody` 变体同一用意）。
fn table_aware_children(context: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    let mut children = Vec::new();
    for child in context.children().filter_map(ElementRef::wrap) {
        children.push(child);
        if context.value().name() == "table" && child.value().name() == "tbody" {
            children.extend(child.children().filter_map(ElementRef::wrap));
        }
    }
    children
}

fn document_order(root: ElementRef<'_>) -> HashMap<NodeId, usize> {
    let mut top = *root;
    while let Some(parent) = top.parent() {
        top = parent;
    }
    top.descendants()
        .enumerate()
        .map(|(index, node)| (node.id(), index))
        .collect()
}

/// 元素的字符串值（`XPath` `string(.)`）：全部后代文本原样拼接。
fn string_value(element: ElementRef<'_>) -> String {
    element.text().collect()
}

fn strip_quotes(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.replace(&format!("\\{quote}"), &quote.to_string());
        }
    }
    value.to_string()
}

impl Compound {
    #[allow(clippy::too_many_lines)]
    fn compile(text: &str) -> Option<Self> {
        let mut css = String::new();
        let mut conditions = Vec::new();
        let mut posts = Vec::new();
        let chars: Vec<char> = text.chars().collect();
        let mut index = 0;
        let mut depth_bracket = 0;
        let mut quote: Option<char> = None;
        while index < chars.len() {
            let ch = chars[index];
            if let Some(q) = quote {
                css.push(ch);
                if ch == q {
                    quote = None;
                }
                index += 1;
                continue;
            }
            match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    css.push(ch);
                    index += 1;
                }
                '[' => {
                    depth_bracket += 1;
                    css.push(ch);
                    index += 1;
                }
                ']' => {
                    depth_bracket -= 1;
                    css.push(ch);
                    index += 1;
                }
                ':' if depth_bracket == 0 && chars.get(index + 1) != Some(&':') => {
                    let start = index;
                    index += 1;
                    let name_start = index;
                    while index < chars.len()
                        && (chars[index].is_alphanumeric()
                            || chars[index] == '-'
                            || chars[index] == '_')
                    {
                        index += 1;
                    }
                    let name: String = chars[name_start..index]
                        .iter()
                        .collect::<String>()
                        .to_ascii_lowercase();
                    let mut argument: Option<String> = None;
                    if chars.get(index) == Some(&'(') {
                        let mut depth = 0;
                        let mut arg_quote: Option<char> = None;
                        let arg_start = index + 1;
                        while index < chars.len() {
                            let current = chars[index];
                            if let Some(q) = arg_quote {
                                if current == q {
                                    arg_quote = None;
                                }
                            } else if current == '"' || current == '\'' {
                                arg_quote = Some(current);
                            } else if current == '(' {
                                depth += 1;
                            } else if current == ')' {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            index += 1;
                        }
                        if index >= chars.len() {
                            return None;
                        }
                        argument = Some(chars[arg_start..index].iter().collect());
                        index += 1;
                    }
                    let number = || {
                        argument
                            .as_deref()
                            .and_then(|value| value.trim().parse::<i64>().ok())
                    };
                    match (name.as_str(), argument.is_some()) {
                        ("eq", true) => posts.push(Post::Eq(number()?)),
                        ("gt", true) => posts.push(Post::Gt(number()?)),
                        ("lt", true) => posts.push(Post::Lt(number()?)),
                        ("first", false) => posts.push(Post::First),
                        ("last", false) => posts.push(Post::Last),
                        ("even", false) => posts.push(Post::Even),
                        ("odd", false) => posts.push(Post::Odd),
                        ("contains", true) => {
                            posts.push(Post::Contains(strip_quotes(argument.as_deref()?)));
                        }
                        ("has", true) => {
                            posts.push(Post::Has(JqSelector::compile(&strip_quotes(
                                argument.as_deref()?,
                            ))?));
                        }
                        ("parent", false) => conditions.push(Condition::Parent),
                        ("header", false) => conditions.push(Condition::Header),
                        _ => css.extend(&chars[start..index]),
                    }
                }
                _ => {
                    css.push(ch);
                    index += 1;
                }
            }
        }
        let css = css.trim();
        let css = if css.is_empty()
            || css.starts_with(':')
            || css.starts_with('[')
            || css.starts_with('.')
            || css.starts_with('#')
        {
            format!("*{css}")
        } else {
            css.to_string()
        };
        Some(Self {
            css: Selector::parse(&css).ok()?,
            conditions,
            posts,
        })
    }

    fn matches_conditions(&self, element: ElementRef<'_>) -> bool {
        self.css.matches(&element)
            && self.conditions.iter().all(|condition| match condition {
                Condition::Parent => element.children().any(|child| child.value().is_element()),
                Condition::Header => matches!(
                    element.value().name(),
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                ),
            })
    }

    fn matches_posts(&self, element: ElementRef<'_>, position: usize, total: usize) -> bool {
        let position = i64::try_from(position).unwrap_or(i64::MAX);
        let last = i64::try_from(total).unwrap_or(i64::MAX) - 1;
        self.posts.iter().all(|post| match post {
            Post::Eq(value) => position == *value,
            Post::Gt(value) => position > *value,
            Post::Lt(value) => position < *value,
            Post::First => position == 0,
            Post::Last => position == last,
            Post::Even => position % 2 == 0,
            Post::Odd => position % 2 == 1,
            Post::Contains(text) => string_value(element).contains(text.as_str()),
            Post::Has(inner) => !inner.select(element, false).is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use scraper::Html;

    use super::*;

    fn texts(html: &str, selector: &str) -> Vec<String> {
        let document = Html::parse_document(html);
        let selector = SiteSelector::compile(selector).expect("可编译");
        selector
            .select(document.root_element())
            .into_iter()
            .map(|element| element.text().collect::<String>())
            .collect()
    }

    #[test]
    fn unsupported_remove_falls_back_to_query_semantics() {
        let spec =
            QuerySpec::compile("a".into(), None, &["span:eq(0)".into()], None, None).unwrap();
        assert!(!spec.is_native());
    }

    #[test]
    fn jquery_positions_follow_pyquery() {
        let html = "<div><p>a</p><p>b</p></div><div><p>c</p><p>d</p></div>";
        assert_eq!(texts(html, "p:eq(1)"), ["b"]);
        assert_eq!(texts(html, "div p:eq(1)"), ["b", "d"]);
        assert_eq!(texts(html, "div > p:first"), ["a", "c"]);
        assert_eq!(texts(html, "p:gt(1)"), ["c", "d"]);
        assert_eq!(texts(html, "p:lt(1)"), ["a"]);
        assert_eq!(texts(html, "p:odd"), ["b", "d"]);
        assert_eq!(texts(html, "p:last"), ["d"]);
        assert_eq!(texts(html, "p:contains('c')"), ["c"]);
        assert_eq!(texts(html, "div:has(p:contains(\"d\")) p:first"), ["c"]);
        assert_eq!(texts(html, "p:eq(0) + p"), ["b"]);
    }

    #[test]
    fn native_has_and_tbody_expansion() {
        let html = "<table class='t'><tr><td><table class='n'><tr><td>x</td></tr></table></td></tr><tr><td>y</td></tr></table>";
        let document = Html::parse_document(html);
        let selector = SiteSelector::compile("table.t > tr:has(\"table.n\")").unwrap();
        assert!(selector.is_native());
        assert_eq!(selector.select(document.root_element()).len(), 1);
    }
}
