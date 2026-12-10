//! 简繁转换入口（Python `app.foundation.text.convert(text, "zh-hans")`）。
//!
//! Python 侧通过 `moviepilot_rust.zhconv_fast` 调用 Rust crate `zhconv` 0.4.1（`mediawiki` 规则集）。
//! 该 crate 的许可证是 GPL-2.0-or-later，不在本仓 `deny.toml` 的允许清单里，而工程规则不允许放宽
//! `deny.toml`，因此本 crate 不直接依赖它，改为通过 [`ChineseConverter`] 注入：
//!
//! - 默认的 [`IdentityConverter`] 原样返回输入，等价于“所有文本都已是简体”；
//! - 所有者确认引入 `zhconv`（或其他实现）后，在装配处注入真实转换器即可，无需改动匹配逻辑。
//!
//! 未注入真实转换器时与 Python 的差异只出现在两处：繁体 CN 别名会被当作简体中文标题采用；
//! 搜索名称准备不会追加繁体片名的简体形式。

use std::collections::HashMap;
use std::fmt;

/// 转为简体中文（`zh-hans`）的转换器。
pub trait ChineseConverter: Send + Sync + fmt::Debug {
    /// 返回 `text` 的简体形式。
    fn to_hans(&self, text: &str) -> String;
}

/// 不做转换的默认实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct IdentityConverter;

impl ChineseConverter for IdentityConverter {
    fn to_hans(&self, text: &str) -> String {
        text.to_owned()
    }
}

/// 查表转换器：命中表项时返回表中结果，否则原样返回。可用于加载离线生成的转换结果。
#[derive(Debug, Clone, Default)]
pub struct TableConverter {
    table: HashMap<String, String>,
}

impl TableConverter {
    /// 由（原文, 简体）对构造。
    pub fn new(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            table: pairs.into_iter().collect(),
        }
    }

    /// 表中是否有该原文。
    #[must_use]
    pub fn contains(&self, text: &str) -> bool {
        self.table.contains_key(text)
    }
}

impl ChineseConverter for TableConverter {
    fn to_hans(&self, text: &str) -> String {
        self.table
            .get(text)
            .cloned()
            .unwrap_or_else(|| text.to_owned())
    }
}
