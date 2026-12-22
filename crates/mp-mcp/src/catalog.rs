//! 业务操作与工具目录。
//!
//! 数据由 `scripts/export_mcp_contract.py` 从 Python 版的策略登记表、工具类与服务动作合同导出，编译进程序
//! （`contracts/mcp/{catalog,api_schema}.json`）。Rust 版没有对应接口的操作按下面的名单去掉或隐藏：既不出现在工具的输入
//! 合同里，也不能调用（按未知操作处理）。

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{Map, Value};

/// 已裁定不移植的操作：插件市场（安装、卸载、来源、版本、评分、统计、多实例清理与默认目标）与 GitHub 版本列表。
pub const REMOVED: [&str; 17] = [
    "system.versions",
    "plugin.market",
    "plugin.market.sync_wiki",
    "plugin.install",
    "plugin.uninstall",
    "plugin.source.options",
    "plugin.source.install",
    "plugin.source.change",
    "plugin.releases",
    "plugin.history",
    "plugin.ratings",
    "plugin.rating",
    "plugin.rating.submit",
    "plugin.statistics",
    "plugin.default_target.set",
    "plugin.default_target.clear",
    "plugin.instance.purge",
];

/// 等内置插件接口移植后再开放的操作：接口由 #98 提供，插件的智能体能力由 #103 接入，届时从名单里删去。
pub const HIDDEN_UNTIL_PLUGINS: [&str; 10] = [
    "plugin.capabilities",
    "plugin.config.get",
    "plugin.config.update",
    "plugin.reload",
    "plugin.data",
    "plugin.reset",
    "plugin.loglevel.get",
    "plugin.loglevel.set",
    "plugin.loglevel.clear",
    "plugin.instance.set_enabled",
];

/// 数据库工具参数说明里与 Python 版不同的句子（原句、改写）：Python 只把 `systemconfig` 当作凭据表，这里多出的表见
/// `database/sql.rs` 的名单，拒绝时也会列出全部表名。改写要简短：合同超过 5000 字节后，紧凑模式会去掉各动作的参数合同。
pub const REWORDED: [(&str, &str); 2] = [
    (
        "引用 systemconfig 时必须显式提供 show_secrets=true。",
        "读写 systemconfig、site、user 等凭据表须提供 show_secrets=true 并确认。",
    ),
    (
        "是否允许引用集中存放实例凭据的 systemconfig 表；",
        "是否允许读写存有凭据的表（被拒时列出名单）；",
    ),
];

/// 业务操作的级别，对应三个网关工具。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    /// 只读查询
    Read,
    /// 可恢复的写入或常规外部副作用
    Write,
    /// 不可逆或只能人工恢复
    Dangerous,
}

impl Tier {
    /// 全部级别。
    pub const ALL: [Self; 3] = [Self::Read, Self::Write, Self::Dangerous];

    /// 对外的取值。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Dangerous => "dangerous",
        }
    }

    /// 对应的工具名。
    #[must_use]
    pub fn tool(self) -> &'static str {
        match self {
            Self::Read => "moviepilot_api_read",
            Self::Write => "moviepilot_api_write",
            Self::Dangerous => "moviepilot_api_dangerous",
        }
    }

    /// 工具名对应的级别；不是业务网关时为 `None`。
    #[must_use]
    pub fn of_tool(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tier| tier.tool() == name)
    }
}

/// 一个业务操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    /// 操作标识
    pub id: String,
    /// HTTP 方法
    pub method: String,
    /// 固定的接口路径模板
    pub path: String,
    /// 级别
    pub tier: Tier,
    /// 影响类别
    pub effect: String,
    /// 恢复方式
    pub recovery: String,
    /// 是否要求确认
    pub confirm: bool,
}

impl Operation {
    /// 是否只读，不改变状态。
    #[must_use]
    pub fn is_read(&self) -> bool {
        matches!(self.effect.as_str(), "safe_read" | "sensitive_read")
    }
}

/// 工具定义（不含业务网关的输入合同，见 [`crate::schema`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// 工具名
    pub name: String,
    /// 用途说明
    pub description: String,
    /// 是否只开放给管理员
    pub require_admin: bool,
    /// 输入合同；业务网关为 `Null`
    pub input_schema: Value,
}

struct Catalog {
    operations: Vec<Operation>,
    index: HashMap<String, usize>,
    tools: Vec<ToolSpec>,
    actions: Map<String, Value>,
}

/// 操作是否对外开放。
#[must_use]
pub fn is_available(operation_id: &str) -> bool {
    !REMOVED.contains(&operation_id) && !HIDDEN_UNTIL_PLUGINS.contains(&operation_id)
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn operation(value: &Value) -> Option<Operation> {
    let tier = Tier::ALL
        .into_iter()
        .find(|tier| value["tier"] == tier.as_str())?;
    Some(Operation {
        id: text(value, "operation_id"),
        method: text(value, "method"),
        path: text(value, "path"),
        tier,
        effect: text(value, "effect"),
        recovery: text(value, "recovery"),
        confirm: value["confirmation"] == "required",
    })
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    let mut document = include_str!("../../../contracts/mcp/catalog.json").to_owned();
    for (from, to) in REWORDED {
        document = document.replace(from, to);
    }
    let mut document: Value =
        serde_json::from_str(&document).expect("操作目录是导出脚本生成的合法 JSON");
    let operations: Vec<Operation> = items(&document["operations"])
        .iter()
        .filter_map(operation)
        .filter(|operation| is_available(&operation.id))
        .collect();
    let index = operations
        .iter()
        .enumerate()
        .map(|(index, operation)| (operation.id.clone(), index))
        .collect();
    let tools = items(&document["tools"])
        .iter()
        .map(|tool| ToolSpec {
            name: text(tool, "name"),
            // 插件市场不移植，说明里不再提安装与替换插件。
            description: text(tool, "description").replace("、安装或替换插件等", "等"),
            require_admin: tool["require_admin"] == true,
            input_schema: tool["input_schema"].clone(),
        })
        .collect();
    let actions = match document["actions"].take() {
        Value::Object(actions) => actions,
        _ => Map::new(),
    };
    Catalog {
        operations,
        index,
        tools,
        actions,
    }
});

/// 全部开放的业务操作，按登记顺序。
#[must_use]
pub fn operations() -> &'static [Operation] {
    &CATALOG.operations
}

/// 按标识查找开放的业务操作。
#[must_use]
pub fn find(operation_id: &str) -> Option<&'static Operation> {
    let index = *CATALOG.index.get(operation_id)?;
    CATALOG.operations.get(index)
}

/// 全部工具定义。
#[must_use]
pub fn tools() -> &'static [ToolSpec] {
    &CATALOG.tools
}

/// 服务工具声明的动作合同，按声明顺序。
#[must_use]
pub fn actions(tool: &str) -> &'static [Value] {
    CATALOG.actions.get(tool).map_or(&[], |value| items(value))
}
