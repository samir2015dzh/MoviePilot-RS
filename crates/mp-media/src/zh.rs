//! 简繁转换入口（Python `app.foundation.text.convert(text, "zh-hans")`）。
//!
//! Python 侧通过 `moviepilot_rust.zhconv_fast` 调用 Rust crate `zhconv` 0.4.1（MediaWiki 规则集，
//! 并解析文本中的 `-{…}-` 转换语法）。本 crate 以同一版本的 `zhconv::zhconv_mw` 实现 [`ZhconvConverter`]，
//! 作为运行时默认的转换器；对照 `contracts/zhconv/cases.json` 逐条一致。
//!
//! `zhconv` 的许可证是 GPL-2.0-or-later，可并入本仓 GPL-3.0 作品；所有者已于 2026-12-10 同意将其加入
//! `deny.toml` 的许可证允许清单。
//!
//! 转换器通过 [`ChineseConverter`] 注入：[`IdentityConverter`] 原样返回输入，[`TableConverter`] 按表转换
//! （契约回放用），[`ZhconvConverter`] 为真实转换。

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

/// 基于 `zhconv` 0.4.1（MediaWiki 规则集）的真实转换器，与 Python `zhconv_fast(text, "zh-hans")` 一致。
#[derive(Debug, Clone, Copy, Default)]
pub struct ZhconvConverter;

impl ChineseConverter for ZhconvConverter {
    fn to_hans(&self, text: &str) -> String {
        zhconv::zhconv_mw(text, zhconv::Variant::ZhHans)
    }
}
