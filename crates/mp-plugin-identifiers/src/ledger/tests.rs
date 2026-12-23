use serde_json::json;

use super::*;

fn list(lines: &[&str]) -> Vec<Value> {
    lines.iter().map(|line| Value::from(*line)).collect()
}

struct Case {
    ledger: Ledger,
    words: Vec<Value>,
}

impl Case {
    fn new(words: &[&str]) -> Self {
        Self {
            ledger: Ledger::default(),
            words: list(words),
        }
    }

    #[track_caller]
    fn assign(&mut self, id: &str, words: &[&str], place: Place, wanted: &[&str]) {
        let before = self.words.clone();
        let changed = self.ledger.assign(&mut self.words, id, words, place);
        assert_eq!(self.words, list(wanted));
        assert_eq!(changed, before != self.words);
    }
}

#[test]
fn added_changed_and_removed() {
    let mut case = Case::new(&["手写"]);
    case.assign("1", &["甲", "乙"], Place::Top, &["甲", "乙", "手写"]);
    case.assign("2", &["丙"], Place::Top, &["丙", "甲", "乙", "手写"]);
    // 改动在原来的位置，换行次序也在原位。
    case.assign(
        "1",
        &["乙", "甲", "丁"],
        Place::Same,
        &["丙", "乙", "甲", "丁", "手写"],
    );
    assert_eq!(
        Value::Object(case.ledger.subscriptions.clone()),
        json!({"1": ["乙", "甲", "丁"], "2": ["丙"]})
    );
    case.assign("1", &[], Place::Same, &["丙", "手写"]);
    case.assign("1", &[], Place::Same, &["丙", "手写"]);
    case.assign("2", &[], Place::Same, &["手写"]);
    assert_eq!(case.ledger, Ledger::default());
}

/// 手写的一行与订阅里的一行相同：不挪动、不重复写，订阅撤下时留着。
#[test]
fn an_equal_handwritten_line_is_never_touched() {
    let mut case = Case::new(&["手写一", "相同", "手写二"]);
    let base = ["甲", "手写一", "相同", "手写二"];
    case.assign("1", &["甲", "相同"], Place::Top, &base);
    assert_eq!(case.ledger.handwritten, ["相同"]);
    // 订阅里去掉这一行、再加回来、最后删掉订阅。
    case.assign("1", &["甲"], Place::Same, &base);
    assert!(case.ledger.handwritten.is_empty());
    case.assign("1", &["甲", "相同"], Place::Same, &base);
    // 另一个订阅也用它。
    case.assign("2", &["相同"], Place::Top, &base);
    case.assign("1", &[], Place::Same, &["手写一", "相同", "手写二"]);
    case.assign("2", &[], Place::Same, &["手写一", "相同", "手写二"]);
    assert_eq!(case.ledger, Ledger::default());
}

/// 手写的那一行后来被所有者删掉：订阅仍要用，改动时由插件写，之后就归插件管。
#[test]
fn a_deleted_handwritten_line_becomes_the_plugins() {
    let mut case = Case::new(&["相同"]);
    case.assign("1", &["相同"], Place::Top, &["相同"]);
    case.words.clear();
    case.assign("1", &["相同", "甲"], Place::Same, &["相同", "甲"]);
    case.assign("1", &[], Place::Same, &[]);
}

/// 手工又加了一遍同步过的行：只撤下插件写的一行。
#[test]
fn a_line_added_again_by_hand_is_kept() {
    let mut case = Case::new(&["手写"]);
    case.assign("1", &["甲"], Place::Top, &["甲", "手写"]);
    case.words.push(json!("甲"));
    case.assign("1", &[], Place::Same, &["手写", "甲"]);
}

/// 手工改过或删掉同步过的行：改过的留下，删掉的不影响其余。
#[test]
fn edited_lines_are_handwritten() {
    let mut case = Case::new(&[]);
    case.assign("1", &["甲", "乙", "丙"], Place::Top, &["甲", "乙", "丙"]);
    case.words = list(&["甲改", "乙"]);
    case.assign("1", &["丁"], Place::Same, &["甲改", "丁"]);
    case.assign("1", &[], Place::Same, &["甲改"]);
}

/// 几个订阅共用一行：最后一个撤下时才删。
#[test]
fn shared_lines_stay_until_the_last_subscription() {
    let mut case = Case::new(&["手写"]);
    case.assign("1", &["共用", "甲"], Place::Top, &["共用", "甲", "手写"]);
    case.assign(
        "2",
        &["共用", "乙"],
        Place::Top,
        &["共用", "乙", "甲", "手写"],
    );
    case.assign("1", &["甲"], Place::Same, &["甲", "共用", "乙", "手写"]);
    case.assign("1", &["共用"], Place::Same, &["共用", "乙", "手写"]);
    case.assign("2", &[], Place::Same, &["共用", "手写"]);
    case.assign("1", &[], Place::Same, &["手写"]);
}

/// 从没写过的订阅撤下时什么都不删。
#[test]
fn an_unknown_subscription_removes_nothing() {
    let mut case = Case::new(&["甲", "手写"]);
    case.assign("9", &[], Place::Same, &["甲", "手写"]);
}

/// 空行不写也不删，重复的行只写一次；记录与 Python 版一样保留原样。
#[test]
fn blank_and_repeated_lines() {
    let mut case = Case::new(&["", "手写", ""]);
    case.assign("1", &["甲", "", "甲"], Place::Top, &["甲", "", "手写", ""]);
    assert_eq!(case.ledger.subscriptions["1"], json!(["甲", "", "甲"]));
    case.assign("1", &[], Place::Same, &["", "手写", ""]);
}

/// Python 版留下的记录：里面的行当作插件写的，不认得的形状当作没有。
#[test]
fn records_from_python() {
    let data = json!({"1": ["甲", ""], "2": "坏的", "3": [1, "丙"]});
    let mut case = Case {
        ledger: Ledger::new(Some(data), None),
        words: vec![json!("甲"), json!(""), Value::Null, json!("手写"), json!(7)],
    };
    assert!(case.ledger.unchanged("1", &["甲", ""]));
    assert!(!case.ledger.unchanged("4", &[]));
    case.ledger.assign(&mut case.words, "1", &[], Place::Same);
    assert_eq!(
        case.words,
        [json!(""), Value::Null, json!("手写"), json!(7)]
    );
    for (data, own) in [(json!([1]), json!({})), (json!("x"), json!(3))] {
        assert_eq!(Ledger::new(Some(data), Some(&own)), Ledger::default());
    }
}
