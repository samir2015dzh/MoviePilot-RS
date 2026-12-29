//! 兼容 Python `regex` 方言的正则封装（基于 `fancy-regex`）。
//!
//! 移植自上游 `jxxghp/MoviePilot-Rust`（GPL-3.0-or-later）`src/metainfo/regex.rs`，
//! 并统一收敛运行时回溯错误为“未匹配”，保持与原解析路径一致的容错语义。

use fancy_regex::{
    Captures, Match, Regex as InnerRegex, RegexBuilder as InnerRegexBuilder, Replacer,
};
use std::borrow::Cow;

/// 兼容环视、反向引用与回溯的正则表达式包装。
#[derive(Clone, Debug)]
pub struct Regex {
    /// 底层 `fancy-regex` 实例。
    pub(crate) inner: InnerRegex,
}

/// [`Regex`] 构造器。
pub struct RegexBuilder {
    inner: InnerRegexBuilder,
}

impl Regex {
    /// 编译兼容 Python `regex` 语义的正则表达式。
    pub fn new(pattern: &str) -> fancy_regex::Result<Self> {
        InnerRegex::new(pattern).map(|inner| Self { inner })
    }

    /// 各捕获组的名称，第 0 项是整个匹配；没有命名的组为 `None`。
    #[must_use]
    pub fn capture_names(&self) -> Vec<Option<String>> {
        self.inner
            .capture_names()
            .map(|name| name.map(str::to_owned))
            .collect()
    }

    /// 判断文本是否匹配；运行时回溯超限按未匹配处理。
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        self.inner.is_match(text).unwrap_or(false)
    }

    /// 返回首个捕获结果；运行时回溯超限按未匹配处理。
    #[must_use]
    pub fn captures<'t>(&self, text: &'t str) -> Option<Captures<'t>> {
        self.inner.captures(text).ok().flatten()
    }

    /// 遍历所有捕获结果，跳过运行时回溯异常项。
    pub fn captures_iter<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Captures<'a>> + 'a {
        self.inner.captures_iter(text).filter_map(Result::ok)
    }

    /// 返回首个匹配片段；运行时回溯超限按未匹配处理。
    #[must_use]
    pub fn find<'t>(&self, text: &'t str) -> Option<Match<'t>> {
        self.inner.find(text).ok().flatten()
    }

    /// 替换所有匹配片段。
    #[must_use]
    pub fn replace_all<'t, R: Replacer>(&self, text: &'t str, replacement: R) -> Cow<'t, str> {
        // 库自带的 `replace_all` 遇到回溯超限会 panic；超限时与其他方法一样按未匹配处理。
        self.inner
            .try_replacen(text, 0, replacement)
            .unwrap_or(Cow::Borrowed(text))
    }

    /// 按正则拆分文本，跳过运行时回溯异常项。
    pub fn split<'a>(&'a self, text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.inner.split(text).filter_map(Result::ok)
    }
}

impl RegexBuilder {
    /// 创建正则构造器。
    #[must_use]
    pub fn new(pattern: &str) -> Self {
        Self {
            inner: InnerRegexBuilder::new(pattern),
        }
    }

    /// 设置是否忽略大小写。
    pub fn case_insensitive(&mut self, yes: bool) -> &mut Self {
        self.inner.case_insensitive(yes);
        self
    }

    /// 构造可共享复用的 [`Regex`]。
    pub fn build(&self) -> fancy_regex::Result<Regex> {
        self.inner.build().map(|inner| Regex { inner })
    }
}
