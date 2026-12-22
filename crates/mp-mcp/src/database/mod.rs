//! `database_operation`：检查或显式修改程序自己的数据库（Python `_validate_database_arguments` 与
//! `skills/database-operation/scripts/mp-db.py`）。

mod run;
pub mod sql;

use mp_auth::lax;
use serde_json::{Map, Value};

pub use run::run;

use crate::catalog;
use crate::host::ToolFailure;

const DEFAULT_LIMIT: u8 = 100;
const MAX_LIMIT: i64 = 200;

/// SQL 的来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// 直接给出的语句
    Sql(String),
    /// 本机文件路径
    File(String),
}

/// 校验过参数的数据库操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseCall {
    /// 列出数据表
    Tables,
    /// 查看表结构
    Schema {
        /// 表名
        table: String,
    },
    /// 执行一条语句
    Statement {
        /// 语句来源
        source: Source,
        /// 给普通 `SELECT` 补上的行数上限；`write` 动作没有
        limit: Option<u8>,
        /// 是否允许写入与结构变更
        write: bool,
        /// 是否允许引用集中存放凭据的 `systemconfig`
        show_secrets: bool,
    },
}

impl DatabaseCall {
    /// 按动作合同校验参数，在连接数据库前拒绝未知、缺失或类型错误的字段。
    pub fn parse(action: &str, arguments: &Map<String, Value>) -> Result<Self, ToolFailure> {
        let fail = |message: String| Err(ToolFailure::value(message));
        let contract = catalog::actions("database_operation")
            .iter()
            .find(|contract| contract["action"] == action);
        let Some(contract) = contract else {
            return fail(format!("未知数据库 action: {action}"));
        };
        let declared: Vec<&str> = contract["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|argument| argument["name"].as_str())
            .collect();
        let mut unknown: Vec<&str> = arguments
            .keys()
            .map(String::as_str)
            .filter(|name| !declared.contains(name))
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            return fail(format!(
                "数据库 action 存在未知参数: {}",
                unknown.join(", ")
            ));
        }
        let missing: Vec<&str> = contract["required_arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| !arguments.contains_key(*name))
            .collect();
        if !missing.is_empty() {
            return fail(format!(
                "数据库 action 缺少必填参数: {}",
                missing.join(", ")
            ));
        }
        match action {
            "tables" => Ok(Self::Tables),
            "schema" => Ok(Self::Schema {
                table: non_empty(arguments, "table_name")?.unwrap_or_default(),
            }),
            _ => Self::statement(action == "write", arguments),
        }
    }

    fn statement(write: bool, arguments: &Map<String, Value>) -> Result<Self, ToolFailure> {
        let given = |name: &str| arguments.get(name).is_some_and(lax::py_truthy);
        if given("sql") == given("file") {
            return Err(ToolFailure::value(
                "数据库 query/write 必须在 sql 与 file 中二选一",
            ));
        }
        let (sql, file) = (non_empty(arguments, "sql")?, non_empty(arguments, "file")?);
        let source = sql
            .map(Source::Sql)
            .or_else(|| file.map(Source::File))
            .unwrap_or_else(|| Source::Sql(String::new()));
        let show_secrets = flag(arguments, "show_secrets")?;
        if write {
            return Ok(Self::Statement {
                source,
                limit: None,
                write,
                show_secrets,
            });
        }
        let limit = match arguments.get("limit") {
            None => Some(DEFAULT_LIMIT),
            Some(value) => value
                .as_i64()
                .filter(|limit| (1..=MAX_LIMIT).contains(limit))
                .and_then(|limit| u8::try_from(limit).ok()),
        };
        if limit.is_none() {
            return Err(ToolFailure::value(
                "数据库参数 limit 必须是 1 到 200 的 integer",
            ));
        }
        Ok(Self::Statement {
            source,
            limit,
            write: flag(arguments, "write")?,
            show_secrets,
        })
    }
}

fn non_empty(arguments: &Map<String, Value>, name: &str) -> Result<Option<String>, ToolFailure> {
    match arguments.get(name) {
        None => Ok(None),
        Some(Value::String(text)) if !mp_config::py_strip(text).is_empty() => {
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ToolFailure::value(format!(
            "数据库参数 {name} 必须是非空 string"
        ))),
    }
}

fn flag(arguments: &Map<String, Value>, name: &str) -> Result<bool, ToolFailure> {
    match arguments.get(name) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolFailure::value(format!(
            "数据库参数 {name} 必须是 boolean"
        ))),
    }
}
