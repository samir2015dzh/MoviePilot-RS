use super::*;
use serde_json::json;

/// 库里一季的分集，条目编号是 `s<季>e<集>`。
fn library(seasons: &[(i64, &[i64])]) -> Library {
    let mut items = Vec::new();
    for (season, numbers) in seasons {
        for number in *numbers {
            items.push(json!({"Id": format!("s{season}e{number}"), "ParentIndexNumber": season, "IndexNumber": number}));
        }
    }
    items_library(&items)
}

fn items_library(items: &[Value]) -> Library {
    let items: Vec<_> = items
        .iter()
        .map(|item| item.as_object().unwrap().clone())
        .collect();
    Library::new(&items)
}

/// 剧集组的一季，`ids` 是 TMDB 分集编号。
fn season(number: i64, ids: impl IntoIterator<Item = i64>) -> Value {
    let episodes: Vec<Value> = ids
        .into_iter()
        .enumerate()
        .map(|(order, id)| json!({"id": id, "order": order, "name": format!("标题{id}"), "overview": "简介"}))
        .collect();
    json!({"order": number, "episodes": episodes})
}

fn group(name: &str, seasons: &[Value]) -> Group {
    Group::new(name, seasons)
}

/// 写到哪个条目 → TMDB 分集编号。
fn written(plan: &Plan) -> Vec<(String, i64)> {
    plan.writes
        .iter()
        .map(|write| (write.item.clone(), write.episode.id.as_i64().unwrap()))
        .collect()
}

fn pairs(season: i64, numbers: impl IntoIterator<Item = i64>, shift: i64) -> Vec<(String, i64)> {
    numbers
        .into_iter()
        .map(|number| (format!("s{season}e{number}"), number + shift))
        .collect()
}

fn check(held: &[i64], count: i64, manual: bool) -> Result<Vec<(String, i64)>, String> {
    let groups = [group("甲", &[season(1, 101..101 + count)])];
    let plan = plan(&library(&[(1, held)]), &groups, manual);
    if plan.writes.is_empty() {
        return Err(plan.notes.join("；"));
    }
    Ok(written(&plan))
}

#[test]
fn automatic_matching_needs_every_episode_from_the_start() {
    let numbers: Vec<i64> = (1..=12).collect();
    assert_eq!(check(&numbers, 12, false), Ok(pairs(1, 1..=12, 100)));
    let from_zero: Vec<i64> = (0..12).collect();
    assert_eq!(check(&from_zero, 12, false), Ok(pairs(1, 0..12, 101)));
    // 只有第 13–24 集：原插件会写成第 1–12 集
    let later: Vec<i64> = (13..=24).collect();
    let reason = check(&later, 12, false).unwrap_err();
    assert!(reason.contains("集号是 13 到 24"), "{reason}");
    // 数量相等但中间缺集：原插件从缺的那一集起全部错位
    assert!(check(&[1, 2, 4], 3, false).is_err());
    assert!(check(&[2, 3, 4], 3, false).is_err());
    // 数量不等
    let reason = check(&[1, 2], 3, false).unwrap_err();
    assert!(reason.contains("库里有 2 集，剧集组里有 3 集"), "{reason}");
    assert!(check(&[0, 1, 2, 3], 3, false).is_err());
}

#[test]
fn a_chosen_group_skips_missing_episodes_without_shifting() {
    assert_eq!(check(&[2, 5], 6, true), Ok(pairs(1, [2, 5], 100)));
    // 多出来的不写
    assert_eq!(check(&[1, 2, 3, 4], 2, true), Ok(pairs(1, [1, 2], 100)));
    // 第 0 集：齐全时从 0 数；正好多出一集时是特别篇
    assert_eq!(check(&[0, 1, 2], 3, true), Ok(pairs(1, [0, 1, 2], 101)));
    assert_eq!(check(&[0, 1, 2, 3], 3, true), Ok(pairs(1, [1, 2, 3], 100)));
    assert_eq!(check(&[0, 1, 3], 3, true), Ok(pairs(1, [1, 3], 100)));
    // 分不清从 0 还是从 1 数
    for held in [&[0, 2][..], &[0, 1], &[0, 1, 2, 3, 4]] {
        let reason = check(held, 3, true).unwrap_err();
        assert!(reason.contains("分不清"), "{held:?} {reason}");
    }
}

#[test]
fn only_a_single_answer_is_written() {
    let held = library(&[(1, &[1, 2]), (2, &[1, 2])]);
    let one = |first: &[Value]| group("甲", first);
    // 两个剧集组都对得上、内容相同
    let same = [one(&[season(1, [1, 2])]), group("乙", &[season(1, [1, 2])])];
    let expected = [("s1e1".to_owned(), 1), ("s1e2".to_owned(), 2)];
    assert_eq!(written(&plan(&held, &same, false)), expected);
    // 内容不同
    let differ = [
        one(&[season(1, [1, 2])]),
        group("乙", &[season(1, [2, 1]), season(2, [3, 4])]),
    ];
    let found = plan(&held, &differ, false);
    assert_eq!(
        written(&found),
        [("s2e1".to_owned(), 3), ("s2e2".to_owned(), 4)]
    );
    assert!(
        found.notes[0].contains("分集不同，不自动写"),
        "{:?}",
        found.notes
    );
    // 同一集被分到两季
    let twice = [one(&[season(1, [1, 2])]), group("乙", &[season(2, [2, 3])])];
    let found = plan(&held, &twice, false);
    assert!(
        found.writes.is_empty() && found.notes.len() == 2,
        "{found:?}"
    );
    // 同一组里有两个相同季号
    let repeated = [one(&[
        season(1, [1, 2]),
        season(1, [3, 4]),
        season(2, [5, 6]),
    ])];
    assert_eq!(
        written(&plan(&held, &repeated, true)),
        [("s2e1".to_owned(), 5), ("s2e2".to_owned(), 6)]
    );
    // 列表次序与 order 不一致
    let mut shuffled = season(1, [1, 2]);
    shuffled["episodes"][0]["order"] = json!(5);
    assert!(plan(&held, &[one(&[shuffled])], true).writes.is_empty());
}

#[test]
fn library_prefers_file_names_and_skips_what_is_not_one_episode() {
    let item = |id: &str, season: Value, number: Value, path: &str| json!({"Id": id, "ParentIndexNumber": season, "IndexNumber": number, "Path": path});
    let mut virtual_item = item("v", json!(1), json!(9), "");
    virtual_item["LocationType"] = json!("Virtual");
    let mut ranged = item("r", json!(3), json!(1), "/m/a.mkv");
    ranged["IndexNumberEnd"] = json!(2);
    let library = items_library(&[
        item("a", json!(1), json!(7), "/m/Show/Season 1/Show.S02E03.mkv"),
        item("again", json!(2), json!(3), "/m/Show/other/Show.S02E03.mkv"),
        item("b", json!(1), json!(4), "D:\\m\\Season 05\\04.mkv"),
        item("c", json!(4), json!(1), "/m/Show S04E01-E03.mkv"),
        item("d", json!(4), json!(2), "/m/Show S04E02.mkv"),
        item("e", json!(4), json!(4), "/m/Show S04E04-1080p.mkv"),
        item("f", json!(4), json!(5), "/m/Show S04E05-06.mkv"),
        ranged,
        virtual_item,
        item("n", Value::Null, json!(1), "/m/a.mkv"),
        item("", json!(1), json!(1), "/m/a.mkv"),
    ]);
    let single = |id: &str| Slot::Item(id.to_owned());
    let expected = BTreeMap::from([
        (2, BTreeMap::from([(3, single("a"))])),
        (3, BTreeMap::from([(1, Slot::Merged), (2, Slot::Merged)])),
        (
            4,
            BTreeMap::from([
                (1, Slot::Merged),
                (2, single("d")),
                (3, Slot::Merged),
                (4, single("e")),
                (5, Slot::Merged),
                (6, Slot::Merged),
            ]),
        ),
        (5, BTreeMap::from([(4, single("b"))])),
    ]);
    assert_eq!(library.seasons, expected);
    // 合在一起的算在库里，但不写
    let groups = [group("甲", &[season(4, 1..=6)])];
    let found = plan(&library, &groups, false);
    assert_eq!(written(&found), [("d".to_owned(), 2), ("e".to_owned(), 4)]);
    assert_eq!(found.notes.len(), 4);
}

#[test]
fn odd_group_content_is_read_as_missing() {
    let seasons = [
        json!({"order": 1, "episodes": [{"id": 1, "name": " 甲 ", "overview": null, "still_path": "", "vote_average": null}]}),
        json!({"order": null, "episodes": [{}]}),
        json!({"order": 2, "episodes": []}),
        json!({"order": 3}),
        json!(5),
    ];
    let group = group("甲", &seasons);
    assert_eq!(group.seasons.len(), 1);
    let episode = &group.seasons[0].episodes[0];
    assert_eq!(
        (episode.name.as_str(), episode.overview.as_str()),
        ("甲", "")
    );
    assert_eq!((episode.rating, &episode.still), (0.0, &None));
}
