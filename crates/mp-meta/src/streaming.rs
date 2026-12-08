//! 流媒体平台简称与标准名称表（对齐 Python `app/domain/meta/streamingplatform.py`）。

use std::collections::HashMap;
use std::sync::LazyLock;

/// 内置流媒体平台 `(简称, 全称)` 列表，顺序与 Python `StreamingPlatforms.STREAMING_PLATFORMS` 完全一致。
pub const BUILTIN_STREAMING_PLATFORMS: &[(&str, &str)] = &[
    ("AMZN", "Amazon"),
    ("NF", "Netflix"),
    ("ATVP", "Apple TV+"),
    ("iT", "iTunes"),
    ("DSNP", "Disney+"),
    ("HS", "Hotstar"),
    ("APPS", "Disney+ MENA"),
    ("PMTP", "Paramount+"),
    ("HMAX", "Max"),
    ("", "Max"),
    ("HULU", "Hulu Networks"),
    ("MA", "Movies Anywhere"),
    ("BCORE", "Bravia Core"),
    ("MS", "Microsoft Store"),
    ("SHO", "Showtime"),
    ("STAN", "Stan"),
    ("PCOK", "Peacock"),
    ("SKST", "SkyShowtime"),
    ("NOW", "Now"),
    ("FXTL", "Foxtel Now"),
    ("BNGE", "Binge"),
    ("CRKL", "Crackle"),
    ("RKTN", "Rakuten TV"),
    ("ALL4", "Channel 4"),
    ("AS", "Adult Swim"),
    ("BRTB", "Brtb TV"),
    ("CNLP", "Canal+"),
    ("CRIT", "Criterion Channel"),
    ("DSCP", "Discovery+"),
    ("FOOD", "Food Network"),
    ("MUBI", "Mubi"),
    ("PLAY", "Google Play"),
    ("YT", "YouTube"),
    ("", "friDay"),
    ("", "KKTV"),
    ("", "ofiii"),
    ("", "LiTV"),
    ("", "MyVideo"),
    ("Hami", "Hami Video"),
    ("HamiVideo", "Hami Video"),
    ("MW", "meWATCH"),
    ("CATCHPLAY", "CATCHPLAY+"),
    ("CPP", "CATCHPLAY+"),
    ("LINETV", "LINE TV"),
    ("VIU", "Viu"),
    ("IQ", ""),
    ("", "WeTV"),
    ("ABMA", "Abema"),
    ("ADN", ""),
    ("AT-X", ""),
    ("Baha", ""),
    ("BG", "B-Global"),
    ("CR", "Crunchyroll"),
    ("", "DMM"),
    ("FOD", ""),
    ("FUNi", "Funimation"),
    ("HIDI", "HIDIVE"),
    ("UNXT", "U-NEXT"),
    ("FAA", "Filmarchiv Austria"),
    ("CC", "Comedy Central"),
    ("iP", "BBC iPlayer"),
    ("9NOW", "9Now"),
    ("ABC", ""),
    ("", "AMC"),
    ("", "ZEE5"),
    ("", "WAVO"),
    ("SHAHID", "Shahid"),
    ("Flixole", "FlixOlé"),
    ("TOU", "Ici TOU.TV"),
    ("ROKU", "Roku"),
    ("KNPY", "Kanopy"),
    ("SNXT", "Sun NXT"),
    ("CUR", "Curiosity Stream"),
    ("MY5", "Channel 5"),
    ("AHA", "aha"),
    ("WOWP", "WOW Presents Plus"),
    ("JC", "JioCinema"),
    ("", "Dekkoo"),
    ("FILMZIE", "Filmzie"),
    ("HoiChoi", "Hoichoi"),
    ("VIKI", "Rakuten Viki"),
    ("SF", "SF Anytime"),
    ("PLEX", "Plex"),
    ("SHDR", "Shudder"),
    ("CRAV", "Crave"),
    ("CPE", "Cineplex Entertainment"),
    ("JF HC", ""),
    ("JF", ""),
    ("JFFP", ""),
    ("VIAP", "Viaplay"),
    ("TUBI", "TubiTV"),
    ("", "PBS"),
    ("PBSK", "PBS KIDS"),
    ("LGP", "Lionsgate Play"),
    ("", "CTV"),
    ("", "Cineverse"),
    ("LN", "Love Nature"),
    ("MP", "Movistar Plus+"),
    ("RUNTIME", "Runtime"),
    ("STZ", "STARZ"),
    ("FUBO", "fuboTV"),
    ("TENK", "Tënk"),
    ("KNOW", "Knowledge Network"),
    ("TVO", "tvo"),
    ("", "OVID"),
    ("CBC", "CBC Gem"),
    ("FANDOR", "fandor"),
    ("CW", "The CW"),
    ("KNPY", "Kanopy"),
    ("FREE", "Freeform"),
    ("AE", "A&E"),
    ("LIFE", "Lifetime"),
    ("WWEN", "WWE Network"),
    ("CMAX", "Cinemax"),
    ("HLMK", "Hallmark"),
    ("BYU", "BYUtv"),
    ("", "ViX"),
    ("VICE", "Viceland"),
    ("", "TVING"),
    ("USAN", "USA Network"),
    ("FOX", ""),
    ("", "TCM"),
    ("BRAV", "BravoTV"),
    ("", "TNT"),
    ("", "ZDF"),
    ("", "IndieFlix"),
    ("", "TLC"),
    ("", "HGTV"),
    ("ANPL", "Animal Planet"),
    ("TRVL", "Travel Channel"),
    ("", "VH1"),
    ("SAINA", "Saina Play"),
    ("SP", "Saina Play"),
    ("OXGN", "Oxygen"),
    ("PSN", "PlayStation Network"),
    ("PMNT", "Paramount Network"),
    ("FAWESOME", "Fawesome"),
    ("KLASSIKI", "Klassiki"),
    ("STRP", "Star+"),
    ("NATG", "National Geographic"),
    ("REVEEL", "Reveel"),
    ("FYI", "FYI Network"),
    ("WatchiT", "WATCH IT"),
    ("ITVX", "ITV"),
    ("GAIA", "Gaia"),
    ("", "FlixLatino"),
    ("CNNP", "CNN+"),
    ("TROMA", "Troma"),
    ("IVI", "Ivi"),
    ("9NOW", "9Now"),
    ("A3P", "Atresplayer"),
    ("7PLUS", "7plus"),
    ("", "SBS"),
    ("TEN", "10Play"),
    ("AUBC", ""),
    ("DSNY", "Disney Networks"),
    ("OSN", "OSN+"),
    ("SVT", "Sveriges Television"),
    ("LACINETEK", "LaCinetek"),
    ("", "Maxdome"),
    ("RTL", "RTL+"),
    ("ARTE", "Arte"),
    ("JOYN", "Joyn"),
    ("TV2", "TV 2"),
    ("3SAT", "3sat"),
    ("FILMINGO", "filmingo"),
    ("", "WOW"),
    ("OKKO", "Okko"),
    ("", "Go3"),
    ("ARGP", "Argo"),
    ("VOYO", "Voyo"),
    ("VMAX", "vivamax"),
    ("FILMIN", "Filmin"),
    ("", "Mitele"),
    ("MY5", "Channel 5"),
    ("", "ARD"),
    ("BK", "Bentkey"),
    ("BOOM", "Boomerang"),
    ("", "CBS"),
    ("CLBI", "Club illico"),
    ("CMOR", "C More"),
    ("CMT", ""),
    ("", "CNBC"),
    ("COOK", "Cooking Channel"),
    ("CWS", "CW Seed"),
    ("DCU", "DC Universe"),
    ("DDY", "Digiturk Dilediğin Yerde"),
    ("DEST", "Destination America"),
    ("DISC", "Discovery Channel"),
    ("DW", "DailyWire+"),
    ("DLWP", "DailyWire+"),
    ("DPLY", "dplay"),
    ("DRPO", "Dropout"),
    ("EPIX", "EPIX MGM+"),
    ("ESQ", "Esquire"),
    ("ETV", "E!"),
    ("FBWatch", "Facebook Watch"),
    ("FPT", "FPT Play"),
    ("FTV", "France.tv"),
    ("GLOB", "GloboSat Play"),
    ("GLBO", "Globoplay"),
    ("GO90", "go90"),
    ("HIST", "History Channel"),
    ("HPLAY", "Hungama Play"),
    ("KS", "Kaleidescape"),
    ("", "MBC"),
    ("MMAX", "ManoramaMAX"),
    ("MNBC", "MSNBC"),
    ("MTOD", "Motor Trend OnDemand"),
    ("NBC", ""),
    ("NBLA", "Nebula"),
    ("NICK", "Nickelodeon"),
    ("ODK", "OnDemandKorea"),
    ("POGO", "PokerGO"),
    ("PUHU", "puhutv"),
    ("QIBI", "Quibi"),
    ("RTE", "RTÉ"),
    ("SESO", "Seeso"),
    ("SPIK", "Spike"),
    ("SS", "Simply South"),
    ("SYFY", "SyFy"),
    ("TIMV", "TIMvision"),
    ("TK", "Tentkotta"),
    ("", "TV4"),
    ("TVL", "TV Land"),
    ("", "TVNZ"),
    ("", "UKTV"),
    ("VLCT", "Discovery Velocity"),
    ("VMEO", "Vimeo"),
    ("VRV", "VRV Defunct"),
    ("WTCH", "Watcha"),
    ("", "NowPlayer"),
    ("HuluJP", "Hulu Networks"),
    ("Gaga", "GagaOOLala"),
    ("MyTVS", "MyTVSuper"),
    ("", "BBC"),
    ("CC", "Comedy Central"),
    ("NowE", "Now E"),
    ("WAVVE", "Wavve"),
    ("SE", ""),
    ("", "BritBox"),
    ("AOD", "Anime on Demand"),
    ("AF", ""),
    ("BCH", "Bandai Channel"),
    ("VMJ", "VideoMarket"),
    ("LFTL", "Laftel"),
    ("WAKA", "Wakanim"),
    ("WAKANIM", "Wakanim"),
    ("AO", "AnimeOnegai"),
    ("", "Lemino"),
    ("VIDIO", "Vidio"),
    ("TVER", "TVer"),
    ("", "MBS"),
    ("LFTLNET", "Laftel"),
    ("JONU", "Jonu Play"),
    ("PlutoTV", "Pluto TV"),
    ("AbemaTV", "Abema"),
    ("", "dTV"),
    ("NYMEY", "Nymey"),
    ("SMNS", "SAMANSA"),
    ("CTHP", "CATCHPLAY+"),
    ("HBOGO", "HBO GO"),
    ("HBO", "HBO"),
    ("FPTP", "FPT Play"),
    ("", "LOCIPO"),
    ("DANT", "DANET"),
    ("OV", "OceanVeil"),
];

static LOOKUP_CACHE: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let mut map = HashMap::with_capacity(BUILTIN_STREAMING_PLATFORMS.len() * 2);
    for &(short_name, full_name) in BUILTIN_STREAMING_PLATFORMS {
        let canonical = if full_name.is_empty() {
            short_name
        } else {
            full_name
        };
        if canonical.is_empty() {
            continue;
        }
        if !short_name.is_empty() {
            map.insert(short_name.to_uppercase(), canonical.to_string());
        }
        if !full_name.is_empty() {
            map.insert(full_name.to_uppercase(), canonical.to_string());
        }
    }
    map
});

/// 流媒体平台名称查询入口。
pub struct StreamingPlatforms;

impl StreamingPlatforms {
    /// 返回内置流媒体平台大写别名到标准名称的完整查询表。
    #[must_use]
    pub fn lookup_map() -> &'static HashMap<String, String> {
        &LOOKUP_CACHE
    }

    /// 根据简称或全称获取标准流媒体平台名称（忽略大小写）。
    #[must_use]
    pub fn get_name(platform_code: &str) -> Option<&'static str> {
        LOOKUP_CACHE
            .get(&platform_code.to_uppercase())
            .map(String::as_str)
    }

    /// 判断给定字符串是否为已知的流媒体平台代码或名称。
    #[must_use]
    pub fn is_streaming_platform(name: &str) -> bool {
        LOOKUP_CACHE.contains_key(&name.to_uppercase())
    }
}

#[cfg(test)]
mod tests {
    use super::StreamingPlatforms;

    #[test]
    fn resolves_short_and_full_platform_names() {
        assert_eq!(StreamingPlatforms::get_name("nf"), Some("Netflix"));
        assert_eq!(StreamingPlatforms::get_name("AMZN"), Some("Amazon"));
        assert_eq!(StreamingPlatforms::get_name("IQ"), Some("IQ"));
        assert_eq!(StreamingPlatforms::get_name("hmax"), Some("Max"));
        assert!(StreamingPlatforms::is_streaming_platform("Apple TV+"));
        assert!(!StreamingPlatforms::is_streaming_platform(
            "UnknownPlatform"
        ));
    }
}
