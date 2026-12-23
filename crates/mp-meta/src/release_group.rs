//! 制作组与字幕组匹配器（对齐 Python `app/domain/meta/releasegroup.py`）。

use std::sync::{LazyLock, Mutex};

use crate::cache::BoundedCache;
use crate::regex::Regex;

/// 内置各站点制作组/字幕组规则表（顺序与 Python `ReleaseGroupsMatcher.RELEASE_GROUPS` 一致）。
pub const BUILTIN_RELEASE_GROUPS: &[(&str, &[&str])] = &[
    ("0ff", &["FF(?:(?:A|WE)B|CD|E(?:DU|B)|TV)"]),
    ("1pt", &[]),
    ("52pt", &[]),
    ("audiences", &["Audies", "AD(?:Audio|E(?:book|)|Music|Web)"]),
    ("azusa", &[]),
    ("beitai", &["BeiTai"]),
    ("btschool", &["Bts(?:CHOOL|HD|PAD|TV)", "Zone"]),
    ("carpt", &["CarPT"]),
    (
        "chdbits",
        &[
            "CHD(?:Bits|PAD|(?:|HK)TV|WEB|)",
            "StBOX",
            "OneHD",
            "Lee",
            "xiaopie",
        ],
    ),
    ("discfan", &[]),
    ("dragonhd", &[]),
    ("eastgame", &["(?:(?:iNT|(?:HALFC|Mini(?:S|H|FH)D))-|)TLF"]),
    ("filelist", &[]),
    ("gainbound", &["(?:DG|GBWE)B"]),
    ("hares", &["Hares(?:(?:M|T)V|Web|)"]),
    ("hd4fans", &[]),
    ("hdarea", &["HDA(?:pad|rea|TV)", "EPiC"]),
    ("hdatmos", &[]),
    ("hdbd", &[]),
    ("hdchina", &["HDC(?:hina|TV|)", "k9611", "tudou", "iHD"]),
    ("hddolby", &["D(?:ream|BTV)", "(?:HD|QHstudI)o"]),
    ("hdfans", &["beAst(?:TV|)"]),
    ("hdhome", &["HDH(?:ome|Pad|TV|WEB|)"]),
    ("hdpt", &["HDPT(?:Web|)"]),
    ("hdsky", &["HDS(?:ky|TV|Pad|WEB|)", "AQLJ"]),
    ("hdtime", &[]),
    ("HDU", &[]),
    ("hdvideo", &[]),
    ("hdzone", &["HDZ(?:one|)"]),
    ("hhanclub", &["HHWEB"]),
    ("hitpt", &[]),
    ("htpt", &["HTPT"]),
    ("iptorrents", &[]),
    ("joyhd", &[]),
    ("keepfrds", &["FRDS", "Yumi", "cXcY"]),
    (
        "lemonhd",
        &["L(?:eague(?:(?:C|H)D|(?:M|T)V|NF|WEB)|HD)", "i18n", "CiNT"],
    ),
    ("mteam", &["MTeam(?:TV|)", "MPAD", "MWeb"]),
    ("nanyangpt", &[]),
    ("nicept", &[]),
    ("oshen", &[]),
    (
        "ourbits",
        &[
            "Our(?:Bits|TV)",
            "FLTTH",
            "Ao",
            "PbK",
            "MGs",
            "iLove(?:HD|TV)",
        ],
    ),
    ("panda", &["Panda", "AilMWeb"]),
    ("piggo", &["PiGo(?:NF|(?:H|WE)B)"]),
    ("ptchina", &[]),
    ("pterclub", &["PTer(?:DIY|Game|(?:M|T)V|WEB|)"]),
    ("pthome", &["PTH(?:Audio|eBook|music|ome|tv|WEB|)"]),
    ("ptmsg", &[]),
    (
        "ptsbao",
        &[
            "PTsbao",
            "OPS",
            "F(?:Fans(?:AIeNcE|BD|D(?:VD|IY)|TV|WEB)|HDMv)",
            "SGXT",
        ],
    ),
    ("pttime", &[]),
    ("putao", &["PuTao"]),
    ("soulvoice", &[]),
    ("springsunday", &["CMCT(?:V|)"]),
    ("sharkpt", &["Shark(?:WEB|DIY|TV|MV|)"]),
    ("tccf", &[]),
    ("tjupt", &["TJUPT"]),
    (
        "totheglory",
        &["TTG", "WiKi", "NGB", "DoA", "(?:ARi|ExRE)N"],
    ),
    ("U2", &[]),
    ("ultrahd", &[]),
    (
        "others",
        &[
            "B(?:MDru|eyondHD|TN)",
            "C(?:fandora|trlhd|MRG)",
            "DON",
            "EVO",
            "FLUX",
            "HONE(?:yG|)",
            "N(?:oGroup|T(?:b|G))",
            "PandaMoon",
            "SMURF",
            "T(?:EPES|aengoo|rollHD )",
        ],
    ),
    (
        "anime",
        &[
            "ANi",
            "HYSUB",
            "KTXP",
            "LoliHouse",
            "MCE",
            "Nekomoe kissaten",
            "SweetSub",
            "MingY",
            "(?:Lilith|NC)-Raws",
            "织梦字幕组",
            "枫叶字幕组",
            "猎户手抄部",
            "喵萌奶茶屋",
            "漫猫字幕社",
            "霜庭云花Sub",
            "北宇治字幕组",
            "氢气烤肉架",
            "云歌字幕组",
            "萌樱字幕组",
            "极影字幕社",
            "悠哈璃羽字幕社",
            "❀拨雪寻春❀",
            "沸羊羊(?:制作|字幕组)",
            "(?:桜|樱)都字幕组",
        ],
    ),
    ("forge", &["FROG(?:E|Web|)"]),
    ("ubits", &["UB(?:its|WEB|TV)"]),
];

static BUILTIN_RELEASE_GROUPS_PATTERN: LazyLock<String> = LazyLock::new(|| {
    let mut all = Vec::new();
    for (_, site_groups) in BUILTIN_RELEASE_GROUPS {
        for group in *site_groups {
            all.push(*group);
        }
    }
    all.join("|")
});

static RELEASE_GROUP_REGEX_CACHE: LazyLock<Mutex<BoundedCache<String, Option<Regex>>>> =
    LazyLock::new(|| Mutex::new(BoundedCache::new(64)));

/// 返回拼接好的内置制作组正则表达式片段。
#[must_use]
pub fn builtin_release_groups_pattern() -> &'static str {
    BUILTIN_RELEASE_GROUPS_PATTERN.as_str()
}

/// 合并内置与自定义制作组，返回完整正则片段。
#[must_use]
pub fn build_release_groups_pattern(custom_groups: Option<&[String]>) -> String {
    let builtin = builtin_release_groups_pattern();
    let Some(custom) = custom_groups else {
        return builtin.to_string();
    };
    let filtered: Vec<&str> = custom
        .iter()
        .map(String::as_str)
        .filter(|item| !item.is_empty())
        .collect();
    if filtered.is_empty() {
        return builtin.to_string();
    }
    format!("{builtin}|{}", filtered.join("|"))
}

/// 编译制作组匹配正则，不经缓存；任一条自定义制作组写错都会让整条（含内置表）失效。
pub fn try_compile_release_group_regex(groups: &str) -> fancy_regex::Result<Regex> {
    Regex::new(&format!(
        r"(?i)([-@\[￡【&])((?:{groups}))($|[@.\s\]\[】&])"
    ))
}

/// 编译制作组匹配正则，带进程内有界缓存。
#[must_use]
pub fn compile_release_group_regex(groups: &str) -> Option<Regex> {
    if groups.is_empty() {
        return None;
    }
    {
        let mut cache = RELEASE_GROUP_REGEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.get_cloned(&groups.to_string()) {
            return cached;
        }
    }
    let compiled = try_compile_release_group_regex(groups).ok();
    let mut cache = RELEASE_GROUP_REGEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.insert(groups.to_string(), compiled.clone());
    compiled
}

/// 使用已编译正则从标题提取制作组/字幕组，多个按出现顺序去重并用 `@` 拼接。
#[must_use]
pub fn match_release_group_with_regex(title: &str, regex: Option<&Regex>) -> Option<String> {
    if title.is_empty() {
        return None;
    }
    let regex = regex?;
    let padded = format!("{title} ");
    let mut unique: Vec<String> = Vec::new();
    let mut search_start = 0usize;
    while search_start < padded.len() {
        let remainder = &padded[search_start..];
        let Some(cap) = regex.captures(remainder) else {
            break;
        };
        let Some(matched) = cap.get(0) else {
            break;
        };
        let matched_start = search_start + matched.start();
        let matched_end = search_start + matched.end();
        if let Some(item) = cap.get(2) {
            let value = item.as_str().to_string();
            if !unique.contains(&value) {
                unique.push(value);
            }
            // 推进到组名结束位置而非右边界分隔符之后，使 `[DMG&VCB-Studio]` 中的 `&` 可作为下一个组的左边界。
            search_start += item.end();
        } else {
            search_start = matched_end;
        }
        if search_start <= matched_start {
            if matched_end > matched_start {
                search_start = matched_end;
            } else if let Some(ch) = padded[search_start..].chars().next() {
                search_start += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    (!unique.is_empty()).then(|| unique.join("@"))
}

/// 制作组/字幕组匹配器，可持有自定义制作组覆盖配置。
#[derive(Clone, Debug, Default)]
pub struct ReleaseGroupsMatcher {
    custom_groups: Vec<String>,
}

impl ReleaseGroupsMatcher {
    /// 使用内置制作组表构造匹配器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用内置表叠加自定义制作组构造匹配器。
    #[must_use]
    pub fn with_custom_groups(custom_groups: Vec<String>) -> Self {
        Self { custom_groups }
    }

    /// 返回当前生效的制作组规则拼接串。
    #[must_use]
    pub fn release_groups_pattern(&self) -> String {
        let custom = (!self.custom_groups.is_empty()).then_some(self.custom_groups.as_slice());
        build_release_groups_pattern(custom)
    }

    /// 从标题中匹配制作组/字幕组，未命中时返回空字符串（与 Python `ReleaseGroupsMatcher.match` 一致）。
    #[must_use]
    pub fn match_title(&self, title: Option<&str>, groups: Option<&str>) -> String {
        let Some(title) = title.filter(|value| !value.is_empty()) else {
            return String::new();
        };
        let effective = match groups.filter(|value| !value.is_empty()) {
            Some(explicit) => explicit.to_string(),
            None => self.release_groups_pattern(),
        };
        let regex = compile_release_group_regex(&effective);
        match_release_group_with_regex(title, regex.as_ref()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::ReleaseGroupsMatcher;

    #[test]
    fn matches_builtin_and_custom_groups() {
        let matcher = ReleaseGroupsMatcher::new();
        assert_eq!(
            matcher.match_title(Some("Bluey S03 2021 2160p WEB-DL H.265 AAC 2.0-FFAB"), None),
            "FFAB"
        );
        assert_eq!(
            matcher.match_title(
                Some("Bluey S03 2021 2160p WEB-DL H.265 AAC 2.0-❀拨雪寻春❀"),
                None
            ),
            "❀拨雪寻春❀"
        );

        let custom = ReleaseGroupsMatcher::with_custom_groups(vec![
            "VCB-Studio|hyakuhuyu|DMG|GM-Team".to_string(),
        ]);
        assert_eq!(
            custom.match_title(
                Some("[DMG&VCB-Studio] Youkoso Jitsuryoku Shijou Shugi no Kyoushitsu e"),
                None
            ),
            "DMG@VCB-Studio"
        );
    }
}
