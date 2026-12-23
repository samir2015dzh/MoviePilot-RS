//! 检查结果与输出格式。
//!
//! 每一项的结论由它的发现推出，不能单独设置：没有做完的检查一定带着「无法判断」的发现，所以不会显示成通过。

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::redact::Redactor;

/// 一项检查的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 查完了，没有发现问题。
    Pass,
    /// 查完了，有要处理或要看一眼的地方。
    Action,
    /// 至少有一处没能查到。
    Unknown,
}

impl Status {
    /// 中文名称。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "通过",
            Self::Action => "需处理",
            Self::Unknown => "无法判断",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Action => "action",
            Self::Unknown => "unknown",
        }
    }
}

/// 一条发现的性质。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// 切换前要处理。
    Action,
    /// 没能查到。
    Unknown,
    /// 能用，但结果可能与 Python 版不同，请人工看一眼。
    Review,
    /// 只是告知，不影响结论。
    Info,
}

impl Level {
    /// 中文名称。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Action => "需处理",
            Self::Unknown => "无法判断",
            Self::Review => "请人工看一眼",
            Self::Info => "说明",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Action => "action",
            Self::Unknown => "unknown",
            Self::Review => "review",
            Self::Info => "info",
        }
    }
}

/// 一条发现。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// 性质。
    pub level: Level,
    /// 发现了什么。
    pub text: String,
    /// 怎么处理。
    pub advice: Option<String>,
}

/// 一项检查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// 固定标识。
    pub id: &'static str,
    /// 名称。
    pub title: &'static str,
    /// 查了什么、查了多少。
    pub summary: String,
    /// 全部发现。
    pub findings: Vec<Finding>,
}

impl Item {
    /// 新建一项，还没有发现，也没有说明。
    #[must_use]
    pub fn new(id: &'static str, title: &'static str) -> Self {
        Self {
            id,
            title,
            summary: String::new(),
            findings: Vec::new(),
        }
    }

    /// 没能查成的一项。
    #[must_use]
    pub fn unchecked(id: &'static str, title: &'static str, reason: &str) -> Self {
        let mut item = Self::new(id, title);
        item.push(Level::Unknown, reason, "");
        item
    }

    /// 记一条发现；`advice` 为空时没有处理建议。
    pub fn push(&mut self, level: Level, text: impl Into<String>, advice: impl Into<String>) {
        let advice = advice.into();
        self.findings.push(Finding {
            level,
            text: text.into(),
            advice: (!advice.is_empty()).then_some(advice),
        });
    }

    /// 切换前要处理。
    pub fn action(&mut self, text: impl Into<String>, advice: impl Into<String>) {
        self.push(Level::Action, text, advice);
    }

    /// 没能查到。
    pub fn unknown(&mut self, text: impl Into<String>, advice: impl Into<String>) {
        self.push(Level::Unknown, text, advice);
    }

    /// 请人工看一眼。
    pub fn review(&mut self, text: impl Into<String>, advice: impl Into<String>) {
        self.push(Level::Review, text, advice);
    }

    /// 只是告知。
    pub fn info(&mut self, text: impl Into<String>) {
        self.push(Level::Info, text, "");
    }

    fn has(&self, level: Level) -> bool {
        self.findings.iter().any(|finding| finding.level == level)
    }

    /// 结论：有没查到的就是「无法判断」，除非已经有确定要处理的问题。
    #[must_use]
    pub fn status(&self) -> Status {
        if self.has(Level::Action) {
            Status::Action
        } else if self.has(Level::Unknown) {
            Status::Unknown
        } else if self.has(Level::Review) {
            Status::Action
        } else {
            Status::Pass
        }
    }
}

/// 全部检查的结果；文字已经去掉密钥，只能由 [`Report::seal`] 得到。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    items: Vec<Item>,
}

impl Report {
    /// 去掉全部文字里的密钥，得到可以输出的报告。
    #[must_use]
    pub fn seal(items: Vec<Item>, redactor: &Redactor) -> Self {
        let clean = |text: String| redactor.clean(&text);
        let items = items
            .into_iter()
            .map(|item| Item {
                summary: clean(item.summary),
                findings: item
                    .findings
                    .into_iter()
                    .map(|finding| Finding {
                        text: clean(finding.text),
                        advice: finding.advice.map(clean),
                        ..finding
                    })
                    .collect(),
                ..item
            })
            .collect();
        Self { items }
    }

    /// 各项结果。
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    fn count(&self, level: Level) -> usize {
        self.items
            .iter()
            .flat_map(|item| &item.findings)
            .filter(|finding| finding.level == level)
            .count()
    }

    /// 是否有没查到的地方。
    #[must_use]
    pub fn incomplete(&self) -> bool {
        self.items.is_empty() || self.count(Level::Unknown) > 0
    }

    /// 退出码：0 全部通过；1 有需处理项；2 有没查到的（即使同时有需处理项）。
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.incomplete() {
            2
        } else {
            u8::from(self.items.iter().any(|item| item.status() != Status::Pass))
        }
    }

    fn conclusion(&self) -> String {
        let (action, review) = (self.count(Level::Action), self.count(Level::Review));
        match self.exit_code() {
            0 => "全部通过。这只代表检查的这一刻；正式切换前停掉 Python 版后要再跑一次。".into(),
            1 => format!(
                "有 {action} 处需处理、{review} 处请人工看一眼。处理完再跑一次；只剩「请人工看一眼」且都确认过没有影响时，可以继续切换。"
            ),
            _ => format!(
                "检查没有全部完成：{} 处没能查到，另有 {action} 处需处理、{review} 处请人工看一眼。没查到的不算通过，请先解决再跑一次。",
                self.count(Level::Unknown)
            ),
        }
    }

    /// 中文文本。
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::from(
            "切换前检查（只读，不改数据库和文件）\n==================================\n",
        );
        for (index, item) in self.items.iter().enumerate() {
            let _ = writeln!(
                out,
                "\n{}. 【{}】{}",
                index + 1,
                item.status().label(),
                item.title
            );
            if !item.summary.is_empty() {
                let _ = writeln!(out, "   {}", item.summary);
            }
            for level in [Level::Action, Level::Unknown, Level::Review, Level::Info] {
                for finding in item.findings.iter().filter(|f| f.level == level) {
                    let _ = writeln!(out, "   - [{}] {}", level.label(), finding.text);
                    if let Some(advice) = &finding.advice {
                        let _ = writeln!(out, "     怎么处理：{advice}");
                    }
                }
            }
        }
        let _ = write!(out, "\n结论：{}", self.conclusion());
        out
    }

    /// JSON 形式。
    #[must_use]
    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|item| {
                let findings: Vec<Value> = item
                    .findings
                    .iter()
                    .map(|finding| {
                        json!({
                            "level": finding.level.code(),
                            "text": finding.text,
                            "advice": finding.advice,
                        })
                    })
                    .collect();
                json!({
                    "id": item.id,
                    "title": item.title,
                    "status": item.status().code(),
                    "summary": item.summary,
                    "findings": findings,
                })
            })
            .collect();
        json!({
            "exit_code": self.exit_code(),
            "conclusion": self.conclusion(),
            "counts": {
                "action": self.count(Level::Action),
                "review": self.count(Level::Review),
                "unknown": self.count(Level::Unknown),
            },
            "items": items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit_code(findings: &[Level]) -> u8 {
        let mut item = Item::new("a", "甲");
        for level in findings {
            item.push(*level, "x", "");
        }
        Report::seal(vec![item], &Redactor::default()).exit_code()
    }

    #[test]
    fn unchecked_is_never_a_pass() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&[Level::Info]), 0);
        assert_eq!(exit_code(&[Level::Review]), 1);
        assert_eq!(exit_code(&[Level::Action, Level::Info]), 1);
        assert_eq!(exit_code(&[Level::Unknown]), 2);
        assert_eq!(exit_code(&[Level::Action, Level::Unknown]), 2);
        assert_eq!(
            Report::seal(Vec::new(), &Redactor::default()).exit_code(),
            2
        );
        let item = Item::unchecked("a", "甲", "没查");
        assert_eq!(item.status(), Status::Unknown);
    }

    #[test]
    fn text_and_json_agree() {
        let mut item = Item::new("a", "甲");
        item.info("说明一下");
        item.action("坏了", "修好");
        let report = Report::seal(vec![item, Item::new("b", "乙")], &Redactor::default());
        let text = report.to_text();
        assert!(text.contains("1. 【需处理】甲") && text.contains("2. 【通过】乙"));
        assert!(text.find("坏了") < text.find("说明一下"), "{text}");
        assert!(text.contains("怎么处理：修好"));
        let json = report.to_json();
        assert_eq!(json["exit_code"], 1);
        assert_eq!(json["items"][0]["status"], "action");
        assert_eq!(json["items"][1]["status"], "pass");
        assert_eq!(json["counts"]["action"], 1);
    }
}
