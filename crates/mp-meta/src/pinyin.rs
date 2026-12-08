//! 汉语拼音音节判定与连续拼音分词检测。
//!
//! 收录标准 403 个汉语拼音音节（ISO 7098，不含声调，`nü`/`lü` 按 `nv`/`lv` 记法），
//! 通过动态规划判定纯 ASCII 词是否可完整拆分为标准拼音音节序列，
//! 用于辅助判断英文片名是否为中文片名的拼音形式，无需携带庞大的输入法词库。

/// 最长标准汉语拼音音节的字节长度（如 `zhuang`/`shuang`/`chuang`）。
const MAX_SYLLABLE_LEN: usize = 6;

/// 全部 403 个标准汉语拼音音节（小写、无声调，按字典序排列以便二分查找）。
const VALID_SYLLABLES: &[&str] = &[
    "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi",
    "bian", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao", "ce",
    "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong",
    "chou", "chu", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou", "cu",
    "cuan", "cui", "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de", "dei", "den", "deng",
    "di", "dian", "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui", "dun", "duo",
    "e", "ei", "en", "eng", "er", "fa", "fan", "fang", "fei", "fen", "feng", "fo", "fou", "fu",
    "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong", "gou", "gu", "gua",
    "guai", "guan", "guang", "gui", "gun", "guo", "ha", "hai", "han", "hang", "hao", "he", "hei",
    "hen", "heng", "hong", "hou", "hu", "hua", "huai", "huan", "huang", "hui", "hun", "huo", "ji",
    "jia", "jian", "jiang", "jiao", "jie", "jin", "jing", "jiong", "jiu", "ju", "juan", "jue",
    "jun", "ka", "kai", "kan", "kang", "kao", "ke", "ken", "keng", "kong", "kou", "ku", "kua",
    "kuai", "kuan", "kuang", "kui", "kun", "kuo", "la", "lai", "lan", "lang", "lao", "le", "lei",
    "leng", "li", "lia", "lian", "liang", "liao", "lie", "lin", "ling", "liu", "long", "lou", "lu",
    "luan", "lun", "luo", "lv", "lve", "ma", "mai", "man", "mang", "mao", "me", "mei", "men",
    "meng", "mi", "mian", "miao", "mie", "min", "ming", "miu", "mo", "mou", "mu", "na", "nai",
    "nan", "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian", "niang", "niao", "nie", "nin",
    "ning", "niu", "nong", "nou", "nu", "nuan", "nuo", "nv", "nve", "o", "ou", "pa", "pai", "pan",
    "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie", "pin", "ping", "po", "pou",
    "pu", "qi", "qia", "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan",
    "que", "qun", "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "ruan",
    "rui", "run", "ruo", "sa", "sai", "san", "sang", "sao", "se", "sen", "seng", "sha", "shai",
    "shan", "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu", "shua", "shuai",
    "shuan", "shuang", "shui", "shun", "shuo", "si", "song", "sou", "su", "suan", "sui", "sun",
    "suo", "ta", "tai", "tan", "tang", "tao", "te", "teng", "ti", "tian", "tiao", "tie", "ting",
    "tong", "tou", "tu", "tuan", "tui", "tun", "tuo", "wa", "wai", "wan", "wang", "wei", "wen",
    "weng", "wo", "wu", "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu",
    "xu", "xuan", "xue", "xun", "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yong",
    "you", "yu", "yuan", "yue", "yun", "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen",
    "zeng", "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhen", "zheng", "zhi", "zhong", "zhou",
    "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi", "zong", "zou", "zu",
    "zuan", "zui", "zun", "zuo",
];

/// 判断单个小写 ASCII 音节是否属于标准汉语拼音音节。
#[must_use]
pub fn is_valid_syllable(word: &str) -> bool {
    if word.is_empty() || word.len() > MAX_SYLLABLE_LEN || !word.is_ascii() {
        return false;
    }
    if word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        VALID_SYLLABLES.binary_search(&word).is_ok()
    } else {
        let lower = word.to_ascii_lowercase();
        VALID_SYLLABLES.binary_search(&lower.as_str()).is_ok()
    }
}

/// 判断纯 ASCII 字母词是否为单个标准音节，或可完全切分为连续拼音音节序列。
#[must_use]
pub fn is_ascii_pinyin_word(word: &str) -> bool {
    if word.is_empty() || !word.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    if is_valid_syllable(&lower) {
        return true;
    }
    let n = lower.len();
    let mut reachable = vec![false; n + 1];
    reachable[0] = true;
    for start in 0..n {
        if !reachable[start] {
            continue;
        }
        let max_end = (start + MAX_SYLLABLE_LEN).min(n);
        for end in (start + 1)..=max_end {
            if !reachable[end] && is_valid_syllable(&lower[start..end]) {
                reachable[end] = true;
            }
        }
    }
    reachable[n]
}

/// 判断空白分隔的英文名是否全部由拼音词构成。
#[must_use]
pub fn is_pinyin_like(name: &str) -> bool {
    let words = name
        .split_whitespace()
        .filter_map(|word| {
            let cleaned = word
                .trim_matches(|ch: char| !ch.is_ascii_alphabetic())
                .to_ascii_lowercase();
            (!cleaned.is_empty()).then_some(cleaned)
        })
        .collect::<Vec<_>>();
    !words.is_empty() && words.iter().all(|word| is_ascii_pinyin_word(word))
}

#[cfg(test)]
mod tests {
    use super::{VALID_SYLLABLES, is_ascii_pinyin_word, is_pinyin_like, is_valid_syllable};

    #[test]
    fn syllable_table_is_sorted_unique_and_403_items() {
        assert_eq!(VALID_SYLLABLES.len(), 403);
        for pair in VALID_SYLLABLES.windows(2) {
            assert!(pair[0] < pair[1], "unsorted or duplicate: {pair:?}");
        }
    }

    #[test]
    fn recognizes_single_and_continuous_pinyin() {
        assert!(is_valid_syllable("zhong"));
        assert!(is_valid_syllable("ZHONG"));
        assert!(is_ascii_pinyin_word("zhongguo"));
        assert!(is_pinyin_like("Chang An San Wan Li"));
        assert!(!is_pinyin_like("The Long Season"));
        assert!(!is_pinyin_like(""));
    }
}
