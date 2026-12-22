//! 图片代理的规则契约回放。
//!
//! `contracts/image/{units,formats}.json` 由 `scripts/export_image_contract.py` 在 Python 版上导出，逐条对拍；有意与
//! Python 不同的条目在各测试里逐一列出，列出却没有出现的也算失败。

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use common::{Lookup, Refused, config, contract, list, strings, text};
use mp_image::address::{Network, is_global, is_private};
use mp_image::format::identify;
use mp_image::notification::{build_wechat_image_url, verify_wechat_image_url};
use mp_image::sign::{sign_url, strip_signature, verify_signed_url};
use mp_image::url::{
    Target, github_mirror_url, matches_allowlist, matches_trusted_host, normalize_image_domain,
    redirect_target, thumbnail_url, trusted_hosts,
};
use mp_image::{ImageConfig, ImageProxy, ImageRequest};
use serde_json::Value;

/// 收集与 Python 不同的条目，最后与声明的差异比较。
#[derive(Default)]
struct Differences {
    seen: BTreeSet<String>,
    wrong: Vec<String>,
}

impl Differences {
    fn check(&mut self, declared: &[&str], key: &str, python: &Value, rust: &Value) {
        if python == rust {
            return;
        }
        if declared.contains(&key) {
            self.seen.insert(key.to_owned());
        } else {
            self.wrong
                .push(format!("{key:?}：Python {python} / Rust {rust}"));
        }
    }

    fn finish(self, declared: &[&str]) {
        assert!(
            self.wrong.is_empty(),
            "{} 项不一致：\n{}",
            self.wrong.len(),
            self.wrong.join("\n")
        );
        let declared: BTreeSet<String> = declared.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(self.seen, declared, "声明的差异没有全部出现");
    }
}

fn units() -> Value {
    contract("units")
}

#[test]
fn addresses_and_networks() {
    // Python 当作公网的内网形态：NAT64 内嵌内网地址、组播、站点本地、IPv4 兼容与转换地址、保留段、Azure 元数据。
    const STRICTER: &[&str] = &[
        "168.63.129.16",
        "224.0.0.1",
        "239.255.255.250",
        "4000::1",
        "64:ff9b::7f00:1",
        "64:ff9b::a9fe:a9fe",
        "64:ff9b::c0a8:105",
        "8000::1",
        "::127.0.0.1",
        "::a00:1",
        "::ffff:0:7f00:1",
        "fec0::1",
        "ff02::1",
        "ff0e::1",
    ];
    let units = units();
    let mut global = Differences::default();
    for case in list(&units["addresses"]) {
        let ip: IpAddr = text(&case["ip"]).parse().unwrap();
        global.check(
            STRICTER,
            text(&case["ip"]),
            &case["global"],
            &is_global(ip).into(),
        );
        // 只允许更严，不允许更宽。
        assert!(!is_global(ip) || case["global"] == true, "{ip}");
        assert_eq!(case["private"], is_private(ip), "{ip}");
    }
    global.finish(STRICTER);
    for case in list(&units["networks"]) {
        let network = Network::parse(text(&case["network"]));
        let contains = network.map(|network| {
            list(&units["addresses"])
                .iter()
                .map(|a| text(&a["ip"]))
                .filter(|ip| network.contains(ip.parse().unwrap()))
                .collect::<Vec<_>>()
        });
        assert_eq!(case["contains"], serde_json::json!(contains), "{case}");
    }
}

#[test]
fn allowlist_and_trusted_hosts() {
    // 主机部分的反斜杠与百分号、任何位置的控制字符一律拒绝。Python 只看域名是否匹配。
    const ALLOWED: &[&str] = &[
        "https://doubanio.com\n/a",
        "https://doub\nanio.com/a",
        "https://doubanio.com/a\tb",
        "https://doubanio.com/a\r\nHost: evil.example",
        "https://evil.example%00.doubanio.com/a",
        "https://evil.example%2f.doubanio.com/a",
        "https://evil.example\\.doubanio.com/a",
    ];
    const TRUSTED: &[&str] = &["http://u@emby.lan:8096/a"];
    let units = units();
    let mut differences = Differences::default();
    for case in list(&units["allowlist"]) {
        let url = text(&case["url"]);
        let host = Target::parse(url)
            .filter(|t| matches_allowlist(t, &strings(&case["allowed"])))
            .map(|t| t.hostname);
        differences.check(ALLOWED, url, &case["host"], &host.into());
    }
    differences.finish(ALLOWED);
    let mut differences = Differences::default();
    for case in list(&units["trusted"]) {
        let url = text(&case["url"]);
        let trusted =
            Target::parse(url).is_some_and(|t| matches_trusted_host(&t, &strings(&case["hosts"])));
        differences.check(TRUSTED, url, &case["result"], &trusted.into());
    }
    differences.finish(TRUSTED);
}

#[test]
fn configured_hosts() {
    let units = units();
    for case in list(&units["site_domains"]) {
        let domain = case["address"].as_str().and_then(normalize_image_domain);
        assert_eq!(case["result"], Value::from(domain), "{case}");
    }
    for case in list(&units["server_hosts"]) {
        let hosts = trusted_hosts(list(&case["configs"]).iter().map(Value::as_object));
        assert_eq!(strings(&case["result"]), hosts, "{case}");
    }
}

#[test]
fn signatures() {
    let units = units();
    let secret = text(&units["secret"]);
    for case in list(&units["sign"]) {
        let url = text(&case["url"]);
        let signed = sign_url(url, secret, text(&case["purpose"]));
        assert_eq!(case["result"], signed, "{case}");
        assert_eq!(case["stripped"], strip_signature(url).unwrap(), "{case}");
    }
    for case in list(&units["verify"]) {
        let verified = verify_signed_url(text(&case["url"]), secret, "image-proxy");
        // 签名含非 ASCII 字符时 Python 抛 TypeError（接口 500），这里按签名无效处理。
        let python = if case["result"]["error"].is_string() {
            &Value::Null
        } else {
            &case["result"]
        };
        assert_eq!(*python, Value::from(verified), "{case}");
    }
    assert_eq!(
        verify_signed_url("https://a.example/x.jpg", secret, "image-proxy"),
        None
    );
}

#[test]
fn rewritten_urls() {
    let units = units();
    let number = |v: &Value| v.as_u64().map(|n| u32::try_from(n).unwrap());
    for case in list(&units["thumbnail"]) {
        let url = thumbnail_url(
            text(&case["url"]),
            number(&case["max_width"]),
            number(&case["quality"]),
        );
        assert_eq!(case["result"], url, "{case}");
    }
    for case in list(&units["mirror"]) {
        let url = github_mirror_url(text(&case["url"]), text(&case["prefix"]));
        assert_eq!(case["result"], Value::from(url), "{case}");
    }
}

#[test]
fn redirect_targets() {
    // 无效端口：Python 留到发请求时才报错。换行在拼接时已按 Python 的规则去掉。
    const REFUSED: &[&str] = &["https://b.example:x/c"];
    // 签名片段不会发出，解析时去掉。
    let units = units();
    let mut differences = Differences::default();
    for case in list(&units["redirect"]) {
        let location = case["location"].as_str().unwrap_or_default();
        let target = redirect_target(text(&case["url"]), location).map(|t| t.text);
        let python = case["result"].as_str().map(|url| {
            url.split_once('#')
                .map_or(url, |(before, _)| before)
                .to_owned()
        });
        differences.check(REFUSED, location, &python.into(), &target.into());
    }
    differences.finish(REFUSED);
}

#[test]
fn notification_urls() {
    let units = units();
    let secret = text(&units["secret"]);
    for case in list(&units["wechat"]) {
        let url = build_wechat_image_url(
            text(&case["url"]),
            text(&case["app_domain"]),
            text(&case["api_prefix"]),
            secret,
        );
        assert_eq!(case["result"], url, "{case}");
    }
    for case in list(&units["wechat_verify"]) {
        let url = verify_wechat_image_url(text(&case["url"]), secret);
        assert_eq!(case["result"], Value::from(url), "{case}");
    }
}

/// 用固定的解析结果判断首跳与重定向，传输端口一律报错，只看有没有发出请求。
#[tokio::test]
async fn first_hop_and_redirect_decisions() {
    // NAT64 内嵌元数据地址，Python 当作公网。
    const STRICTER: &[&str] = &[
        "https://nat64.example/a.jpg [] first",
        "https://nat64.example/a.jpg [] redirect",
        "https://nat64.example/a.jpg [\"198.18.0.0/15\"] first",
        "https://nat64.example/a.jpg [\"198.18.0.0/15\"] redirect",
        "https://nat64.example/a.jpg [\"bad\"] first",
        "https://nat64.example/a.jpg [\"bad\"] redirect",
    ];
    // 允许名单之外的重定向目标与解析失败的签名地址另见 `security.rs`。
    let units = units();
    let mut differences = Differences::default();
    for case in list(&units["decisions"]) {
        let url = text(&case["url"]);
        let clean = url.split('#').next().unwrap();
        let settings = ImageConfig {
            allowed_domains: strings(&case["allowed"]),
            allowed_private_ranges: strings(&case["ranges"]),
            trusted_hosts: strings(&case["trusted"]),
            secret: text(&units["secret"]).to_owned(),
            ..config()
        };
        let key = |kind: &str| format!("{clean} {} {kind}", case["ranges"]);
        // 首跳。
        let transport = Refused::default();
        let proxy = proxy(&units["dns"], &transport);
        proxy
            .fetch(
                &settings,
                ImageRequest {
                    url,
                    ..ImageRequest::default()
                },
            )
            .await;
        let sent = transport.count() > 0;
        differences.check(STRICTER, &key("first"), &case["first"], &sent.into());
        // 重定向目标：首跳用受信主机跳过去。
        let transport = Refused::redirecting("http://start.lan/", url);
        let proxy = self::proxy(&units["dns"], &transport);
        let settings = ImageConfig {
            trusted_hosts: [strings(&case["trusted"]), vec!["start.lan".to_owned()]].concat(),
            ..settings
        };
        proxy
            .fetch(
                &settings,
                ImageRequest {
                    url: "http://start.lan/",
                    ..ImageRequest::default()
                },
            )
            .await;
        let sent = transport.count() > 1;
        differences.check(STRICTER, &key("redirect"), &case["redirect"], &sent.into());
    }
    differences.finish(STRICTER);
}

fn proxy(dns: &Value, transport: &Refused) -> ImageProxy {
    ImageProxy::with_ports(
        std::path::Path::new("/nonexistent"),
        std::sync::Arc::new(Lookup::new(dns).with("start.lan", "93.184.216.99")),
        std::sync::Arc::new(transport.clone()),
    )
}

/// 与 Pillow 判断不同的一类变体。
fn format_difference(
    name: &str,
    change: &Value,
    python: Option<&str>,
    rust: Option<&str>,
) -> &'static str {
    let at = change["at"].as_u64();
    match (name, python, rust) {
        ("mpo", Some("image/mpo"), Some("image/jpeg")) => "多图 JPEG 按 image/jpeg 返回",
        ("webp-animated", Some(_), None) if at.is_some_and(|at| at >= 48) => {
            "WebP 动画帧内部损坏，Pillow 到解码时才报错"
        }
        ("ico-png", Some(_), None) => "ICO 内的 PNG 像素数据或结尾损坏，Pillow 能解码出部分内容",
        ("avif", Some(_), None) => "AVIF 图像数据截断，或数据位置越界",
        ("avif" | "avif-animated", None, Some(_)) => "AVIF 编码参数、属性或动画轨损坏，这里不检查",
        ("ico-bmp", None, Some(_)) => "ICO 内位图的位深或压缩方式被改写，Pillow 解码时才报错",
        ("tiff" | "ppm" | "tga" | "pcx" | "jp2" | "sgi" | "xbm", Some(_), None) => "不支持的格式",
        _ => "",
    }
}

#[test]
fn formats_match_pillow() {
    let document = contract("formats");
    let mut wrong = Vec::new();
    let mut known: BTreeMap<&str, usize> = BTreeMap::new();
    for sample in list(&document["samples"]) {
        let name = text(&sample["name"]);
        let content = common::decode(&sample["content"]);
        let mut check = |content: &[u8], change: &Value, python: &Value| {
            for (i, verify) in [true, false].into_iter().enumerate() {
                let (python, rust) = (python[i].as_str(), identify(content, verify));
                if python == rust {
                    continue;
                }
                match format_difference(name, change, python, rust) {
                    "" => wrong.push(format!(
                        "{name} verify={verify} {change} Python {python:?} Rust {rust:?}"
                    )),
                    reason => *known.entry(reason).or_default() += 1,
                }
            }
        };
        check(&content, &Value::Null, &sample["result"]);
        for variant in list(&sample["variants"]) {
            let mut change = variant.clone();
            change.as_object_mut().unwrap().remove("result");
            check(
                &common::mutate(&content, variant),
                &change,
                &variant["result"],
            );
        }
    }
    assert!(
        wrong.is_empty(),
        "{} 项不一致：\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    let expected = BTreeMap::from([
        ("AVIF 图像数据截断，或数据位置越界", 40),
        ("AVIF 编码参数、属性或动画轨损坏，这里不检查", 112),
        (
            "ICO 内的 PNG 像素数据或结尾损坏，Pillow 能解码出部分内容",
            50,
        ),
        ("ICO 内位图的位深或压缩方式被改写，Pillow 解码时才报错", 4),
        ("WebP 动画帧内部损坏，Pillow 到解码时才报错", 82),
        ("不支持的格式", 14),
        ("多图 JPEG 按 image/jpeg 返回", 2),
    ]);
    assert_eq!(known, expected);
}
