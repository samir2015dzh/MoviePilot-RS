//! 自检报告的结构与输出格式（Python `app/doctor/models.py`、`formatters.py`）。

use jiff::civil::DateTime;
use serde_json::{Map, Value, json};

/// 严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// 通过或仅供参考
    Info,
    /// 有风险，使报告降级
    Warn,
    /// 有故障，使报告失败
    Error,
}

impl Severity {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// 单项状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 没有问题
    Ok,
    /// 当前环境不检查
    Skipped,
    /// 能力受限
    Degraded,
    /// 有故障或无法完成检查
    Failed,
    /// 本次已修复
    Fixed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Skipped => "skipped",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Fixed => "fixed",
        }
    }
}

/// 一条发现。
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// 稳定标识
    pub id: String,
    /// 严重级别
    pub severity: Severity,
    /// 状态
    pub status: Status,
    /// 标题
    pub title: String,
    /// 依据，不含凭据
    pub detail: String,
    /// 处理建议
    pub recommendation: String,
    /// 是否支持自动修复
    pub fixable: bool,
    /// 本次是否已修复
    pub fixed: bool,
    /// 是否影响整体状态
    pub affects_report: bool,
    /// 附加信息，为空时不输出
    pub context: Map<String, Value>,
}

impl Finding {
    /// 影响整体状态、不可自动修复的发现。
    #[must_use]
    pub fn new(
        id: &str,
        (severity, status): (Severity, Status),
        title: &str,
        detail: impl Into<String>,
        recommendation: &str,
    ) -> Self {
        Self {
            id: id.to_owned(),
            severity,
            status,
            title: title.to_owned(),
            detail: detail.into(),
            recommendation: recommendation.to_owned(),
            fixable: false,
            fixed: false,
            affects_report: true,
            context: Map::new(),
        }
    }

    /// 没有问题。
    #[must_use]
    pub fn ok(id: &str, title: &str, detail: impl Into<String>, recommendation: &str) -> Self {
        let level = (Severity::Info, Status::Ok);
        Self::new(id, level, title, detail, recommendation)
    }

    /// 能力受限。
    #[must_use]
    pub fn warn(id: &str, title: &str, detail: impl Into<String>, recommendation: &str) -> Self {
        let level = (Severity::Warn, Status::Degraded);
        Self::new(id, level, title, detail, recommendation)
    }

    /// 有故障。
    #[must_use]
    pub fn error(id: &str, title: &str, detail: impl Into<String>, recommendation: &str) -> Self {
        let level = (Severity::Error, Status::Failed);
        Self::new(id, level, title, detail, recommendation)
    }

    /// 当前不检查。
    #[must_use]
    pub fn skipped(id: &str, title: &str, detail: impl Into<String>, recommendation: &str) -> Self {
        let level = (Severity::Info, Status::Skipped);
        Self::new(id, level, title, detail, recommendation)
    }

    /// 附加信息；不是对象时忽略。
    #[must_use]
    pub fn context(mut self, context: Value) -> Self {
        if let Value::Object(context) = context {
            self.context = context;
        }
        self
    }

    /// 仅供参考，不影响整体状态。
    #[must_use]
    pub fn advisory(mut self) -> Self {
        self.affects_report = false;
        self
    }

    fn to_json(&self, details: bool) -> Value {
        let mut out = json!({
            "id": self.id,
            "severity": self.severity.as_str(),
            "status": self.status.as_str(),
            "title": self.title,
        });
        if details {
            out["detail"] = self.detail.clone().into();
            out["recommendation"] = self.recommendation.clone().into();
        }
        out["fixable"] = self.fixable.into();
        out["fixed"] = self.fixed.into();
        out["affects_report_status"] = self.affects_report.into();
        if details && !self.context.is_empty() {
            out["context"] = self.context.clone().into();
        }
        out
    }

    fn write_text(&self, out: &mut Vec<String>) {
        let level = self.severity.as_str().to_uppercase();
        let marker = if self.fixed {
            "FIXED".to_owned()
        } else if self.affects_report {
            level
        } else {
            format!("{level}/ADVISORY")
        };
        out.push(format!("[{marker}] {}", self.title));
        out.push(format!("ID: {}", self.id));
        for (label, text) in [("原因", &self.detail), ("建议", &self.recommendation)] {
            if !text.is_empty() {
                out.push(format!("{label}: {text}"));
            }
        }
        out.push(String::new());
    }
}

/// 一份报告。
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// 本地生成时间
    pub generated_at: DateTime,
    /// 后端版本
    pub version: String,
    /// 运行环境
    pub environment: Map<String, Value>,
    /// 按检查顺序排列的发现
    pub findings: Vec<Finding>,
}

impl Report {
    /// 整体状态：只看未修复且影响状态的发现。
    #[must_use]
    pub fn status(&self) -> &'static str {
        let open = || {
            let findings = self.findings.iter();
            findings.filter(|finding| !finding.fixed && finding.affects_report)
        };
        if open().any(|finding| finding.severity == Severity::Error) {
            "failed"
        } else if open().any(|finding| finding.severity == Severity::Warn) {
            "degraded"
        } else {
            "healthy"
        }
    }

    /// 命令行退出码：失败为 2，其余为 0。
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.status() == "failed" { 2 } else { 0 }
    }

    /// 按标识取第一条发现。
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&Finding> {
        self.findings.iter().find(|finding| finding.id == id)
    }

    fn summary(&self) -> [(&'static str, usize); 6] {
        let count = |test: &dyn Fn(&Finding) -> bool| {
            self.findings.iter().filter(|finding| test(finding)).count()
        };
        [
            ("total", self.findings.len()),
            ("info", count(&|f| f.severity == Severity::Info)),
            ("warn", count(&|f| f.severity == Severity::Warn)),
            ("error", count(&|f| f.severity == Severity::Error)),
            ("fixed", count(&|f| f.fixed)),
            ("advisory", count(&|f| !f.fixed && !f.affects_report)),
        ]
    }

    fn generated_text(&self) -> String {
        self.generated_at.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    }

    /// 接口与 `--json` 的结构；`details` 为假时省略每项的依据、建议与附加信息。
    #[must_use]
    pub fn to_json(&self, details: bool) -> Value {
        let summary: Map<String, Value> = self
            .summary()
            .into_iter()
            .map(|(name, count)| (name.to_owned(), count.into()))
            .collect();
        let findings = self.findings.iter();
        json!({
            "schema_version": 1,
            "status": self.status(),
            "generated_at": self.generated_text(),
            "version": self.version,
            "environment": self.environment,
            "summary": summary,
            "findings": findings.map(|finding| finding.to_json(details)).collect::<Vec<_>>(),
        })
    }

    /// 面向终端阅读的文本。
    #[must_use]
    pub fn to_text(&self) -> String {
        let environment = |key: &str, default: &str| match self.environment.get(key) {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => default.to_owned(),
        };
        let mut lines = vec![
            "MoviePilot Doctor".to_owned(),
            String::new(),
            format!("状态: {}", self.status()),
            format!("版本: {}", self.version),
            format!("生成时间: {}", self.generated_text()),
            format!("运行环境: {}", environment("runtime", "unknown")),
            format!("配置目录: {}", environment("config_path", "")),
            String::new(),
        ];
        for finding in &self.findings {
            finding.write_text(&mut lines);
        }
        let [
            (_, total),
            _,
            (_, warn),
            (_, error),
            (_, fixed),
            (_, advisory),
        ] = self.summary();
        lines.push(String::new());
        lines.push(format!(
            "汇总: total={total} error={error} warn={warn} advisory={advisory} fixed={fixed}"
        ));
        lines.join("\n")
    }
}
