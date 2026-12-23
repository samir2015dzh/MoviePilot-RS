//! 配置解析。写错的单项记下原因并跳过，其余照常生效。

use std::collections::HashMap;

use mp_classify::pyval::{casefold, py_strip};
use mp_filter::compile_rule_pattern;
use mp_media::text::{py_str, truthy};
use serde_json::{Map, Value, json};

use crate::pattern::standard;

/// 种子下载可以填充的内容，次序同配置页。
pub const DETAILS: [&str; 5] = ["资源质量", "分辨率", "特效", "制作组", "站点"];

/// 一行“二级分类自定义填充”，保留用户的写法。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rule {
    /// 文字字段：订阅字段名与值，次序为写回的次序。
    pub texts: Vec<(&'static str, String)>,
    /// 站点名称。
    pub sites: Vec<String>,
    /// 优先级规则组。
    pub filter_groups: Vec<String>,
}

impl Rule {
    /// 一个文字字段的值。
    #[must_use]
    pub fn text(&self, field: &str) -> Option<&str> {
        let found = self.texts.iter().find(|(name, _)| *name == field);
        found.map(|(_, value)| value.as_str())
    }
}

/// 插件配置。
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // 对应配置页上的四个开关。
pub struct Config {
    /// 种子下载自定义填充。
    pub enabled: bool,
    /// 二级分类自定义填充。
    pub category: bool,
    /// 清理历史记录。
    pub clear: bool,
    /// 清理已处理记录。
    pub clear_handle: bool,
    details: Value,
    confs: Value,
    /// 二级分类（折叠大小写）对应的规则。
    pub rules: HashMap<String, Rule>,
    /// 写错的地方，写进日志。
    pub problems: Vec<String>,
}

/// 二级分类的比较形式。
#[must_use]
pub fn category_key(category: &str) -> String {
    casefold(py_strip(category))
}

impl Config {
    /// 按 Python `init_plugin` 解析。
    #[must_use]
    pub fn parse(config: &Map<String, Value>) -> Self {
        let flag = |key: &str| truthy(config.get(key));
        let raw = |key: &str| config.get(key).filter(|value| truthy(Some(value))).cloned();
        let mut parsed = Self {
            enabled: flag("enabled"),
            category: flag("category"),
            clear: flag("clear"),
            clear_handle: flag("clear_handle"),
            details: raw("update_details").unwrap_or_else(|| json!([])),
            confs: raw("update_confs").unwrap_or_else(|| json!("")),
            ..Self::default()
        };
        for (index, line) in py_str(&parsed.confs).split('\n').enumerate() {
            parsed.line(index + 1, line);
        }
        parsed
    }

    /// 是否填充这一项；旧配置里可能是一段文字。
    #[must_use]
    pub fn fills(&self, detail: &str) -> bool {
        match &self.details {
            Value::Array(items) => items.iter().any(|item| item == detail),
            Value::String(text) => text.contains(detail),
            _ => false,
        }
    }

    /// 是否选了要填充的内容。
    #[must_use]
    pub fn fills_anything(&self) -> bool {
        DETAILS.iter().any(|detail| self.fills(detail))
    }

    /// 清理开关复位之后的配置（Python `__update_config`）。
    #[must_use]
    pub fn cleared(&self) -> Map<String, Value> {
        [
            ("enabled", json!(self.enabled)),
            ("category", json!(self.category)),
            ("clear", json!(false)),
            ("clear_handle", json!(false)),
            ("update_details", self.details.clone()),
            ("update_confs", self.confs.clone()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }

    fn line(&mut self, number: usize, line: &str) {
        if py_strip(line).is_empty() {
            return;
        }
        let mut category = String::new();
        let mut rule = Rule::default();
        let mut texts: HashMap<&'static str, String> = HashMap::new();
        for item in line.split('#') {
            let Some((key, value)) = item.split_once(':') else {
                if !py_strip(item).is_empty() {
                    self.problem(number, item, "没有冒号，已跳过这一项");
                }
                continue;
            };
            let (key, value) = (py_strip(key).to_lowercase(), py_strip(value));
            let list = || {
                value
                    .split(',')
                    .map(py_strip)
                    .filter(|part| !part.is_empty())
            };
            let field = match key.as_str() {
                "category" => {
                    value.clone_into(&mut category);
                    continue;
                }
                "sites" => {
                    rule.sites.extend(list().map(str::to_owned));
                    continue;
                }
                "filter_groups" => {
                    rule.filter_groups = list().map(str::to_owned).collect();
                    continue;
                }
                "include" => "include",
                "exclude" => "exclude",
                "resolution" => "resolution",
                "quality" => "quality",
                "effect" => "effect",
                "savepath" => "save_path",
                _ => {
                    self.problem(number, item, "不是认识的属性，已跳过这一项");
                    continue;
                }
            };
            if field != "save_path"
                && let Err(cause) = compile_rule_pattern(&standard(field, value))
            {
                self.problem(
                    number,
                    item,
                    &format!("不是有效的正则（{cause}），已跳过这一项"),
                );
                texts.remove(field);
                continue;
            }
            texts.insert(field, value.to_owned());
        }
        let order = [
            "include",
            "exclude",
            "resolution",
            "quality",
            "effect",
            "save_path",
        ];
        rule.texts = order
            .into_iter()
            .filter_map(|field| Some((field, texts.remove(field)?)))
            .filter(|(_, value)| !value.is_empty())
            .collect();
        let categories = category.split(',').map(category_key);
        let categories: Vec<String> = categories.filter(|name| !name.is_empty()).collect();
        if categories.is_empty() {
            self.problem(number, line, "没有写 category，已跳过这一行");
        }
        for name in categories {
            self.rules.insert(name, rule.clone());
        }
    }

    fn problem(&mut self, number: usize, text: &str, reason: &str) {
        let text = py_strip(text);
        self.problems
            .push(format!("二级分类自定义填充第 {number} 行“{text}”{reason}"));
    }
}
