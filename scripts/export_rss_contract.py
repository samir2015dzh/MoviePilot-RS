#!/usr/bin/env python3
"""
从 Python 版导出 RSS 与种子缓存契约（工单 #69）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_rss_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/rss \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

所有报文、页面、站点、地址与凭据都是合成的，不访问网络。输出：

- ``feed.json``：订阅报文解析。每份报文同时记录 ``RssHelper`` 走上游 Rust 扩展的结果（``fast``，``null`` 为扩展放弃）、
  扩展不可用时的 lxml 容错结果（``lenient``，``null`` 为失败）与 ``is_rss_document``。含手写样例与按固定种子
  随机拼接的报文。
- ``link.json``：各站生成配方、过期文案识别、地址规范化与续期合并。
- ``flows.json``：真实仓储、真实 HTTP 适配器与真实索引器模块上的抓取、生成链接、``ensure_site_rss``（注入时钟）、
  ``TorrentsChain.rss`` 与 ``TorrentsChain.refresh``；站点 HTTP、资源包、浏览器与媒体识别换成替身。
- ``api.json``：用 ``TestClient`` 依次调用 ``/torrent/cache*`` 五个接口，缓存由刷新接口写入。

替身应答的写法同 ``export_site_access_contract.py``。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import random
import sys
import time
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_rss_contract.py"
SCRIPTS = Path(__file__).resolve().parent
TZ = "Asia/Shanghai"


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access_contract = _load("export_site_access_contract")
site_contract = access_contract.site_contract
transfer = site_contract.transfer
html, page_rows, site = access_contract.html, access_contract.rows, site_contract.site


def nexus(**overrides: Any) -> dict[str, Any]:
    """合成 NexusPHP 站点；副标题取自 `span.sub`。"""
    indexer = access_contract.nexus(**overrides)
    fields = indexer["torrents"]["fields"]
    fields["description"] = {"selector": "span.sub"}
    return indexer

# ---------------------------------------------------------------------------
# 订阅报文
# ---------------------------------------------------------------------------
DATES = [
    "Fri, 02 Jan 2026 03:04:05 +0800", "Fri, 2 Jan 2026 03:04:05 GMT", "Sat, 02 Jan 2026 03:04:05 GMT",
    "02 Jan 2026 03:04:05 (c) +0800", "Fri, 02 Jan 2026 03:04:05 +0800 (CST (x))",
    "Fri, 02 Jan 2026 03:04:05 PDT", "Fri, 02 Jan 2026 03:04:05 A", "Fri, 02 Jan 2026 03:04:05 J",
    "Fri, 02 Jan 2026 03:04:60 +0000", "Fri, 02 Jan 2026 03:04:05", "02 Jan 2026 03:04:05 +08:00",
    "2026-01-02T03:04:05Z", "2026-01-02t03:04:05.123z", "2026-01-02 03:04:05+08:00", "2026-01-02T03:04:05+0800",
    "2026-01-02T03:04:60Z", "2026-01-02T24:00:00Z", "2026-02-30T03:04:05Z", "2026-01-02 03:04:05", "2026-1-2 3:4:5",
    "2026-01-02 03:04", "2026/01/02 03:04:05", "2026/1/2 3:4", "2026-01-02", "2026/01/02", "2026-01-02 03:04:05 GMT",
    "2026-01-02 03:04 UTC", "2026-01-02 03:04:05  UTC", "2026-01-02 03:04:05UTC", " 2026-01-02 ", "0001-01-01T00:00:00Z",
    "0000-01-01", "+10000-01-01", "9999-12-31T23:59:59-01:00",
    "not a date", "", "2 Jan 2026 3:04:05 GMT", "Fri 02 Jan 2026 03:04:05 GMT",
    "FRI, 02 JAN 2026 03:04:05 gmt", "2026-01-02T03:04:05\u221208:00", "2026-01-02T03:04:05.Z",
]

# 容错解析的 dateutil 支持更多少见写法，Rust 不支持，只对拍快速解析。
FAST_ONLY_DATES = ["2 Jan 26 03:04 EST", "2 Jan 125 03:04:05 GMT", "0001-01-01T00:00:00+08:00", "-0001-01-01 00:00:00"]


def item(body: str) -> str:
    return f"<rss><channel><item>{body}</item></channel></rss>"


def feeds() -> list[str]:
    full = item("<title>A</title><link>https://x.test/d?id=1</link>%s")
    link = item("<title>A</title>%s")
    bodies = [
        "", " ", "plain", "<", "<rss", "<rss/>", "<rss></rss>", "\ufeff<rss/>", " \n<rss/>", "<feed/>", "<html/>", "<RSS/>",
        "<rdf:RDF xmlns:rdf='http://r.test/'/>", "<rdf:RDF/>", "<!-- c --><rss/>", "<!DOCTYPE rss><rss/>",
        "<?xml version='1.0'?><rss/>", "<?xml version='1.0' encoding='utf-8'?>\n<rss/>", "<?xml?><rss/>",
        "<!DOCTYPE rss [<!ENTITY a 'b'>]><rss/>", "x<rss/>", "<x/><rss/>", "<a:rss xmlns:a='u'/>",
        "<!DOCTYPE html><html><body>login</body></html>", "<?xml version='1.0' encoding='utf-8'?><?p q?><feed/>",
    ]
    links = [
        "<link>L</link>", "<link/>", "<link href='h'/>", "<link rel='self' href='h'/>", "<link rel='self' href='h'>t</link>",
        "<link rel='self'>t</link>", "<link rel='alternate' href='h'/>", "<link href='h'>t</link>", "<link href=''>t</link>",
        "<link href=' '/><link>t</link>", "<link rel='enclosure' href='e' length='5'/>",
        "<link rel='enclosure' href='e' length='5'/><link>t</link>", "<link rel='enclosure' length='5'/><link>t</link>",
        "<link rel='self' href='h'/><link>t</link>", "<link rel='edit' href='h' x/><link>t</link>",
        "<link rel='self' x href='h'/><link>t</link>", "<atom:link href='h'/>", "<atom:link rel='self' href='h'/><link>t</link>",
        "<enclosure url='e'/>", "<enclosure url=' e ' length=' 5 '/>", "<enclosure length='5'/><link>t</link>",
        "<enclosure length='5'/><enclosure url='e' length='x'/>", "<enclosure length='5'/><enclosure url='e'/>",
        "<enclosure url='a' length='1'/><enclosure url='b' length='2'/>", "<enclosure x:url='e'/><link>t</link>",
        "<enclosure URL='e' LENGTH='7'/>", "<enclosure url='e' length='+5'/>", "<enclosure url='e' length='-5'/>",
        "<enclosure url='e' length='5.5'/>", "<enclosure url='e' length='99999999999999999999'/>",
        "<enclosure url='e' length='\uff15'/>", "<enclosure url='e' length='\u00b2'/>", "<enclosure url='e' length=''/>",
        "<enclosure url='a&amp;b'/>", "<enclosure url='a&b'/>", "<enclosure url='a&nbsp;b'/>", "<enclosure url='a\n\tb'/>",
        "<enclosure url=e />", "<enclosure url='e' type=\"a>b\"/>", "<enclosure url='e'>t</enclosure>",
        "<link>https://x.test/?a=1&b=2</link>", "<link>https://x.test/?a=1&amp;b=2</link>",
        "<link><![CDATA[https://x.test/?a=1&b=2]]></link>", "<guid>g</guid>",
    ]
    fields = [
        "<description>d</description>", "<description> d </description>", "<description><![CDATA[<b>x</b>]]></description>",
        "<description></description><summary>s</summary>", "<summary>s</summary><description>d</description>",
        "<description>a&nbsp;b</description>", "<description>a&amp;b&lt;c</description>", "<description>a&#65;&#x42;b</description>",
        "<description>a&#0;b</description>", "<description>a&#xD800;b</description>", "<description>a<!-- c -->b</description>",
        "<description>a<b>x</b>c</description>", "<description>a\r\nb\rc</description>", "<description>a & b</description>",
        "<description>a &b; c</description>", "<description>]]></description>", "<description>a\x01b</description>",
        "<description>中文</description>", "<x:description>d</x:description>", "<x:description xmlns:x='u'>d</x:description>",
        "<dc:creator xmlns:dc='u'> n </dc:creator>", "<creator>n</creator>", "<dc:creator>n</dc:creator>", "<creator> </creator>",
        "<title>B</title>", "<title></title>", "<foo><title>q</title></foo>", "<foo a=b/>", "<foo>&nbsp;</foo>", "<foo>",
        "</foo>", "<description>d", "<description>d</descr>", "<description>a</b>c</description>", "<>x</>", "< a>", "<1/>",
        "<description><title>T</title></description>", "<item><title>N</title><link>n</link></item>",
    ]
    out = bodies + [link % value for value in links] + [full % value for value in fields]
    out += [full % f"<pubDate>{value}</pubDate>" for value in DATES]
    out += [full % value for value in (
        "<published>2026-01-02T03:04:05Z</published>", "<updated>2026-01-02T03:04:05Z</updated>",
        "<a:updated xmlns:a='u'>2026-01-02</a:updated><pubDate>2026-01-03</pubDate>", "<foo><pubDate>2026-01-02</pubDate></foo>",
    )]
    out += [
        "<rss><item><title> </title><title>B</title><link>1</link></item></rss>",
        "<rss><item><title></title><title>B</title><link>1</link></item></rss>",
        "<rss><item><title>A</title></item></rss>", "<rss><item><link>1</link></item></rss>",
        "<feed xmlns='http://www.w3.org/2005/Atom'><entry><title>A</title><link href='h'/></entry></feed>",
        "<rss><ITEM><TITLE>A</TITLE><LINK>1</LINK></ITEM></rss>",
        "<rss><item><title>A</title><link>1</link></item><item><title>B</title>",
        "<rss><item><title>A</title><link>1</link></item></rss>tail & x", "<rss><item><title>A</title><link>1</link></item></rss></x>",
        "<rss>&nbsp;<item><title>A</title><link>1</link></item></rss>", "<rss>&<item><title>A</title><link>1</link></item></rss>",
        "<rss>" + "<a>" * 300 + "<item><title>A</title><link>1</link></item>",
    ]
    return out


def random_feeds(count: int, seed: int) -> list[str]:
    """按固定种子拼接标签、文本与残缺片段，覆盖两种解析器的边角规则。"""
    rng = random.Random(seed)
    names = ["title", "link", "description", "summary", "pubDate", "published", "updated", "creator", "enclosure", "item",
             "entry", "foo", "dc:creator", "a:title", "atom:link", "Title", "ITEM", "a:b:title", "guid"]
    texts = ["T", "x y", " ", "\n", "&amp;", "&lt;", "&nbsp;", "&", "& ", "&a", "&#65;", "&#x4e2d;", "&#0;", "&#1;", "&#;", "&#xg;",
             "&#99999999;", "]]>", "]", "]]", "a]]>b", "\r\n", "\r", "\t", "中", "\u00a0", "\x01", "\x0b", "\u2028", "\ufffe", ">", "\"", "'",
             "2026-01-02", "Fri, 02 Jan 2026 03:04:05 GMT", "https://x.test/?a=1&amp;b=2", "https://x.test/?a=1&b=2", "abc", "0", "\x7f", ";"]
    raws = ["<![CDATA[c&d<e>]]>", "<![CDATA[]]>", "<![CDATA[x", "<![cdata[x]]>", "<!-- c -->", "<!---->", "<!-- a -- b -->", "<!--x", "<!-->",
            "<!--->", "<!--a--->", "<?pi x?>", "<?pi?>", "<?xml version='1.0'?>", "<??>", "<?>", "<? x?>", "<!x>", "<", "< ", "</", "</>", "</ >", "<>", "<1>", "<a", "<a ", "<a b",
            "<a b=", "<a b='", "<a/", "<a / >", "<a//>", "<a/b>", "<!DOCTYPE x>", "<:a>", "<a:>", "<a:b/>", "<é/>", "<中/>", "<a中>", "<a><b></a></b>", "<br>", "<a\n>", "<a\x01>", "<a.b-c/>", "</a:b>"]
    attrs = ["href='h'", "href=\"h&amp;i\"", "href='a&b'", "href='&nbsp;'", "href=h", "href", "href=''", "href=' '", "rel='self'", "rel='alternate'",
             "rel='enclosure'", "rel=''", "rel=' Enclosure '", "url='u'", "url=' u\n'", "url='&#65;'", "url='&#0;'", "url='&#1;'", "url='a<b'", "url='&lt;'", "URL='v'", "length='5'",
             "length='x'", "length=' 6 '", "x:url='u'", "xmlns='n'", "xmlns=''", "xmlns:dc='n'", "xmlns:a='n'", "xmlns:a=''", "xmlns:atom='n'", "a='1' a='2'", "a = '1'", "a='1'b='2'",
             "=", "/", "'", "a='>'", "a:b:c='1'", ":a='1'", "1='2'", "a='1\r\n2'", "href='中'", "url='\x01'", "xml:lang='x'", "xmlns:xml='n'", "a='1'/"]

    def attributes() -> str:
        return "".join(rng.choice([" ", " ", " ", "\n", ""]) + rng.choice(attrs) if rng.random() < 0.1 else " " + rng.choice(attrs)
                       for _ in range(rng.choice([0, 0, 0, 1, 1, 2, 3])))

    def node(depth: int, noise: float) -> str:
        roll = rng.random()
        if roll < 0.3 or depth > 4:
            return rng.choice(texts if rng.random() < noise * 3 else ["T", "x", " ", "&amp;", "中", "\n"])
        if roll < 0.3 + noise:
            return rng.choice(raws)
        name = rng.choice(names)
        attr = attributes() if name in {"link", "enclosure", "atom:link"} or rng.random() < noise * 2 else ""
        if rng.random() < 0.25:
            return f"<{name}{attr}/>"
        close = f"</{name}>" if rng.random() > noise / 2 else rng.choice(["", "</x>", f"</{name}", f"</{name} >", f"</{name} x>"])
        return f"<{name}{attr}>{''.join(node(depth + 1, noise) for _ in range(rng.choice([0, 1, 1, 2, 3])))}{close}"

    out = []
    for _ in range(count):
        noise = rng.choice([0, 0.02, 0.1, 0.25])
        head = rng.choice(["", "", "", "<?xml version='1.0' encoding='utf-8'?>", "<?xml version='1.0'?>\n", "<!-- x -->", "<!DOCTYPE rss>"])
        if rng.random() < noise:
            head += rng.choice(raws + texts + ["<!DOCTYPE rss SYSTEM 'a'>", "<!DOCTYPE rss PUBLIC 'a' 'b'>", "<!DOCTYPE rss [<!ENTITY a 'b'>]>",
                                               "<!DOCTYPE rss [<!-- ] --> <?p ]?> ]>", "<!DOCTYPE>", "<!DOCTYPE rss"])
        root = rng.choice(["rss", "rss", "rss xmlns:dc='n'", "feed", "feed xmlns='http://www.w3.org/2005/Atom'", "a:rss", "rss xmlns:a='n' xmlns:atom='m'"])
        items = []
        for _ in range(rng.choice([1, 1, 2, 3])):
            inner = [node(1, noise) for _ in range(rng.choice([2, 4, 6]))]
            if rng.random() < 0.7:
                inner.insert(rng.randrange(len(inner) + 1), "<title>N</title>")
            if rng.random() < 0.7:
                inner.insert(rng.randrange(len(inner) + 1), rng.choice(["<link>L</link>", "<enclosure url='E' length='9'/>"]))
            tag = rng.choice(["item", "item", "entry"])
            items.append(f"<{tag}>{''.join(inner)}</{tag}>")
        out.append(f"{head}<{root}>{''.join(items)}</{root.split()[0]}>{rng.choice(['', '', chr(10), 'x', '</x>'] if noise else [''])}")
    return out


def child_feed(payload: dict[str, Any]) -> dict[str, Any]:
    sys.path.insert(0, payload["python_repo"])
    from datetime import datetime
    from types import SimpleNamespace
    from unittest.mock import patch

    import moviepilot_rust
    from app.application import rss
    from app.domain import site as rules

    config = SimpleNamespace(proxy=None, encoding_detection_performance_mode=False, encoding_detection_min_confidence=0.8)

    def render(items: Any) -> Any:
        if not isinstance(items, list):
            return None
        return [{**entry, "pubdate": entry["pubdate"].strftime("%Y-%m-%d %H:%M:%S") if isinstance(entry["pubdate"], datetime)
                 else None} for entry in items]

    def fast(xml: str) -> Any:
        try:
            return render(moviepilot_rust.parse_rss_items_fast(xml, 1001))
        except Exception:  # noqa: BLE001
            return None

    def lenient(xml: str) -> Any:
        response = SimpleNamespace(status_code=200, content=xml.encode(), text=xml, reason="OK")
        http = SimpleNamespace(get=lambda **_: response, decode_xml=lambda *_, **__: xml)
        rss.configure_rss_ports(http=http, browser=SimpleNamespace(), parser=SimpleNamespace(parse=lambda *_: None))
        return render(rss.RssHelper().parse("https://x.test/rss"))

    rss.configure_rss_site_port(SimpleNamespace(is_site_rss_expired=lambda _: False))
    cases = []
    with patch.object(rss, "get_chain_runtime_config_snapshot", lambda: config), \
            patch.object(rules, "is_rss_document", lambda _: True):
        for xml in payload.get("feeds") or feeds() + random_feeds(payload.get("random", 1200), payload.get("seed", 69)):
            cases.append({"xml": xml, "fast": fast(xml), "lenient": lenient(xml)})
        for value in FAST_ONLY_DATES:
            xml = item(f"<title>A</title><link>L</link><pubDate>{value}</pubDate>")
            cases.append({"xml": xml, "fast": fast(xml)})
    for case in cases:
        case["document"] = rules.is_rss_document(case["xml"])
    return {"timezone": TZ, "cases": cases}


# ---------------------------------------------------------------------------
# 链接规则
# ---------------------------------------------------------------------------
RECIPE_URLS = [
    *(f"https://{host}/" for host in (
        "star-space.net", "hares.top", "et8.org", "pttime.org", "ourbits.club", "totheglory.im", "monikadesign.uk",
        "zhuque.in", "hdwing.org", "audiences.me", "shadowflow.org", "hddolby.com", "hdhome.org", "pthome.net",
        "ptsbao.club", "leaves.red", "hdtime.org", "m-team.io", "u2.dmhy.org")),
    "https://www.et8.org/", "https://ET8.ORG:8443/sub/", "https://notet8.org/", "https://et8.org.evil.test/",
    "https://pt.example.org/", "https://pt.example.org", "https://pt.example.org/a/b", "https://u:p@www.leaves.red/",
    "https://dmhy.org/", "pt.example.org", "", "https://[bad/",
]
NOTICE = "RSS 链接已过期, 您需要获得一个新的!"
ENGLISH = "RSS Link has expired, You need to get a new one!"
EXPIRED_TEXTS = [
    NOTICE, ENGLISH, "RSS Link has expired, You need to get new!", "", " ", "expired", NOTICE + "x", "x" + NOTICE,
    "rss 链接已过期，您需要获得一个新的！", " RSS  链接已过期 , 您需要获得一个新的 ! ", "RSS\n链接已过期,\t您需要获得一个新的!",
    "RSS&nbsp;链接已过期&#44;您需要获得一个新的&#x21;", "RSS&nbsp链接已过期&comma;您需要获得一个新的&excl;",
    "RSS 链接已过期&#65292;您需要获得一个新的", "RSS LINK HAS EXPIRED,YOU NEED TO GET NEW!", "RSS Link has expired You need to get new!",
    f"<html><body>{NOTICE}</body></html>", f"<p>{NOTICE}</p>", f"<html><head><title>x</title></head><body><b>{ENGLISH}</b></body></html>",
    "<html><body>RSS 链接已过期,<br>您需要获得一个新的!</body></html>", f"<body><script>var a=1;</script>{NOTICE}<style>p{{}}</style></body>",
    f"<body>{NOTICE}<p>请登录</p></body>", f"<rss><channel><title>{NOTICE}</title></channel></rss>",
    f"<?xml version='1.0'?><error>{NOTICE}</error>", f"<!-- c -->{NOTICE}", "<", "<>", "<!---->", f"<body>{NOTICE}</body><body>x</body>",
    "<body>RSS &amp;nbsp;链接已过期,您需要获得一个新的!</body>", "<div>RSS <span>链接已过期，</span>您需要获得一个新的！</div>",
]
BASE_PAGE = "https://pt.example.org/getrss.php"
LINKS = [
    None, "", "  ", "#", " #rss", "torrentrss.php?passkey=k", " torrentrss.php?passkey=k ", "/rss?x=1", "//cdn.test/rss", "?a=1",
    "https://x.test/rss.xml", "HTTPS://X.Test/Feed", "https://x.test/list", "https://x.test/list?passkey=", "https://x.test/list?PassKey=k",
    "https://x.test/list?uid=1", "https://x.test/list?q=rss", "javascript:void(0)", "mailto:a@b.test", "magnet:?xt=1", "ftp://x.test/rss",
    "https://u:p@x.test/rss", "https://u@x.test/rss", "https://@x.test/rss", "https://[bad/rss", "https://x.test:99999/rss",
    "https://x.test/a b/rss", "https:///rss", "http:rss", "\nhttps://x.test/rss\n", "https://x.test/rss#frag", "RSS 地址",
    "https://x.test/%72ss", "https://x.test/list?par=x&y", "https://x.test/list?key", "/usercp.php",
]
OLD = "https://pt.example.org/torrentrss.php?rows=10&cat401=1&passkey=old&search=%E7%94%B5%E5%BD%B1+x&exp=30"
RENEWALS = [
    (None, "https://x.test/rss?passkey=n"), ("", "https://x.test/rss?passkey=n"), ("bad", "https://x.test/rss?passkey=n"),
    (OLD, "https://pt.example.org/torrentrss.php?rows=50&passkey=new"), (OLD, "https://new.example.org/v2/rss?passkey=new&exp=180&t=5"),
    (OLD, "https://pt.example.org/torrentrss.php?rows=50&PASSKEY=new&linktype=dl"), (OLD, "https://pt.example.org/rss/TICKET"),
    ("https://a.test/rss?uid=1&t=1&t=2&a=&b", "https://a.test/rss?uid=2&a=9&c=&T=3#f"),
    ("https://a.test/rss?a=1&a=2", "https://a.test/rss?a=3&b=%2B%20~*&b=4"), ("https://a.test/rss?A=1", "https://a.test/rss?a=3"),
    ("https://a.test/rss?par=old&keep=/x:y", "http://a.test:8080/rss?par=new;z"), ("https://a.test/rss", "https://a.test/rss"),
    ("https://a.test/rss?x=1", "https://a.test"), ("https://a.test/rss?&&x=1&=2", "https://a.test/rss?=3&x"),
    ("https://a.test/rss?k=%FF%zz", "https://a.test/rss?token=n"),
]


def child_link(payload_: dict[str, Any]) -> dict[str, Any]:
    access_contract._setup(payload_["python_repo"])  # noqa: SLF001
    from app.domain import site as rules  # noqa: PLC0415
    from app.modules.indexer import rss as module  # noqa: PLC0415

    def attempt(fn: Any, *args: Any, **kwargs: Any) -> Any:
        try:
            return fn(*args, **kwargs)
        except ValueError:
            return {"error": True}

    def recipe(url: str) -> Any:
        found = attempt(module.get_rss_recipe, url)
        if isinstance(found, dict):
            return found
        return {"url": found.url, "xpath": found.xpath, "params": [[k, v] for k, v in found.params.items()],
                "render": found.render, "get": found.method == "get"}

    return {
        "recipes": [{"url": url, "result": recipe(url)} for url in RECIPE_URLS],
        "expired": [{"text": text, "result": attempt(module.is_rss_expired, text)} for text in EXPIRED_TEXTS],
        "links": [{"value": value, "broad": broad, "base": BASE_PAGE,
                   "result": attempt(rules.normalize_rss_link, value, BASE_PAGE, broad=broad)}
                  for value in LINKS for broad in (False, True)],
        "renewals": [{"previous": old, "generated": new, "result": attempt(rules.renew_rss_link, old, new)}
                     for old, new in RENEWALS],
    }


# ---------------------------------------------------------------------------
# 抓取、续期与刷新
# ---------------------------------------------------------------------------
XML_HEADERS = {"content-type": "application/rss+xml; charset=utf-8"}
RSS_URL = "https://pt.example.org/torrentrss.php?rows=10&passkey=FAKEOLD"
FRESH = "https://pt.example.org/torrentrss.php?rows=50&passkey=FAKENEW"
BASE = access_contract.BASE


def xml(body: str, status: int = 200, headers: dict[str, str] | None = None) -> dict[str, Any]:
    return {"status": status, "headers": headers or XML_HEADERS, "body": body}


def entry(tid: int, title: str, day: int = 1) -> str:
    return (f"<item><title>{title}</title><link>{BASE}details.php?id={tid}</link>"
            f"<enclosure url='{BASE}download.php?id={tid}&amp;passkey=k' length='{tid * 1000}'/>"
            f"<pubDate>Thu, {day:02d} Jan 2026 08:00:00 +0800</pubDate></item>")


def feed(*entries: str) -> str:
    return f"<?xml version='1.0' encoding='utf-8'?><rss version='2.0'><channel><title>T</title>{''.join(entries)}</channel></rss>"


def links(*hrefs: str, cls: str = "faqlink") -> str:
    return "<html><body>" + "".join(f'<a class="{cls}" href="{h}">rss</a>' for h in hrefs) + "</body></html>"


TWO = feed(entry(1, "Movie.One.2026.1080p", 1), entry(2, "Show.S01E02.2160p", 2))
PAGE = links(FRESH.replace("&", "&amp;"))
LOGIN = "<html><head><title>登录</title></head><body><form>login</form></body></html>"


def fetch_scenarios() -> list[dict[str, Any]]:
    def case(name: str, reply: dict[str, Any], url: str = RSS_URL, **options: Any) -> dict[str, Any]:
        return {"kind": "fetch", "name": name, "url": url, "options": options, "replies": [reply]}

    ok = xml(TWO)
    return [
        case("ok", ok), case("options", ok, proxy=True, timeout=12, ua="UA/7"), case("empty_channel", xml(feed())),
        case("bad_url", ok, url="ftp://x.test/rss"), case("padded_url", ok, url=f"  {RSS_URL} "), case("no_url", ok, url=""),
        case("no_response", {"fail": True}), case("invalid", {"invalid": True}), case("not_found", xml("x", 404)),
        case("server_error_rss", xml(feed(), 500)), case("expired", xml(NOTICE)), case("expired_403", xml(NOTICE, 403)),
        case("expired_html", html(f"<html><body>{ENGLISH}</body></html>")),
        case("expired_plain_error", xml("您需要获得一个新的!", 403)), case("login_page", html(LOGIN)), case("empty", xml("")),
        case("blank", xml(" \n ")), case("no_title", xml(feed("<item><link>x</link></item>"))),
        case("broken", xml(TWO.replace("</channel>", "<b>&nbsp;</channel>"))), case("json", xml('{"error": "rss"}')),
        case("gbk", {"status": 200, "headers": {"content-type": "text/xml; charset=gbk"}, "body_hex": feed(
            entry(3, "流浪地球第二部 国语中字 高清蓝光原盘")).replace("utf-8", "gbk").encode("gbk").hex()}),
        case("bom", {"status": 200, "headers": {"content-type": "text/xml"}, "body_hex": ("\ufeff" + feed(
            entry(3, "流浪地球第二部 国语中字"))).encode().hex()}),
    ]


def link_scenarios() -> list[dict[str, Any]]:
    def case(name: str, page: dict[str, Any], url: str = BASE, **args: Any) -> dict[str, Any]:
        return {"kind": "link", "name": name, "url": url, "cookie": "uid=1; pass=FAKE", "render": False, "options": {},
                "replies": [page], **args}

    table = "<table><tbody><tr><td><table><tbody><tr><td>{}</td></tr></tbody></table></td></tr></tbody></table>"
    outer = '<html><body><div id="outer">' + table + "</div></body></html>"
    layui = '<div id="layui-layer100001"><div>t</div><div><div><p>1</p><p>2</p><p>3</p><p>4 <a href="/torrentrss.php?passkey=h">x</a></p></div></div></div>'
    return [
        case("generic", html(PAGE)), case("generic_last_valid", html(links("/a?passkey=1", "/b?passkey=2", "#", "javascript:x"))),
        case("options", html(PAGE), options={"proxy": True, "timeout": 40, "ua": "UA/7"}), case("no_link", html(LOGIN)),
        case("empty_page", html("")), case("only_anchor", html(links("#"))), case("status_403", html("x", 403)),
        case("no_response", {"fail": True}), case("invalid", {"invalid": True}),
        case("no_response_credentials", {"fail": True}, url="https://pt.example.org/?passkey=FAKEKEY"),
        case("star_space", html('<a href="rss.php?id=1">a</a><a href="rss.php?key=abc">b</a>'), url="https://star-space.net/",
             options={"ua": "UA/7", "timeout": 8}),
        case("hares", html(layui), url="https://hares.top/"),
        case("et8", html(outer.format('<a href="/x">1</a><a href="torrentrss.php?passkey=e">2</a>')), url="https://et8.org/"),
        case("pttime", html(outer.format("1<br>2<br>3<br>4<br>https://www.pttime.org/torrentrss.php?passkey=p<br>6")),
             url="https://www.pttime.org/"),
        case("ourbits", html(links("https://ourbits.club/torrentrss.php?passkey=o", cls="gen_rsslink")), url="https://ourbits.club/"),
        case("ttg", html("<textarea>https://totheglory.im/putrss.php?par=dnZ2&amp;ssl=yes</textarea>"), url="https://totheglory.im/"),
        case("monika", html(links("/rss/12.abc", "/users/a", "/feedback")), url="https://monikadesign.uk/"),
        case("audiences", html(PAGE), url="https://audiences.me/"), case("mteam", html(PAGE), url="https://kp.m-team.io/"),
        case("zhuque", html("unused"), url="https://zhuque.in/", rendered=links("/user/rss", "/rss?token=z"), options={"ua": "UA/7"}),
        case("zhuque_none", html("unused"), url="https://zhuque.in/", rendered=None),
        case("render_flag", html("unused"), render=True, rendered=PAGE, options={"proxy": True, "timeout": 9, "ua": "UA/7"}),
    ]


def ensure_scenarios() -> list[dict[str, Any]]:
    def case(name: str, steps: list[dict[str, Any]], **cols: Any) -> dict[str, Any]:
        row = {"cookie": "uid=1; pass=FAKE", "ua": "UA/1", **cols}
        return {"kind": "ensure", "name": name, "steps": steps,
                "seed": site_contract._rows_sql("site", [site(1, "站点甲", "example.org", BASE, **row)])}  # noqa: SLF001

    def step(*replies: dict[str, Any], expired: str | None = None, **extra: Any) -> dict[str, Any]:
        return {"replies": list(replies), "expired": expired, **extra}

    good = (html(PAGE), xml(TWO))
    failed = html(LOGIN)
    renamed = "UPDATE site SET cookie = 'uid=2; pass=FAKE' WHERE id = 1"
    return [
        case("fill_empty", [step(*good), step(*good)]), case("fill_blank", [step(*good)], rss="  "),
        case("keep_valid", [step(*good)], rss=RSS_URL), case("keep_other", [step(*good, expired=FRESH)], rss=RSS_URL),
        case("renew_keeps_filters", [step(*good, expired=RSS_URL)], rss=RSS_URL),
        case("still_expired", [step(html(links(RSS_URL.replace("&", "&amp;"))), expired=RSS_URL)], rss=RSS_URL),
        case("invalid_manual", [step(*good)], rss="not a url"), case("invalid_expired", [step(*good, expired=RSS_URL)], rss="x"),
        case("missing_site", [step(*good, domain="missing.test")]), case("inactive", [step(*good)], is_active=False),
        case("public", [step(*good)], public=1), case("inactive_valid", [step(*good)], is_active=False, rss=RSS_URL),
        case("no_cookie", [step(*good)], cookie=None), case("blank_cookie", [step(*good)], cookie=""),
        case("verify_failed", [step(html(PAGE), xml("x", 500))]), case("verify_expired", [step(html(PAGE), xml(NOTICE))]),
        case("verify_empty", [step(html(PAGE), xml(feed()))]), case("site_options", [step(*good)], proxy=1, timeout=40, ua=None),
        case("no_timeout", [step(*good)], timeout=None), case("render", [step(xml(TWO), rendered=PAGE)], render=1, timeout=None),
        case("message_masks_cookie", [step({"invalid": True})]),
        case("backoff", [step(failed), step(*good), step(*good, advance=299), step(failed, advance=1), step(*good, advance=599),
                         step(failed, advance=1), step(failed, advance=1200), step(failed, advance=2400), step(*good, advance=3599),
                         step(failed, advance=1), step(*good, advance=3600), step(*good)]),
        case("new_cookie_new_budget", [step(failed), step(*good), step(*good, sql=renamed)]),
        case("notify_daily", [step(failed, expired=RSS_URL), step(failed, expired=RSS_URL, advance=300),
                              step(failed, expired=RSS_URL, advance=86100), step(failed, expired=RSS_URL, advance=86400)], rss=RSS_URL),
        case("success_resets", [step(failed), step(*good, advance=300),
                                step(failed, sql="UPDATE site SET rss = NULL WHERE id = 1"), step(failed), step(failed, advance=300)]),
    ]


def rss_scenarios() -> list[dict[str, Any]]:
    def case(name: str, *replies: dict[str, Any], indexer: dict[str, Any] | None = None, missing: bool = False, **cols: Any) -> dict[str, Any]:
        row = {"cookie": "uid=1; pass=FAKE", "ua": "UA/1", "rss": RSS_URL, **cols}
        config = nexus(**{"url": BASE, "cookie": row["cookie"], "ua": row["ua"], "rss": row["rss"], **(indexer or {})})
        return {"kind": "rss", "name": name, "replies": list(replies), "indexers": {} if missing else {"example.org": config},
                "seed": site_contract._rows_sql("site", [site(1, "站点甲", "example.org", BASE, **row)])}  # noqa: SLF001

    renewed = [xml(NOTICE), html(PAGE), xml(TWO)]
    return [
        case("ok", xml(TWO)), case("missing", missing=True), case("options", xml(TWO), indexer={"proxy": 1, "timeout": 9, "ua": None}),
        case("text_fields", xml(TWO), indexer={"pri": "7", "timeout": "21", "media_type": "movie", "downloader": None}),
        case("tv_site", xml(TWO), indexer={"media_type": " TV ", "pri": None, "timeout": 0}),
        case("music_site", xml(TWO), indexer={"media_type": "music"}), case("odd_media_type", xml(TWO), indexer={"media_type": 5}),
        case("failed", xml("x", 500)), case("empty", xml(feed())), case("no_titles", xml(feed("<item><title/><link>a</link></item>"))),
        case("invalid", xml(TWO), rss="bad"), case("fill", html(PAGE), xml(TWO), rss=None), case("fill_blank", html(PAGE), xml(TWO), rss=" "),
        case("fill_failed", html(LOGIN), rss=None), case("fill_concurrent", xml(TWO), indexer={"rss": None}),
        case("fill_concurrent_failed", xml("x", 500), indexer={"rss": None}),
        case("renew", *renewed), case("renew_failed", xml(NOTICE), html(LOGIN)), case("renew_changed", xml(NOTICE), xml(TWO), indexer={"rss": FRESH}),
        case("renew_incomplete", xml(NOTICE), html(PAGE), xml(TWO), indexer={"cookie": None}),
        case("renew_inactive", *renewed, is_active=False),
    ]


MEDIA = {
    "Movie One": {"type": "电影", "media_source": "themoviedb", "media_id": "101", "title": "电影一", "year": "2026",
                  "poster_path": "https://img.test/t/p/original/p1.jpg", "backdrop_path": "https://img.test/t/p/original/b1.jpg",
                  "genres": [{"id": 1, "name": "剧情"}], "actors": [{"name": "甲"}], "overview": "简介"},
    "Show": {"type": "电视剧", "media_source": "douban", "media_id": "202", "title": "剧集", "year": "2025",
             "seasons": {"1": [1, 2]}, "names": ["Show"]},
    "Partial": {"type": "电影", "title": "无身份", "year": "2024"},
    "themoviedb:303": {"type": "电影", "media_source": "themoviedb", "media_id": "303", "title": "指定电影", "year": "1999"},
}


def results(*specs: tuple[int, str], subtitle: str = "", **options: Any) -> dict[str, Any]:
    if subtitle:
        subtitle = f'<span class="sub">{subtitle}</span>'
    return html(page_rows(*specs, subtitle=subtitle, **options))


def second_site(**overrides: Any) -> dict[str, Any]:
    """与主站结构相同、域名不同的合成站。"""
    text = json.dumps(nexus(id=2, name="第二站", **overrides), ensure_ascii=False)
    return json.loads(text.replace("pt.example.org", "pt.second.test").replace('"example.org"', '"second.test"'))


def refresh_scenarios() -> list[dict[str, Any]]:
    def case(name: str, *steps: dict[str, Any], indexers: list[dict[str, Any]] | None = None, **extra: Any) -> dict[str, Any]:
        found = indexers if indexers is not None else [nexus()]
        return {"kind": "refresh", "name": name, "steps": list(steps), "media": MEDIA, "indexer_list": found, "seed": [], **extra}

    def step(*replies: dict[str, Any], stype: str | None = "spider", sites: list[int] | None = None, **extra: Any) -> dict[str, Any]:
        return {"replies": list(replies), "stype": stype, "sites": sites, **extra}

    empty = results()
    first = results((11, "Movie.One.2026.1080p"), (12, "Show.S01E02.2160p"), (13, "Unknown.Thing.2026"), subtitle="副标题")
    both = [nexus(), second_site()]
    music = {**nexus(id=3, name="音乐站"), "category": {"music": [{"id": 1}]}}
    rss_site = [nexus(url=BASE, rss=RSS_URL)]
    return [
        case("spider", step(first, empty)), case("two_pages", step(first, results((14, "Movie.One.2026.720p")))),
        case("again_same", step(first, empty), step(results((11, "Movie.One.2026.1080p"), (15, "Show.S01E03"), subtitle="副标题"), empty)),
        case("title_changed", step(first, empty), step(results((11, "Movie.One.2026.2160p"), subtitle="副标题"), empty)),
        case("subtitle_changed", step(first, empty), step(results((12, "Show.S01E02.2160p"), subtitle="新副标题"), empty)),
        case("duplicate_in_page", step(results((11, "Movie.One.2026.1080p"), (11, "Movie.One.2026.REPACK")), empty)),
        case("partial_identity", step(results((16, "Partial.2024.1080p")), empty)),
        case("no_response", step({"fail": True})), case("forbidden", step(html("x", 403))),
        case("rate_limited", step(html("x", 429)), step(first)), case("second_page_failed", step(first, {"fail": True})),
        case("wing_deferred", step(html(access_contract.WING_PAGE), html("", 429)), step(first), indexers=[nexus(parser="HDWing")]),
        case("empty_site", step(empty)), case("keeps_on_failure", step(first, empty), step({"fail": True})),
        case("batch_limit", step(results(*((100 + n, f"Movie.One.2026.Part{n}") for n in range(4))), empty), batch=3, capacity=100),
        case("capacity", step(first, empty), step(results((21, "Show.S02E01"), (22, "Show.S02E02")), empty), batch=50, capacity=3),
        case("no_cache_site", step(first, empty), step(results((21, "Show.S02E01")), empty), step(empty), no_cache="other, example"),
        case("no_cache_other", step(first, empty), step(results((21, "Show.S02E01")), empty), no_cache=" ,other"),
        case("invalid_url", step(first, empty), step(empty, invalid=["https://pt.example.org/download.php?id=12"])),
        case("two_sites", step(first, empty, results((31, "Movie.One.2026.WEB")), empty), indexers=both),
        case("selected_sites", step(results((31, "Movie.One.2026.WEB")), empty, sites=[2]), step(sites=[9]), indexers=both),
        case("configured_sites", step(results((31, "Movie.One.2026.WEB")), empty), indexers=both, rss_sites=[2]),
        case("music_excluded", step(first, empty), indexers=[music, nexus()]), case("no_sites", step(), indexers=[]),
        case("missing_indexer", step(first), missing=True), case("unknown_identity", step(first, empty), media={}),
        case("rss", step(xml(TWO), stype="rss"), indexers=rss_site), case("rss_failed", step(xml("x", 500), stype="rss"), indexers=rss_site),
        case("rss_default_mode", step(xml(TWO), stype=None), indexers=rss_site, mode="rss"),
        case("rss_and_spider", step(xml(TWO), stype="rss"), step(first, empty), indexers=rss_site),
        case("rss_tv_category", step(xml(feed(entry(5, "Movie.One.2026.1080p"))), stype="rss"),
             indexers=[nexus(url=BASE, rss=RSS_URL, media_type="tv")]),
        case("rss_no_identity", step(xml(feed("<item><title>Show.S01E01</title><enclosure url='https://cdn.test/f/a'/></item>",
                                              "<item><title>Show.S01E02</title></item>")), stype="rss"),
             step(xml(feed("<item><title>Show.S01E01</title><enclosure url='https://cdn.test/f/b'/></item>")), stype="rss"), indexers=rss_site),
    ]


CLEARED = ("tmdb_info", "douban_info", "seasons", "genres", "season_info", "names", "actors", "directors", "production_companies",
           "production_countries", "spoken_languages", "networks", "next_episode_to_air", "episode_groups")


class RssRuntime:
    """在站点访问的装配上接入真实的 RSS 端口、文件缓存与种子链，媒体识别换成按名称查表。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        import tempfile  # noqa: PLC0415
        from types import SimpleNamespace  # noqa: PLC0415

        self.base = access_contract.Runtime(payload_)
        import app.application.rss as rss  # noqa: PLC0415
        from app.adapters.cache.backends import configure_platform_cache  # noqa: PLC0415
        from app.application.configuration import get_chain_runtime_config_snapshot  # noqa: PLC0415
        from app.application.torrent.download import TorrentHelper  # noqa: PLC0415
        from app.chain import torrents  # noqa: PLC0415
        from app.domain.context import MediaInfo  # noqa: PLC0415
        from app.modules.indexer import rss as module  # noqa: PLC0415
        from app.runtime.cache import AsyncFileCache, FileCache  # noqa: PLC0415
        from app.schemas.types import MediaType  # noqa: PLC0415
        from app.startup.composition import site as composition  # noqa: PLC0415

        configure_platform_cache()
        self.rss, self.invalid = rss, TorrentHelper
        sites, runtime, media_types = self.base.sites, self, {t.value: t for t in MediaType}
        browser = SimpleNamespace(render=lambda *, url, cookie, ua, proxies, timeout: sites.render(
            url=url, cookies=cookie, ua=ua, proxies=proxies, timeout=timeout))
        rss.configure_rss_ports(http=composition._RssHttpAdapter(), browser=browser, parser=composition._RssParserAdapter())  # noqa: SLF001
        rss.configure_rss_site_port(SimpleNamespace(get_site_rss_recipe=module.get_rss_recipe, is_site_rss_expired=module.is_rss_expired))
        self.root = Path(tempfile.mkdtemp(prefix="mp-rss-contract-"))
        self.config: dict[str, Any] = {}
        self.media: dict[str, Any] = {}
        self.rss_sites: Any = None

        def media_info(key: str) -> Any:
            fields = self.media.get(key)
            if fields is None:
                return None
            info = MediaInfo()
            info.from_dict(fields)
            info.type = media_types[fields["type"]]
            return info

        class MediaChain:
            def recognize_by_meta(self, meta: Any, **_: Any) -> Any:
                return media_info(meta.name)

            async def async_recognize_by_meta(self, meta: Any, **_: Any) -> Any:
                return media_info(meta.name)

            async def async_recognize_media(self, *, meta: Any, media_source: Any, media_id: str) -> Any:  # noqa: ARG002
                return media_info(f"{getattr(media_source, 'value', media_source)}:{media_id}")

        def config(_self: Any) -> Any:
            from dataclasses import replace  # noqa: PLC0415

            return replace(get_chain_runtime_config_snapshot(), **runtime.config)

        torrents.MediaChain = self.media_chain = MediaChain  # type: ignore[assignment, misc]
        torrents.get_configured_system_config = lambda: SimpleNamespace(  # type: ignore[assignment]
            get=lambda key: self.rss_sites if getattr(key, "value", key) == "RssSites" else None)
        self.messages: list[Any] = []
        self.chain = type("TorrentsChain", (self.base.torrents_chain,), {
            "filecache": FileCache(self.root), "async_filecache": AsyncFileCache(self.root), "runtime_config": property(config),
            "post_message": lambda _self, message, **_: self.messages.append(message.title)})
        torrents.TorrentsChain = self.chain  # type: ignore[misc]

    def reset(self, scenario: dict[str, Any]) -> None:
        self.base.reset(scenario)
        self.now = 1000.0
        self.rss._rss_link_recovery = self.rss._RssLinkRecovery(lambda: self.now)  # noqa: SLF001
        self.config = {"subscribe_mode": scenario.get("mode", "spider"), "no_cache_site_key": scenario.get("no_cache", ""),
                       "refresh_batch_size": scenario.get("batch", 50), "torrent_cache_size": scenario.get("capacity", 100)}
        self.media, self.rss_sites = scenario.get("media") or {}, scenario.get("rss_sites")
        indexers = scenario.get("indexer_list")
        if indexers is None:
            self.base.sites.indexers = scenario.get("indexers") or {}
        else:
            self.base.sites.indexer_list = indexers
            self.base.sites.indexers = {} if scenario.get("missing") else {
                domain: i for i in indexers for domain in ("example.org", "second.test") if domain in i["domain"]}
        self.chain().clear_torrents()
        self.invalid()._invalid_torrents.clear()  # noqa: SLF001

    def execute(self, statement: str) -> None:
        from sqlalchemy import text  # noqa: PLC0415

        with self.base.engine.begin() as conn:
            conn.execute(text(statement))

    def scalar(self, statement: str) -> list[Any]:
        from sqlalchemy import text  # noqa: PLC0415

        with self.base.engine.connect() as conn:
            return [row[0] for row in conn.execute(text(statement))]


def _items(items: Any) -> Any:
    return items if not isinstance(items, list) else [
        {**i, "pubdate": i["pubdate"].strftime("%Y-%m-%d %H:%M:%S") if i.get("pubdate") else None} for i in items]


def _context(context: Any) -> dict[str, Any]:
    meta, media = context.meta_info, context.media_info
    return {
        "torrent": access_contract._torrent(context.torrent_info),  # noqa: SLF001
        "meta": {"name": meta.name, "type": meta.type.value, "org_string": meta.org_string, "season_episode": meta.season_episode,
                 "resource_term": meta.resource_term},
        "media": {"type": media.type.value if media.type else None, **{k: getattr(media, k) for k in (
            "title", "year", "media_source", "media_id", "poster_path", "overview", *CLEARED)}},
        **{k: getattr(context, k) for k in ("media_recognize_fail_count", "resource_source", "match_source", "candidate_recognized",
                                            "media_info_is_target")}}


def child_flows(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = RssRuntime(payload_)
    http, sites = runtime.base.http, runtime.base.sites
    scenarios = []

    def fetched(value: Any) -> Any:
        return {None: "expired", False: "failed"}[value] if not isinstance(value, list) else _items(value)

    def ensure(step: dict[str, Any]) -> dict[str, Any]:
        runtime.now += step.get("advance", 0)
        if step.get("sql"):
            runtime.execute(step["sql"])
        http.replies, sites.rendered = list(step["replies"]), step.get("rendered")
        found = runtime.rss.ensure_site_rss(step.get("domain", "example.org"), runtime.base.repository, expired_url=step["expired"])
        return {"url": found.url, "items": _items(found.items), "message": found.message, "notify": found.notify}

    def refresh(step: dict[str, Any]) -> dict[str, Any]:
        http.replies = list(step["replies"])
        for url in step.get("invalid", []):
            runtime.invalid().add_invalid(url)
        events, facts = [], []
        found = runtime.chain().refresh(
            stype=step["stype"], sites=step["sites"], site_observer=facts.append,
            progress_callback=lambda **event: events.append([event["value"], event["text"], event["data"]]))
        for fact in facts:
            fact.pop("seconds")
            fact["retry_after"] = round(fact["retry_after"])
        cache = {kind: {domain: [c.torrent_info.title for c in contexts] for domain, contexts in runtime.chain().get_torrents(kind).items()}
                 for kind in ("spider", "rss")}
        return {"events": events, "facts": facts, "contexts": {d: [_context(c) for c in v] for d, v in found.items()}, "cache": cache}

    for scenario in [*fetch_scenarios(), *link_scenarios(), *ensure_scenarios(), *rss_scenarios(), *refresh_scenarios()]:
        runtime.reset(scenario)
        kind, options = scenario["kind"], scenario.get("options", {})
        if kind == "fetch":
            outcome: Any = fetched(runtime.rss.RssHelper().parse(scenario["url"], **options))
        elif kind == "link":
            outcome = list(runtime.rss.RssHelper().get_rss_link(url=scenario["url"], cookie=scenario["cookie"], render=scenario["render"],
                                                               **{"ua": "", **options}))
        elif kind == "ensure":
            outcome = [ensure(step) for step in scenario["steps"]]
        elif kind == "rss":
            outcome = [access_contract._torrent(t) for t in runtime.chain().rss("example.org")]  # noqa: SLF001
        else:
            outcome = [refresh(step) for step in scenario["steps"]]
        scenarios.append({**scenario, "result": outcome, "requests": http.requests, "renders": sites.renders,
                          "rss": runtime.scalar("SELECT rss FROM site ORDER BY id")})
    runtime.base.engine.dispose()
    return {"timezone": TZ, "scenarios": scenarios, "site_user_agent": access_contract.SITE_UA,
            "user_agent": runtime.base.settings.USER_AGENT, "proxy": access_contract.PROXY}


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
def api_scenarios() -> list[dict[str, Any]]:
    def req(method: str, path: str = "", user: str = "admin", **query: Any) -> dict[str, Any]:
        return {"method": method, "path": f"/torrent/cache{path}", "user": user, "query": {k: str(v) for k, v in query.items()}}

    long = "很长的副标题" * 60
    first = results((11, "Movie.One.2026.1080p"), (12, "Show.S01E02.2160p"), (13, "Unknown.Thing.2026"), subtitle="副标题")
    other = results((31, "Movie.One.2026.WEB-DL"), subtitle=long)
    filled = [first, results(), other, results()]
    refresh = req("POST", "/refresh")
    listing = [req("GET", **query) for query in (
        {}, {"page": 1, "count": 2}, {"page": 2, "count": 2}, {"count": 1}, {"page": 9, "count": 5}, {"title": "movie.ONE"},
        {"title": ""}, {"site": "第二站"}, {"site": "第二"}, {"site": "第二站", "title": "show"}, {"brief": "true"}, {"brief": "x"},
        {"page": 0}, {"page": "x"}, {"count": 0}, {"title": "movie", "page": 2, "count": 1})]
    movie, show, unknown = "{movie}", "{show}", "{unknown}"
    guarded = [req("GET"), req("DELETE"), refresh, req("DELETE", "/example.org/x"), req("POST", "/reidentify/example.org/x")]
    base = {"seed": [], "media": MEDIA, "indexer_list": [nexus(), second_site()], "replies": filled}
    reid = "/reidentify/example.org/"
    return [
        {"name": "guards", **base, "requests": [{**r, "user": user} for r in guarded for user in ("manager", "viewer")]},
        {"name": "empty", **base, "requests": [req("GET"), req("DELETE", "/example.org/x"), req("POST", reid + "x"), req("DELETE")]},
        {"name": "list", **base, "requests": [refresh, *listing]},
        {"name": "delete", **base, "requests": [
            refresh, req("DELETE", "/missing.test/" + movie), req("DELETE", "/example.org/nope"), req("DELETE", "/example.org/" + movie),
            req("GET"), req("DELETE", "/example.org/" + movie), req("DELETE"), req("GET")]},
        {"name": "reidentify", **base, "failures": True, "requests": [
            refresh, req("POST", "/reidentify/missing.test/" + movie), req("POST", reid + "nope"),
            req("POST", reid + movie, media_source="themoviedb"), req("POST", reid + movie, media_id="303"),
            req("POST", reid + movie, media_source="", media_id="303"), req("POST", reid + movie, media_source="bad", media_id="1"),
            req("POST", reid + unknown, media_source="themoviedb", media_id="404"), req("POST", reid + unknown),
            req("GET"), req("POST", reid + movie, media_source="themoviedb", media_id="303"), req("POST", reid + show), req("GET")]},
        {"name": "rss_mode", **base, "mode": "rss", "indexer_list": [nexus(url=BASE, rss=RSS_URL)], "replies": [xml(TWO)],
         "requests": [refresh, req("GET"), req("DELETE", "/example.org/{rss}"), req("GET")]},
        {"name": "refresh_failed", **base, "replies": [], "requests": [refresh, req("GET")]},
        {"name": "refresh_no_sites", **base, "indexer_list": [], "requests": [refresh, req("GET")]},
    ]


HASHES = {"{movie}": ("Movie.One.2026.1080p", "副标题"), "{show}": ("Show.S01E02.2160p", "副标题"),
          "{unknown}": ("Unknown.Thing.2026", "副标题"), "{rss}": ("Movie.One.2026.1080p", None)}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = RssRuntime(payload_)
    import hashlib  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import torrent as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.db.adapters.download import TransactionalDownloadFailureRepository  # noqa: PLC0415

    principals = access_contract.PRINCIPALS
    download_chain = type("DownloadChain", (runtime.base.download_chain,), {
        "download_failure_repository": TransactionalDownloadFailureRepository(lambda: None, lambda: runtime.base.afactory())})
    endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(**runtime.config)  # type: ignore[assignment]
    endpoint.TorrentsChain, endpoint.MediaChain, endpoint.DownloadChain = runtime.chain, runtime.media_chain, download_chain  # type: ignore[misc]

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = principals[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/torrent")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    client = TestClient(app, raise_server_exceptions=False)
    hashes = {key: hashlib.md5(f"{title}{description}".encode()).hexdigest() for key, (title, description) in HASHES.items()}  # noqa: S324
    fingerprints = "SELECT fingerprint FROM downloadfailure ORDER BY id"
    scenarios = []
    for scenario in api_scenarios():
        runtime.reset(scenario)
        runtime.execute("TRUNCATE downloadfailure RESTART IDENTITY")
        exchanges = []
        for request in scenario["requests"]:
            for key, value in hashes.items():
                request = {**request, "path": request["path"].replace(key, value)}  # noqa: PLW2901
            response = client.request(request["method"], "/api/v1" + request["path"], params=request["query"],
                                      headers={"x-contract-user": request["user"]})
            headers = {h: response.headers[h] for h in ("x-total-count", "x-result-count", "x-page", "x-page-size") if h in response.headers}
            exchange = {"request": request, "response": {"status": response.status_code, "headers": headers, "json": response.json()}}
            if scenario.get("failures") and not exchanges:
                # 刷新后按每个候选的指纹写入失败台账，重新识别只应删除目标资源的记录。
                contexts = runtime.chain().get_torrents()["example.org"]
                exchange["then"] = [f"INSERT INTO downloadfailure (fingerprint) VALUES ('{value}')" for value in dict.fromkeys(
                    download_chain._build_download_failure_fingerprint(c) for c in contexts) if value]  # noqa: SLF001
                for statement in exchange["then"]:
                    runtime.execute(statement)
            exchange["failures"] = runtime.scalar(fingerprints)
            exchanges.append(exchange)
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges})
    runtime.base.engine.dispose()
    return {"timezone": TZ, "principals": principals, "scenarios": scenarios, "site_user_agent": access_contract.SITE_UA,
            "user_agent": runtime.base.settings.USER_AGENT, "proxy": access_contract.PROXY}


CHILDREN = {"feed": child_feed, "link": child_link, "flows": child_flows, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t69")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        os.environ["TZ"] = TZ
        time.tzset()
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def write(mode: str, data: dict[str, Any], items: int) -> None:
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        output.mkdir(parents=True, exist_ok=True)
        (output / f"{mode}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        print(f"{mode}：{items} 项")

    for mode in ("feed", "link"):
        data = transfer._run_child(mode, python_repo)  # noqa: SLF001
        write(mode, data, sum(len(v) for v in data.values() if isinstance(v, list)))
    for mode in ("flows", "api"):
        data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env, m=mode: transfer._run_child(  # noqa: SLF001
            m, python_repo, {"db_url": url}, env))
        write(mode, data, sum(len(s.get("exchanges", s.get("steps", [0]))) for s in data["scenarios"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
