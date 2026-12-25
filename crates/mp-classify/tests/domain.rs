//! 回放 `contracts/classification/{vocabulary,domain,legacy}.json`（`scripts/export_classification_contract.py`
//! 运行 Python 实现导出）：结构校验、领域校验、求值、事实构造、旧配置迁移与投影。

use std::path::Path;

use mp_classify::execution::evaluate_facts;
use mp_classify::facts::{Extensions, build_facts};
use mp_classify::legacy::{
    config_snapshot, controlled_fields_from_definitions, controlled_fields_from_policy,
    discard_removed_source_fallbacks, extension_fields_from_policy, load_legacy_yaml, migrate,
    project, resolve_tmdb_category, tmdb_extension_facts,
};
use mp_classify::model::{Facts, FieldDefinition, Policy, to_value};
use mp_classify::schema::{self, ErrorItem};
use mp_classify::validation::validate;
use mp_classify::vocabulary::{VOCABULARY, default_policy};
use mp_recognize::MediaInfo;
use serde_json::{Value, json};

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/classification")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn errors(items: &[ErrorItem]) -> Value {
    serde_json::to_value(items).unwrap()
}

fn fields(value: &Value) -> Vec<FieldDefinition> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn named_policy(domain: &Value, spec: &Value) -> Policy {
    let raw = match spec {
        Value::String(name) if name == "__default__" => return default_policy(),
        Value::String(name) if name == "__too_many_rules__" => too_many_rules(),
        Value::String(name) => domain["policies"][name].clone(),
        other => other.clone(),
    };
    Policy::parse(&raw).unwrap_or_else(|e| panic!("策略无效：{e:?}"))
}

/// 导出脚本的 `__too_many_rules__`：规则 r0..r1000。
fn too_many_rules() -> Value {
    let mut policy = default_policy().to_value();
    let rules: Vec<Value> = (0..=1000)
        .map(|i| {
            json!({"id": format!("r{i}"), "name": "r", "kind": "category", "media_types": ["电影"],
                   "when": {"field": "media.year", "operator": "equals", "value": i},
                   "target": {"category_id": "movie.chinese"}})
        })
        .collect();
    policy["rules"] = Value::Array(rules);
    policy
}

#[test]
fn vocabulary_matches_python() {
    let vocabulary = load("vocabulary.json");
    assert_eq!(VOCABULARY.raw(), &vocabulary);
    assert_eq!(
        default_policy().to_value(),
        vocabulary["default_policy"],
        "默认策略序列化"
    );
    let standard: Vec<FieldDefinition> = fields(&vocabulary["standard_fields"]);
    assert_eq!(to_value(&standard), vocabulary["standard_fields"]);
}

#[test]
fn schema_cases() {
    let domain = load("domain.json");
    for case in domain["schema"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let input = &case["input"];
        let result = match case["model"].as_str().unwrap() {
            "policy" => schema::policy(input),
            "state" => schema::state(input),
            "facts" => schema::facts(input),
            "publish" => schema::publish_request(input),
            "rollback" => schema::rollback_request(input),
            "validate" => schema::validate_request(input),
            "preview" => schema::preview_request(input),
            "impact" => schema::impact_request(input),
            other => panic!("未知模型 {other}"),
        };
        match result {
            Ok(value) => assert_eq!(Some(&value), case.get("ok"), "{name}"),
            Err(items) => assert_eq!(Some(&errors(&items)), case.get("errors"), "{name}"),
        }
    }
}

#[test]
fn validation_cases() {
    let domain = load("domain.json");
    for case in domain["validation"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let policy = named_policy(&domain, &case["policy"]);
        let result = validate(&policy, &fields(&case["extra_fields"]));
        assert_eq!(to_value(&result), with_title(&case["result"]), "{name}");
    }
}

/// 契约导出时 `media.title` 还没有登记，官方版后来加上了（工单 #120）：去掉为此报的「未登记字段」。
fn with_title(expected: &Value) -> Value {
    let mut expected = expected.clone();
    let issues = expected["issues"].as_array_mut().unwrap();
    issues.retain(|issue| issue["message"] != "条件引用了未登记字段 media.title");
    // 自定义字段的序号接在标准字段之后，标准字段多了片名与关键词两个。
    for issue in issues.iter_mut() {
        if issue["path"][0] == "extra_fields" {
            issue["path"][1] = Value::from(issue["path"][1].as_u64().unwrap() + 2);
        }
    }
    let valid = issues.iter().all(|issue| issue["severity"] != "error");
    expected["valid"] = Value::Bool(valid);
    expected
}

#[test]
fn evaluation_cases() {
    let domain = load("domain.json");
    for case in domain["evaluation"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let policy = named_policy(&domain, &case["policy"]);
        let facts = Facts::parse(&case["facts"]).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let evaluation = evaluate_facts(&policy, &facts, case["trace"].as_bool().unwrap_or(false));
        assert_eq!(to_value(&evaluation), case["evaluation"], "{name}");
    }
}

#[test]
fn facts_cases() {
    let domain = load("domain.json");
    for case in domain["facts"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let media = MediaInfo::from_dict(case["media"].as_object().unwrap()).unwrap();
        let extensions: Option<Extensions> =
            serde_json::from_value(case["extensions"].clone()).unwrap();
        match build_facts(&media, extensions.as_ref()) {
            Ok(facts) => assert_eq!(Some(&facts.to_value()), case.get("facts"), "{name}"),
            Err(error) => assert_eq!(
                Some(&Value::String(error.to_string())),
                case.get("error"),
                "{name}"
            ),
        }
    }
}

#[test]
fn legacy_migrations() {
    let legacy = load("legacy.json");
    for case in legacy["migrations"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let loaded = load_legacy_yaml(case["yaml"].as_str().unwrap());
        if case.get("load_error").is_some() {
            let error = loaded.expect_err(name);
            if let Some(message) = case["load_error"].as_str() {
                assert_eq!(error.to_string(), message, "{name}");
            }
            continue;
        }
        let root = loaded.unwrap_or_else(|e| panic!("{name}: {e}"));
        let migration = migrate(&root).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(migration.policy.to_value(), case["policy"], "{name} policy");
        assert_eq!(
            to_value(&migration.extra_fields),
            case["extra_fields"],
            "{name} extra_fields"
        );
        assert_eq!(to_value(&migration.issues), case["issues"], "{name} issues");
        assert_eq!(
            Value::Bool(migration.valid()),
            case["valid"],
            "{name} valid"
        );
        let validation = validate(&migration.policy, &migration.extra_fields);
        assert_eq!(
            to_value(&validation),
            case["publish_validation"],
            "{name} validation"
        );
        assert_eq!(config_snapshot(&root), case["snapshot"], "{name} snapshot");
        let projection = project(&migration.policy);
        assert_eq!(
            projection.config, case["projection"]["config"],
            "{name} projection"
        );
        assert_eq!(
            to_value(&projection.diagnostics),
            case["projection"]["diagnostics"],
            "{name} projection diagnostics"
        );
        assert_eq!(
            to_value(&extension_fields_from_policy(&migration.policy)),
            case["extension_fields_from_policy"],
            "{name} extension fields"
        );
    }
}

#[test]
fn legacy_projections() {
    let legacy = load("legacy.json");
    for case in legacy["projections"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let policy = Policy::parse(&case["policy"]).unwrap();
        let projection = project(&policy);
        assert_eq!(projection.config, case["config"], "{name}");
        assert_eq!(
            to_value(&projection.diagnostics),
            case["diagnostics"],
            "{name}"
        );
        assert_eq!(
            to_value(&extension_fields_from_policy(&policy)),
            case["extension_fields_from_policy"],
            "{name}"
        );
    }
}

#[test]
fn legacy_resolve_and_facts() {
    let legacy = load("legacy.json");
    for case in legacy["resolve"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let result = resolve_tmdb_category(
            &case["config"],
            case["media_type"].as_str().unwrap(),
            case["media_source"].as_str().unwrap(),
            Some(&case["tmdb_info"]),
        );
        assert_eq!(Value::String(result), case["result"], "{name}");
    }
    for case in legacy["extension_facts"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let names: Vec<String> = serde_json::from_value(case["fields"].clone()).unwrap();
        let info = case["tmdb_info"].as_object().unwrap();
        let definitions: Vec<FieldDefinition> = names
            .iter()
            .map(|n| {
                serde_json::from_value(json!({
                    "id": format!("extensions.themoviedb.{n}"), "label": n, "value_type": "string_list",
                    "source_support": {"themoviedb": "extension"}
                }))
                .unwrap()
            })
            .collect();
        let from_fields =
            tmdb_extension_facts(&controlled_fields_from_definitions(&definitions), info);
        assert_eq!(to_value(&from_fields), case["from_fields"], "{name}");
        let rules: Vec<Value> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                json!({"id": format!("r{i}"), "name": "r", "kind": "label", "media_types": ["电影"],
                       "when": {"field": format!("extensions.themoviedb.{n}"), "operator": "exists"},
                       "target": {"labels": ["x"]}})
            })
            .collect();
        let policy = Policy::parse(&json!({"rules": rules})).unwrap();
        let from_policy = tmdb_extension_facts(&controlled_fields_from_policy(&policy), info);
        assert_eq!(to_value(&from_policy), case["from_policy"], "{name}");
    }
    for case in legacy["discard_removed_source_fallbacks"]
        .as_array()
        .unwrap()
    {
        let name = case["name"].as_str().unwrap();
        assert_eq!(
            discard_removed_source_fallbacks(&case["input"]),
            case["output"],
            "{name}"
        );
    }
}
