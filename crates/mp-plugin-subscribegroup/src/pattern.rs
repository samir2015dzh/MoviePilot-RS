//! 写进订阅的正则：把识别出的分辨率、质量、特效换成主程序的写法，并保证写进去的规则至少匹配刚下载的这个种子。
//!
//! 订阅的过滤条件都按正则匹配种子标题。识别结果是去掉分隔符、重新排过次序的文字，原样写进去可能一个种子都匹配不到
//! （如标题里的 `DV.HDR` 识别成 `HDR DV`），或者因为特殊字符变成别的意思（如制作组 `A+B`）。

use std::sync::LazyLock;

use mp_filter::model::TorrentSnapshot;
use mp_filter::{ExtraFilterParams, compile_rule_pattern, filter_torrent};
use regex::Regex;

/// 识别文字开头匹配左边的写法时换成右边，依次判断，次序与原插件相同。
type Table = Vec<(Regex, &'static str)>;

fn table(items: &[(&str, &'static str)]) -> Table {
    items
        .iter()
        .map(|(pattern, value)| {
            let pattern = Regex::new(&format!("(?i)^(?:{pattern})")).expect("内置正则");
            (pattern, *value)
        })
        .collect()
}

static RESOLUTION: LazyLock<Table> = LazyLock::new(|| {
    table(&[
        ("1080[pi]|x1080", "1080[pi]|x1080"),
        ("4K|2160p|x2160", "4K|2160p|x2160"),
        ("720[pi]|x720", "720[pi]|x720"),
    ])
});

static QUALITY: LazyLock<Table> = LazyLock::new(|| {
    let original = "Blu-?Ray.+VC-?1|Blu-?Ray.+AVC|UHD.+blu-?ray.+HEVC|MiniBD";
    table(&[
        (original, original),
        ("Remux", "Remux"),
        ("Blu-?Ray", "Blu-?Ray"),
        ("UHD|UltraHD", "UHD|UltraHD"),
        ("WEB-?DL|WEB-?RIP", "WEB-?DL|WEB-?RIP"),
        ("HDTV", "HDTV"),
        ("[Hx].?265|HEVC", "[Hx].?265|HEVC"),
        ("[Hx].?264|AVC", "[Hx].?264|AVC"),
    ])
});

/// 左边照抄原插件：它在原始字符串里多写了一层反斜杠，`[\\s.]` 只匹配反斜杠、`s` 和点。
static EFFECT: LazyLock<Table> = LazyLock::new(|| {
    table(&[
        (
            r"Dolby[\\s.]+Vision|DOVI|[\\s.]+DV[\\s.]+",
            r"Dolby[\s.]+Vision|DOVI|[\s.]+DV[\s.]+",
        ),
        (r"Dolby[\\s.]*\\+?Atmos|Atmos", r"Dolby[\s.]*\+?Atmos|Atmos"),
        (
            r"[\\s.]+HDR[\\s.]+|HDR10|HDR10\\+",
            r"[\s.]+HDR[\s.]+|HDR10|HDR10\+",
        ),
        (r"[\\s.]+SDR[\\s.]+", r"[\s.]+SDR[\s.]+"),
    ])
});

/// 换成主程序的写法；不认识的原样返回（Python `__parse_pix`、`__parse_type`、`__parse_effect`）。
#[must_use]
pub fn standard(field: &str, text: &str) -> String {
    let table = match field {
        "resolution" => &RESOLUTION,
        "quality" => &QUALITY,
        "effect" => &EFFECT,
        _ => return text.to_owned(),
    };
    let mut text = text.to_owned();
    for (pattern, value) in table.iter() {
        if pattern.is_match(&text) {
            (*value).clone_into(&mut text);
        }
    }
    text
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// 一段来自标题的文字作为正则：当成正则时仍然匹配它自己就原样写，与原插件相同；否则转义。
fn literal(text: &str) -> String {
    let itself = compile_rule_pattern(text).is_ok()
        && compile_rule_pattern(&format!("^(?:{text})$"))
            .is_ok_and(|pattern| pattern.is_match(text).unwrap_or(false));
    if itself {
        text.to_owned()
    } else {
        escape(text)
    }
}

/// 识别结果用空格或 `@` 连接多个词。
fn words(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || c == '@')
        .filter(|word| !word.is_empty())
}

fn joined<'a>(words: impl Iterator<Item = &'a str>) -> String {
    words.map(escape).collect::<Vec<_>>().join(".+")
}

/// 主程序会不会用这条规则选中这个种子。
#[must_use]
pub fn accepts(field: &str, pattern: &str, torrent: &TorrentSnapshot) -> bool {
    let pattern = Some(pattern.to_owned());
    let mut params = ExtraFilterParams::default();
    match field {
        "include" => params.include = pattern,
        "quality" => params.quality = pattern,
        "resolution" => params.resolution = pattern,
        _ => params.effect = pattern,
    }
    filter_torrent(torrent, &params)
}

/// 第一条匹配得到这个种子的写法；种子没有标题时无从验证，用原插件的写法。
fn choose(field: &str, candidates: Vec<String>, torrent: &TorrentSnapshot) -> Option<String> {
    let mut candidates = candidates.into_iter().filter(|item| !item.is_empty());
    if torrent.title.as_deref().is_none_or(str::is_empty) {
        return candidates.next();
    }
    candidates.find(|item| accepts(field, item, torrent))
}

/// 分辨率、质量或特效的规则；怎么写都匹配不到这个种子时为 `None`。
#[must_use]
pub fn resource(field: &str, text: &str, torrent: &TorrentSnapshot) -> Option<String> {
    let mut first = standard(field, text);
    if first == text {
        first = literal(text);
    }
    // 识别时特效的次序与标题相反，先按标题的次序写。
    let candidates = vec![first, joined(words(text).rev()), joined(words(text))];
    choose(field, candidates, torrent)
}

/// 制作组与自定义占位符的包含规则；两者不能同时匹配时只留制作组，都匹配不到时为 `None`。
#[must_use]
pub fn include(team: &str, customization: &str, torrent: &TorrentSnapshot) -> Option<String> {
    let whole = || words(customization).chain(words(team));
    let parts = [customization, team].into_iter();
    let parts: Vec<String> = parts.filter(|part| !part.is_empty()).map(literal).collect();
    let candidates = vec![
        parts.join(".+"),
        joined(whole()),
        joined(whole().rev()),
        joined(words(team)),
        joined(words(team).rev()),
    ];
    choose("include", candidates, torrent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn torrent(title: &str) -> TorrentSnapshot {
        TorrentSnapshot {
            title: Some(title.to_owned()),
            ..TorrentSnapshot::default()
        }
    }

    #[test]
    fn plain_names_are_written_as_they_are() {
        for name in ["CHDWEB", "D-Z0N3", "ADWeb@FRDS", "V.C", "字幕组", "A&B"] {
            assert_eq!(literal(name), name);
        }
    }

    #[test]
    fn special_characters_are_escaped() {
        for (name, wanted) in [
            ("A+B", r"A\+B"),
            ("C++", r"C\+\+"),
            ("A|B", r"A\|B"),
            ("[Team]", r"\[Team\]"),
            ("x)|(y", r"x\)\|\(y"),
            ("(Team", r"\(Team"),
            ("a$b", r"a\$b"),
        ] {
            assert_eq!(literal(name), wanted, "{name}");
            let title = format!("Show S01 1080p WEB-DL-{name}");
            assert_eq!(include(name, "", &torrent(&title)).as_deref(), Some(wanted));
            assert!(!accepts("include", wanted, &torrent("Show S01 1080p")));
        }
    }

    #[test]
    fn effects_follow_the_title() {
        let title = torrent("Show.S01E01.2160p.WEB-DL.DV.HDR.H.265-Team");
        assert_eq!(
            resource("effect", "HDR DV", &title).as_deref(),
            Some("DV.+HDR")
        );
        let title = torrent("Show S01E01 2160p HDR DV H265-Team");
        assert_eq!(
            resource("effect", "HDR DV", &title).as_deref(),
            Some("HDR DV")
        );
        let title = torrent("Show S01E01 2160p HDR10+ H265-Team");
        assert_eq!(
            resource("effect", "HDR10+", &title).as_deref(),
            Some(r"[\s.]+HDR[\s.]+|HDR10|HDR10\+")
        );
        assert_eq!(resource("effect", "3D", &title), None);
    }

    #[test]
    fn team_and_customization() {
        let title = torrent("Show S01 1080p 简繁 HEVC-ANi&LoliHouse");
        let include = |team, customization| include(team, customization, &title);
        assert_eq!(
            include("ANi@LoliHouse", "").as_deref(),
            Some("ANi.+LoliHouse")
        );
        assert_eq!(
            include("LoliHouse", "简繁").as_deref(),
            Some("简繁.+LoliHouse")
        );
        assert_eq!(include("", "简繁").as_deref(), Some("简繁"));
        // 占位符在制作组后面、不在标题里、都不在。
        assert_eq!(
            include("Show", "简繁").as_deref(),
            Some("Show.+简繁"),
            "次序按标题"
        );
        assert_eq!(include("LoliHouse", "内封").as_deref(), Some("LoliHouse"));
        assert_eq!(include("Other", "内封"), None);
        // 没有标题时照原插件写。
        let nothing = TorrentSnapshot::default();
        assert_eq!(
            super::include("Team", "简繁", &nothing).as_deref(),
            Some("简繁.+Team")
        );
    }
}
