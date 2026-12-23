use super::*;
use crate::plan::{Group, Library, plan};
use serde_json::json;

/// 第 1 季第 2 集要写的内容。
fn wanted(name: &str, overview: &str, rating: f64) -> Assignment {
    let other = json!({"id": 1, "order": 0, "name": "一", "overview": "一"});
    let this =
        json!({"id": 2, "order": 1, "name": name, "overview": overview, "vote_average": rating});
    let group = Group::new("甲", &[json!({"order": 1, "episodes": [other, this]})]);
    let held = json!({"Id": "e2", "ParentIndexNumber": 1, "IndexNumber": 2});
    let library = Library::new(&[held.as_object().unwrap().clone()]);
    plan(&library, &[group], true).writes.remove(0)
}

fn item(extra: &Value) -> Map<String, Value> {
    let base = json!({
        "Id": "e2", "Type": "Episode", "Name": "旧标题", "Overview": "旧简介", "ParentIndexNumber": 1, "IndexNumber": 2,
        "CommunityRating": 5.0, "LockData": false, "LockedFields": ["Tags"],
        "AirsBeforeSeasonNumber": 3, "EndDate": "2026-01-01", "IndexNumberEnd": null, "ProductionLocations": ["日本"],
        "UserData": {"Played": true}, "MediaSources": [{}], "MediaStreams": [{}], "Chapters": [{}],
    });
    let mut item = base.as_object().unwrap().clone();
    item.extend(extra.as_object().unwrap().clone());
    item
}

/// 改掉的字段。
fn changes(before: &Map<String, Value>, wanted: &Assignment) -> Value {
    let Some(after) = rewrite(before, wanted).unwrap().item else {
        return Value::Null;
    };
    for key in before.keys() {
        assert_eq!(
            after.contains_key(key),
            !NOT_METADATA.contains(&key.as_str()),
            "{key}"
        );
    }
    let changed = after
        .into_iter()
        .filter(|(key, value)| before.get(key) != Some(value));
    changed.collect::<Map<_, _>>().into()
}

#[test]
fn everything_else_is_sent_back_unchanged() {
    let expected = json!({
        "Name": "新标题", "Overview": "新简介", "CommunityRating": 8.5, "LockData": true,
        "LockedFields": ["Tags", "Name", "Overview"],
    });
    let target = wanted("新标题", "新简介", 8.5);
    assert_eq!(changes(&item(&json!({})), &target), expected);
    // 季集号按文件名改正
    let shifted = item(&json!({"ParentIndexNumber": 2, "IndexNumber": 14}));
    let found = changes(&shifted, &target);
    assert_eq!(
        (&found["ParentIndexNumber"], &found["IndexNumber"]),
        (&json!(1), &json!(2))
    );
}

/// 空的不写、也不锁定那一项；两项都空时什么都不写。
#[test]
fn empty_texts_never_clear_what_is_there() {
    let before = item(&json!({}));
    assert_eq!(
        changes(&before, &wanted("新标题", "", 0.0)),
        json!({"Name": "新标题", "LockedFields": ["Tags", "Name"]})
    );
    assert_eq!(
        changes(&before, &wanted("  ", "新简介", 0.0)),
        json!({"Overview": "新简介", "LockedFields": ["Tags", "Overview"]})
    );
    let nothing = rewrite(&before, &wanted("", " ", 9.0)).unwrap();
    assert_eq!(
        nothing,
        Rewrite {
            item: None,
            moved: false
        }
    );
    // 只写过标题的不算锁定，简介补上以后还会写
    let half = item(&json!({"Name": "新标题", "LockedFields": ["Name"]}));
    assert!(!is_locked(&half));
    assert_eq!(changes(&half, &wanted("新标题", "", 0.0)), Value::Null);
    assert_eq!(
        changes(&half, &wanted("新标题", "新简介", 0.0))["Overview"],
        "新简介"
    );
}

#[test]
fn unchanged_content_is_not_written_again() {
    let target = wanted("新 标题", "新简介\n第二行", 8.5);
    let done = json!({"Name": "新  标题", "Overview": "新简介\r\n第二行 ", "LockData": true, "LockedFields": ["Name", "Overview"]});
    // 空白与评分的差别不算
    assert_eq!(
        rewrite(&item(&done), &target).unwrap(),
        Rewrite {
            item: None,
            moved: false
        }
    );
    // 内容相同但没有锁定：补上锁定，图不用换
    let mut open = done.clone();
    open["LockData"] = json!(false);
    let found = rewrite(&item(&open), &target).unwrap();
    assert!(found.item.is_some() && !found.moved);
    let mut other = done;
    other["Name"] = json!("别的");
    assert!(rewrite(&item(&other), &target).unwrap().moved);
}

#[test]
fn unexpected_items_are_refused() {
    let target = wanted("新标题", "新简介", 0.0);
    assert!(rewrite(&item(&json!({"Type": "Movie"})), &target).is_err());
    assert!(rewrite(&item(&json!({"LockedFields": "Name"})), &target).is_err());
    let mut bare = item(&json!({"LockedFields": null}));
    bare.remove("Type");
    assert_eq!(
        changes(&bare, &target)["LockedFields"],
        json!(["Name", "Overview"])
    );
}

#[test]
fn locks_and_images() {
    for (extra, locked) in [
        (json!({}), false),
        (json!({"LockData": true}), true),
        (json!({"LockedFields": ["Name"]}), false),
        (json!({"LockedFields": ["Overview", "Name"]}), true),
        (json!({"LockedFields": null}), false),
    ] {
        assert_eq!(is_locked(&item(&extra)), locked, "{extra}");
    }
    assert_eq!(image_tag(&item(&json!({"ImageTags": {}}))), None);
    assert_eq!(
        image_tag(&item(&json!({"ImageTags": {"Thumb": "x"}}))),
        None
    );
    assert_eq!(
        image_tag(&item(&json!({"ImageTags": {"Primary": "t"}}))),
        Some("t")
    );
    assert_eq!(image_tag(&item(&json!({}))), Some(""));
}
