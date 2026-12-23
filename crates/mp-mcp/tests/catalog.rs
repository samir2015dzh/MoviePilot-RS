//! 操作目录：去掉的名单，开放的操作都有对应接口。

use std::collections::HashSet;

use mp_mcp::catalog::{self, REMOVED, Tier};
use mp_mcp::{arguments, gateway, schema};
use serde_json::{Value, json};

/// 目录里的路径变量名与路由定义不完全相同，只比较位置。
fn template(path: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for char in path.chars() {
        inside = inside && char != '}';
        if !inside {
            out.push(char);
        }
        inside = inside || char == '{';
    }
    out
}

fn implemented() -> HashSet<String> {
    let coverage: Value =
        serde_json::from_str(include_str!("../../../docs/api-coverage.json")).unwrap();
    let list = coverage["implemented"].as_array().unwrap();
    list.iter()
        .map(|route| template(route.as_str().unwrap()))
        .collect()
}

#[test]
fn listed_names_exist_and_do_not_overlap() {
    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/mcp/catalog.json")).unwrap();
    let all: HashSet<&str> = contract["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|operation| operation["operation_id"].as_str().unwrap())
        .collect();
    let mut seen = HashSet::new();
    for name in REMOVED {
        assert!(all.contains(name), "{name} 不在 Python 的目录里");
        assert!(seen.insert(name), "{name} 重复");
    }
    assert_eq!(all.len(), 184);
    assert_eq!(catalog::operations().len(), all.len() - REMOVED.len());
}

/// 说明里的凭据表名单已换成 Rust 版的；原句变化时要重新核对。
#[test]
fn database_descriptions_name_the_credential_tables() {
    let contract = include_str!("../../../contracts/mcp/catalog.json");
    let tool = catalog::tools()
        .iter()
        .find(|tool| tool.name == "database_operation")
        .unwrap();
    let actions = Value::from(catalog::actions("database_operation")).to_string();
    // 紧凑模式仍返回完整的合同。
    assert!(mp_mcp::projection::project(&tool.input_schema).is_none());
    for (from, to) in catalog::REWORDED {
        assert_eq!(contract.matches(from).count(), 4, "{from}");
        for shown in [&tool.input_schema.to_string(), &actions] {
            assert_eq!(shown.matches(to).count(), 2, "{to}");
            assert!(!shown.contains(from), "{from}");
        }
    }
}

#[test]
fn every_open_operation_has_a_route() {
    let implemented = implemented();
    for operation in catalog::operations() {
        // 来源写在路径里的操作，每个可选来源都要有接口。
        let paths = if operation.id == "media.person.credits" {
            let branch = schema::branch(&operation.id).unwrap();
            let sources = &branch["properties"]["path_params"]["properties"]["source"]["enum"];
            let sources = sources.as_array().unwrap();
            assert_eq!(sources, &["douban", "tmdb"]);
            sources
                .iter()
                .map(|source| operation.path.replace("{source}", source.as_str().unwrap()))
                .collect()
        } else {
            vec![operation.path.clone()]
        };
        for path in paths {
            let route = template(&format!("{} {path}", operation.method));
            assert!(
                implemented.contains(&route),
                "{} 没有对应接口：{route}",
                operation.id
            );
        }
    }
}

#[test]
fn closed_operations_are_neither_listed_nor_callable() {
    for name in REMOVED {
        assert!(catalog::find(name).is_none(), "{name}");
        assert_eq!(
            arguments::input_contract(name),
            json!({"operation_id": name, "available": false})
        );
        for tier in Tier::ALL {
            let schema = schema::for_tier(tier, |_| true).unwrap().to_string();
            assert!(!schema.contains(&format!("\"{name}\"")), "{name}");
        }
    }
}

#[test]
fn schemas_follow_the_visible_operations() {
    let schema = schema::for_tier(Tier::Write, |id| id == "scheduler.run").unwrap();
    assert_eq!(
        schema["properties"]["operation_id"]["enum"],
        json!(["scheduler.run"])
    );
    assert_eq!(schema["oneOf"].as_array().unwrap().len(), 1);
    // 一个可见操作都没有时不提供这个工具。
    assert!(schema::for_tier(Tier::Write, |_| false).is_none());
}

/// 插件的配置与数据格式由插件决定，凭据不一定在认得出的字段里，参数与结果都不写进日志。
#[test]
fn plugin_settings_never_reach_the_log() {
    for (id, secret) in [
        ("plugin.config.get", true),
        ("plugin.config.update", true),
        ("plugin.data", true),
        ("plugin.capabilities", false),
        ("plugin.loglevel.get", false),
    ] {
        let arguments = json!({"operation_id": id});
        assert_eq!(gateway::is_secret(arguments.as_object().unwrap()), secret);
    }
}
