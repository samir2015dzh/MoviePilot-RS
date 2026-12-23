use super::*;

const MARK: &str = "#========以下识别词由 RemoteIdentifiers 插件添加========#";

fn list(lines: &[&str]) -> Vec<Value> {
    lines.iter().map(|line| Value::from(*line)).collect()
}

fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// 依次为：现在的识别词、上次写入的行（`None` 为没有记录）、这次拉到的行；返回新的识别词。
fn run(current: &[&str], written: Option<&[&str]>, fetched: &[&str]) -> Vec<Value> {
    let written = written.map(owned);
    replace(list(current), MARK, written.as_deref(), &owned(fetched)).list
}

#[test]
fn the_marker_is_the_original_one() {
    assert_eq!(marker("RemoteIdentifiers"), MARK);
    assert!(is_marker(&format!("{MARK}\r")));
    assert!(!is_marker("# 从 RemoteIdentifiers 抄来的"));
}

#[test]
fn only_written_lines_are_replaced() {
    // 第一次写入：接在最后。
    assert_eq!(
        run(&["手写"], None, &["甲", "乙"]),
        list(&["手写", MARK, "甲", "乙"])
    );
    assert_eq!(run(&[], None, &[]), list(&[MARK]));
    // 换掉上次写的，段后面手写的还在段后面。
    assert_eq!(
        run(
            &["手写", MARK, "甲", "乙", "后写"],
            Some(&["甲", "乙"]),
            &["乙", "丙"]
        ),
        list(&["手写", MARK, "乙", "丙", "后写"])
    );
    // 没有地址时撤下自己的一段。
    assert_eq!(
        run(&["手写", MARK, "甲", "后写"], Some(&["甲"]), &[]),
        list(&["手写", MARK, "后写"])
    );
}

#[test]
fn a_line_that_only_mentions_the_plugin_is_not_the_marker() {
    let own = "# 下面几条是从 RemoteIdentifiers 里挑出来的";
    assert_eq!(
        run(&[own, "手写", MARK, "甲"], Some(&["甲"]), &["乙"]),
        list(&[own, "手写", MARK, "乙"])
    );
}

#[test]
fn edited_lines_stay_where_they_are() {
    // 甲改成了手写的“甲改”，丙被注释掉：改过的行留在原位，在写回的原行之前执行。
    assert_eq!(
        run(
            &[MARK, "甲改", "乙", "#丙", "丁", "后写"],
            Some(&["甲", "乙", "丙", "丁"]),
            &["甲", "乙", "丙", "丁"],
        ),
        list(&[MARK, "甲改", "甲", "乙", "#丙", "丙", "丁", "后写"])
    );
    // 它前面那一行这次没有了，就跟着更前面的一行。
    assert_eq!(
        run(
            &[MARK, "甲", "乙", "夹写", "丙"],
            Some(&["甲", "乙", "丙"]),
            &["甲", "丙"]
        ),
        list(&[MARK, "甲", "夹写", "丙"])
    );
}

#[test]
fn handwritten_lines_are_not_written_twice() {
    let offset = "第 <> 集 >> EP+12";
    // 手写的在标记行之前、之后都一样；注释不影响识别，照写。
    for current in [&[offset, "# 说明"][..], &[MARK, "# 说明", offset]] {
        let done = run(current, Some(&[]), &["# 说明", offset, "甲"]);
        assert_eq!(
            done.iter().filter(|line| **line == offset).count(),
            1,
            "{done:?}"
        );
        assert_eq!(done.iter().filter(|line| **line == "# 说明").count(), 2);
    }
    // 手写的删掉以后，下次同步写回共享的一份。
    let first = replace(list(&[offset]), MARK, None, &owned(&[offset]));
    assert_eq!(first.list, list(&[offset, MARK]));
    assert_eq!(run(&[MARK], Some(&[]), &[offset]), list(&[MARK, offset]));
    // 共享词表自己写了两遍的，照原样。
    assert_eq!(run(&[], None, &["甲", "甲"]), list(&[MARK, "甲", "甲"]));
}

/// 手写的一行与上次写的一行相同：标记行之后有两行，只换掉一行。
#[test]
fn a_repeated_line_is_claimed_once() {
    assert_eq!(
        run(
            &["甲", MARK, "甲", "乙", "甲"],
            Some(&["甲", "乙"]),
            &["乙"]
        ),
        list(&["甲", MARK, "乙", "甲"])
    );
}

/// 刚从 Python 版切换过来，没有记录：对不上的全部留下。
#[test]
fn lines_without_a_record_are_kept() {
    let done = replace(
        list(&["手写", MARK, "甲", "旧的或手写的", "乙\r"]),
        MARK,
        None,
        &owned(&["甲", "乙"]),
    );
    assert_eq!(done.list, list(&["手写", MARK, "甲", "旧的或手写的", "乙"]));
    assert_eq!((done.kept, done.written), (1, owned(&["甲", "乙"])));
}

/// 标记行被删掉：都归所有者，新的一段另外写在最后，已有的不重复。
#[test]
fn without_the_marker_everything_is_handwritten() {
    assert_eq!(
        run(&["手写", "甲", "乙"], Some(&["甲", "乙"]), &["甲", "丙"]),
        list(&["手写", "甲", "乙", MARK, "丙"])
    );
}

#[test]
fn each_instance_has_its_own_part() {
    let other = marker("RemoteIdentifiersTwo");
    let first = replace(list(&["手写", MARK, "甲"]), &other, None, &owned(&["乙"]));
    assert_eq!(first.list, list(&["手写", MARK, "甲", &other, "乙"]));
    let current: Vec<String> = first
        .list
        .iter()
        .map(|v| v.as_str().unwrap().into())
        .collect();
    let current: Vec<&str> = current.iter().map(String::as_str).collect();
    assert_eq!(
        run(&current, Some(&["甲"]), &["丙"]),
        list(&["手写", MARK, "丙", &other, "乙"])
    );
    // 共享词表里带着的标记行不写进来。
    assert_eq!(run(&[], None, &["甲", &other, MARK]), list(&[MARK, "甲"]));
}

#[test]
fn blank_lines_do_not_pile_up() {
    let fetched = ["甲", "", "乙", ""];
    let once = run(&["手写", "", "后写"], None, &fetched);
    assert_eq!(once, list(&["手写", "", "后写", MARK, "甲", "", "乙", ""]));
    let done = run(
        &["手写", MARK, "甲", "", "乙", "", "", "后写"],
        Some(&fetched),
        &fetched,
    );
    // 多出来的一个空行是手写的。
    assert_eq!(done, list(&["手写", MARK, "甲", "", "乙", "", "", "后写"]));
    // 设置页保存会去掉空行，之后手写的空行不会被算成插件的。
    assert_eq!(
        run(&[MARK, "甲", "乙", "后写", ""], Some(&fetched), &["甲"]),
        list(&[MARK, "甲", "后写", ""])
    );
}

#[test]
fn values_that_are_not_text_are_kept() {
    let mut current = list(&["手写", MARK, "甲"]);
    current.insert(1, Value::Null);
    current.push(serde_json::json!({"旧": 1}));
    let mut wanted = list(&["手写", MARK, "乙"]);
    wanted.insert(1, Value::Null);
    wanted.push(serde_json::json!({"旧": 1}));
    assert_eq!(
        replace(current, MARK, Some(&owned(&["甲"])), &owned(&["乙"])).list,
        wanted
    );
}

/// 随意改动后再同步：手写的行不增不减、次序不变，相同的内容再同步一次不再变化。
#[test]
fn handwritten_lines_survive_any_sequence() {
    let mut seed = 20_261_223_u64;
    let mut random = |limit: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(seed >> 33).unwrap() % limit
    };
    for _ in 0..300 {
        let (mut current, mut written): (Vec<Value>, Option<Vec<String>>) = (Vec::new(), None);
        // 手写的行各不相同，按写入次序在列表里的相对次序记录。
        for step in 0..12 {
            for insert in 0..random(3) {
                let at = random(current.len() + 1);
                current.insert(at, Value::from(format!("手写{step}-{insert}")));
            }
            // 删掉一行共享的，或者把它改成手写的。
            let shared: Vec<usize> = (0..current.len())
                .filter(|&at| current[at].as_str().unwrap().starts_with("共享"))
                .collect();
            if !shared.is_empty() {
                let at = shared[random(shared.len())];
                if random(2) == 0 {
                    current.remove(at);
                } else {
                    current[at] = Value::from(format!("手写改{step}"));
                }
            }
            let own = |list: &[Value]| -> Vec<Value> {
                let own = list
                    .iter()
                    .filter(|v| v.as_str().unwrap().starts_with("手写"));
                own.cloned().collect()
            };
            let before = own(&current);
            let fetched: Vec<String> = (0..random(6))
                .map(|_| format!("共享{}", random(8)))
                .collect();
            let done = replace(current, MARK, written.as_deref(), &fetched);
            assert_eq!(own(&done.list), before);
            let again = replace(done.list.clone(), MARK, Some(&done.written), &fetched);
            assert_eq!((&again.list, &again.written), (&done.list, &done.written));
            (current, written) = (done.list, Some(done.written));
        }
    }
}
