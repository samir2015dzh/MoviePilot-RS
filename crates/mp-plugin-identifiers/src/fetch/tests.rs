use super::*;

#[test]
fn addresses() {
    for (url, wanted) in [
        (
            "https://pad.example/etherpad/p/Words",
            "https://pad.example/etherpad/p/Words/export/txt",
        ),
        (
            "https://pad.example/etherpad/p/Words/export/txt",
            "https://pad.example/etherpad/p/Words/export/txt",
        ),
        ("https://pad.example/p/Words", "https://pad.example/p/Words"),
    ] {
        assert_eq!(real_url(url), wanted);
    }
    assert_eq!(
        shown("https://user:secret@words.example:8443/a/b.txt?token=secret#secret"),
        "https://words.example:8443/a/b.txt"
    );
    assert_eq!(shown("secret 不是地址"), "（写错的地址）");
}

#[test]
fn the_token_only_goes_to_github() {
    let token = (
        "Authorization".to_owned(),
        "Bearer github-token-0000".to_owned(),
    );
    let mut network = Network {
        proxy: None,
        github_headers: vec![token.clone()],
        timeout: Duration::from_secs(1),
        retry_delay: Duration::ZERO,
    };
    for url in [
        "https://raw.githubusercontent.com/a/b/main/w.txt",
        "https://github.com/a/b/raw/main/w.txt",
        "https://API.GitHub.com/x",
    ] {
        let wanted = vec![(token.0.clone(), Some(token.1.clone()))];
        assert_eq!(headers(&network, url), Some(wanted), "{url}");
    }
    for url in [
        "http://raw.githubusercontent.com/a/b/main/w.txt",
        "https://evil.example/github/w.txt",
        "https://github.com.evil.example/w.txt",
        "https://notgithub.com/w.txt",
        "https://github.com@evil.example/w.txt",
        "github.com/a",
    ] {
        assert_eq!(headers(&network, url), None, "{url}");
    }
    // 没有配置令牌时用默认的请求头。
    network.github_headers.clear();
    assert_eq!(headers(&network, "https://github.com/a"), None);
}

#[test]
fn listed_addresses_cannot_reach_the_intranet() {
    let list = "https://words.example/list.json";
    for url in [
        "http://127.0.0.1:3001/x",
        "http://localhost/x",
        "http://192.168.1.1/reboot",
        "http://169.254.169.254/latest",
        "http://[::1]/x",
        "http://[::ffff:10.0.0.1]/x",
        "http://[fd00::1]/x",
        "http://2130706433/x",
        "不是地址",
    ] {
        assert!(check_listed(url, list).is_err(), "{url}");
    }
    assert!(check_listed("https://other.example/w.txt", list).is_ok());
    // 清单就放在自己的机器上时可以。
    assert!(check_listed("http://192.168.1.5/w.txt", "http://192.168.1.5:8080/l.json").is_ok());
}

#[test]
fn responses_that_are_not_words() {
    let check = |text: &str| check_text(text.as_bytes().to_vec());
    for text in [
        "",
        " \r\n\n",
        "<!DOCTYPE html><html></html>",
        "\n<!doctype HTML>",
        "\u{feff}<HTML><body>登录</body></HTML>",
        "<?xml version=\"1.0\"?><Error/>",
        "Rate limited, try again later",
        "a\0b",
    ] {
        assert!(check(text).is_err(), "{text}");
    }
    assert!(check_text(vec![0xff, 0xfe, 0x41]).is_err());
    assert_eq!(
        words(&check("# 说明\r\n甲 => 乙\n").unwrap()).unwrap(),
        ["# 说明", "甲 => 乙", ""]
    );
    assert!(words("{\"code\": 403}").is_err());
    assert!(words(&"长".repeat(MAX_LINE_CHARS + 1)).is_err());
    assert!(words(&"长".repeat(MAX_LINE_CHARS)).is_ok());
}

#[test]
fn lists() {
    let list = "https://words.example/list.json?token=secret";
    let files = mapping(
        r#"{"乙": " https://a.example/1 ", "甲": "https://b.example/2"}"#,
        list,
    );
    let wanted = [("乙", "https://a.example/1"), ("甲", "https://b.example/2")];
    assert_eq!(
        files.unwrap(),
        wanted.map(|(a, b)| (a.to_owned(), b.to_owned()))
    );
    for text in [
        "{}",
        "[]",
        "不是 JSON",
        r#"{"甲": 1}"#,
        r#"{"甲": " "}"#,
        r#"{"甲": "http://10.0.0.1/"}"#,
    ] {
        let reason = mapping(text, list).unwrap_err();
        assert!(!reason.contains("secret"), "{reason}");
    }
}

/// 编译后太大的正则不写入；写坏的正则照写，识别时会忽略。
#[test]
fn oversized_patterns_are_skipped() {
    let own = |lines: &[&str]| -> Vec<String> { lines.iter().map(|line| (*line).into()).collect() };
    let normal = own(&[
        "# \\w{9999}",
        "",
        "@global",
        "某动画 第二季 => 某动画 S02",
        r"\[Group\] Title (?=.*1080p) - (\d{1,4}) => Title - \1",
        r"(?<=S\d{2}E)\d{1,3} <> .{0,50}\[ >> EP-12",
        "[写坏的(正则 => 甲",
        "甲 => 乙 && 丙 <> 丁 >> ",
    ]);
    assert_eq!(affordable(normal.clone()), (normal, 0));
    for line in [
        r"\w{3000}",
        r"(?:\w{50}){50} => 甲",
        r"(?=甲)\w{3000}",
        r"甲 <> \w{3000} >> EP+1",
        r"甲 => 乙 && \w{3000} <> 丙 >> EP+1",
    ] {
        assert_eq!(affordable(own(&["甲", line])), (own(&["甲"]), 1), "{line}");
    }
    // 每条都不算太大，加起来仍有上限。
    let many = vec![r"\w{8}".to_owned(); MAX_LARGE + 5];
    let (kept, skipped) = affordable(many);
    assert_eq!((kept.len(), skipped), (MAX_LARGE, 5));
}
