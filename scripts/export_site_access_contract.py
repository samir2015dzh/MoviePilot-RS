#!/usr/bin/env python3
"""
从 Python 版导出索引器模块与站点访问契约（工单 #67）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_access_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/site_access \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

所有站点定义、页面、凭据与地址都是合成的，不含真实站点定义；站点 HTTP 换成按地址排队应答的替身
（``RequestUtils.request`` 与 ``AsyncRequestUtils.request``），记录每次请求的地址、参数、请求头、Cookie、代理、超时与正文，
不访问网络。输出：

- ``units.json``：页面登录与挑战判断、登录页地址、请求头值校验、种子身份、临时地址识别、旧配方换票响应、站点载荷加密
  （固定 IV）、纯音乐站点、关键词清洗、失败分类、单页容量、检查点恢复、日志地址与重定向凭据规则。
- ``flows.json``：在一次性 PostgreSQL 库上，用真实的 ``IndexerModule.async_search_torrents``、``SiteChain.test``、
  ``DownloadChain._resolve_indirect_download_url`` 与 ``_refresh_signed_torrent`` 执行场景，记录结果或异常、
  站点观察、请求与站点统计。每个场景使用新的站点额度。
- ``api.json``：用 ``TestClient`` 调用 ``GET /site/agent``、``/site/media/{media_type}``、``/site/test/{site_id}``、
  ``/site/resource/{site_id}``。

替身应答的写法：``{"status", "headers", "body"}``；``{"fail": true}`` 为无响应；``{"invalid": true}`` 为地址无效
（``ValueError``）。没有排队应答的请求返回 599。
"""

from __future__ import annotations

import argparse
import copy
import base64
import importlib.util
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_site_access_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


site_contract = _load("export_site_contract")
spider_contract = _load("export_indexer_spider_contract")
transfer = site_contract.transfer
site = site_contract.site
PRINCIPALS = site_contract.PRINCIPALS

PROXY = "http://proxy.test:3128"
SITE_UA = "Contract-Site-UA/1.0"
HTML = {"content-type": "text/html; charset=utf-8"}
JSON = {"content-type": "application/json"}
BASE = "https://pt.example.org/"
LOGGED_IN = '<html><head><title>首页</title></head><body><a href="logout.php">退出</a></body></html>'
LOGIN_PAGE = '<html><body><form><input type="password" name="p"></form><a href="logout.php">x</a></body></html>'
CHALLENGE = "<html><head><title>Just a moment...</title></head><body>checking</body></html>"


def html(body: str, status: int = 200) -> dict[str, Any]:
    return {"status": status, "headers": HTML, "body": body}


def reply(payload: Any, status: int = 200) -> dict[str, Any]:
    return {"status": status, "headers": JSON, "body": json.dumps(payload, ensure_ascii=False)}


def redirect(target: str | None, status: int = 302) -> dict[str, Any]:
    return {"status": status, "headers": {**HTML, **({"location": target} if target is not None else {})}, "body": ""}


# ---------------------------------------------------------------------------
# 样例
# ---------------------------------------------------------------------------
PAGES = [
    "", "plain", LOGGED_IN, LOGIN_PAGE, CHALLENGE,
    '<a data-url="/logout">退出</a>', '<a onclick="doLogout();logout()">退出</a>', '<a lay-on="logout">x</a>',
    '<a href="mybonus.php">魔力</a>', '<a href="usercp.php">面板</a>', '<form action="/logout" method="post"></form>',
    '<div class="user-info-side">u</div>', '<div class="user-info-side extra">u</div>', '<a id="myitem">me</a>',
    '<a href="login.php">登录</a>', '<noscript><a href="logout.php">退出</a></noscript>',
    '<a href="LOGOUT.php">大写</a>', '<input type="PASSWORD"><a href="logout.php">x</a>',
    "<title>  Just a   moment... </title>", "<title>DDoS-Guard</title>", "<title>Attention Required! | Cloudflare</title>",
    '<div id="cf-challenge-running"></div>', '<div class="ray_id">x</div>', '<div id="trk_jschal_js"></div>',
    '<div id="turnstile-wrapper"></div>', '<div class="lds-ring"></div>', '<span id="cf-spinner-please-wait"></span>',
    "<title>站点首页</title><p>Just a moment...</p>",
]
PAGE_URLS = [
    (BASE, ""), (BASE, None), (BASE, "/"), (BASE, "/index.php"), (BASE, "index.php?a=1"), (BASE, " user/me "),
    ("https://pt.example.org", "x"), ("https://pt.example.org/sub/", "/x"), (BASE, "https://other.example/x"),
    (BASE, "http://other.example/x"), (BASE, "//other.example/x"), (BASE, "?a=1"),
]
HEADER_VALUES = ["Mozilla/5.0", "", " x", "x ", "a\r\nb", "a\tb", "浏览器", "caf\u00e9", "a\x7fb", "\u0100"]
IDENTITIES = [
    {"site": 1, "torrent_id": "39", "enclosure": f"{BASE}download.php?id=40"},
    {"site": 1, "page_url": f"{BASE}details.php?id=39&hit=1"},
    {"site": 1, "page_url": f"{BASE}details.php?hit=1", "enclosure": f"{BASE}download.php?id=41&passkey=x"},
    {"site": 1, "enclosure": f"{BASE}download.php?tid=5"}, {"site": 1, "enclosure": f"{BASE}download/77"},
    {"site": 1, "info_hash": "ABCDEF0123456789ABCDEF0123456789ABCDEF01"},
    {"site": None, "site_name": "站点", "page_url": f"{BASE}details.php?id=3"},
    {"site": None, "page_url": f"{BASE}details.php?id=3"}, {"site": 1}, {},
    {"site": 2, "page_url": "https://kp.m-team.cc/detail/123456"}, {"site": 2, "page_url": "https://kp.m-team.cc/detail/x"},
    {"site": 3, "page_url": "https://totheglory.im/t/88123/"}, {"site": 3, "enclosure": "https://totheglory.im/dl/88123/1/x"},
    {"site": 4, "page_url": "https://colapt.net/torrents/991"},
    {"site": 5, "enclosure": "magnet:?xt=urn:btih:abc"}, {"site": 5, "enclosure": "[abc]https://api.example.org/dl"},
    {"site": 5, "page_url": "https://[bad/details.php?id=3"}, {"site": 6, "torrent_id": 0, "page_url": f"{BASE}t/5"},
]
EXPIRING = [
    None, "", f"{BASE}download.php?id=1", f"{BASE}download?sign=abc", f"{BASE}download?t=1&sign=abc",
    f"{BASE}download.php?id=1&passkey=x", f"{BASE}dl?token=abc", f"{BASE}dl?expires=1&signature=x", f"{BASE}dl?sign=",
    f"{BASE}dl?SIGN=abc", "https://[bad/?sign=x", "magnet:?xt=urn:btih:abc", "[abc]https://api.example.org/dl?sign=1",
    f"{BASE}dl?credential=x", f"{BASE}dl?tid=1&t=1&sign=x",
]
DOWNLOAD_RESPONSES = [
    ({}, 200, {"data": "https://x.example/a"}, "https://x.example/raw"),
    ({"result": "data"}, 200, {"data": "https://x.example/a"}, None),
    ({"result": "data.url"}, 200, {"data": {"url": "https://x.example/a"}}, None),
    ({"result": "data.url"}, 200, {"data": None}, None), ({"result": "data.url.x"}, 200, {"data": {"url": "s"}}, None),
    ({"result": "data"}, 500, {"data": "https://x.example/a"}, None), ({"result": "data"}, 200, None, "text"),
    ({"result": "data"}, None, None, None), ({}, None, None, None), ({}, 404, None, "https://x.example/raw"),
    ({"result": "data"}, 200, {"data": 5}, None), ({"result": "data"}, 200, {"data": ""}, None),
    ({"result": "data", "base_url": "https://api.example/v1"}, 200, {"data": "/dl/1?x=2#f"}, None),
    ({"result": "data", "base_url": "https://api.example/v1"}, 200, {"data": "dl/1"}, None),
    ({"result": "data", "base_url": "https://api.example/v1"}, 200, {"data": "http://inner:81/dl/1?x=2"}, None),
    ({"result": "data", "base_url": "nohost"}, 200, {"data": "dl/1"}, None),
    ({"result": "data", "result_path": "/x/{result}"}, 200, {"data": "abc"}, None),
    ({"result": "0"}, 200, ["https://x.example/a"], None),
]
ENCRYPT = [("", "0123456789abcdef"), ("载荷", "0123456789abcdef"), ('{"a": 1}', "0123456789abcdef01234567"),
           ("x" * 16, "0123456789abcdef0123456789abcdef"), ("x", "short")]
MUSIC = [
    {}, {"media_type": "music"}, {"media_type": " Music "}, {"media_type": "movie"}, {"category": {"music": [1]}},
    {"category": {"music": [1], "movie": [1]}}, {"category": {"music": [1], "tv": []}}, {"category": {"music": []}},
    {"category": [1]}, {"media_type": 5},
]
KEYWORDS = [
    "", "Movie.Name.2026", "The Movie: Part-2 (2026)", "电影，名称！第二部", "  多  空格\t制表\n换行 ", "A&B's [Test]", "a\u200bb",
    "tt1234567", "C++", "50% off", "a_b", "全角（括号）", "é·ü", "…", "S01E02/S01E03", "a\u3000b", "【合集】片名~",
]
FAILURES = [
    (None, None, None), ("ValueError", "HTTP 429", None), ("ValueError", "Rate Limit exceeded", None),
    ("ValueError", "x", 429), ("ValueError", "x", 403), ("ValueError", "403 Forbidden", None),
    ("ValueError", "未登录", None), ("ValueError", "登录失效", None), ("ValueError", "Login required", None),
    ("ValueError", "Cookie expired", None), ("TimeoutError", "", None), ("ValueError", "请求超时", None),
    ("ValueError", "timed out", None), ("ValueError", "其他", None), ("RateLimitExceededException", "稍后", None),
    ("ValueError", "登录 403", None),
]
PAGE_SIZES = [
    ({}, None), ({"result_num": 50}, None), ({"result_num": "30"}, "x"), ({"result_num": 0}, None),
    ({"result_num": -5}, None), ({"result_num": "bad"}, None), ({"result_num": None}, None), ({"result_num": 20.9}, None),
    ({"parser": "HDWing", "result_num": 5}, None), ({"parser": "HDWing"}, "x"), ({"parser": "Unknown", "result_num": 7}, None),
]
RESTORES = [
    ({"cookie": "c=1", "ua": " UA/9 ", "proxy": 1, "downloader": "qb"},
     {"title": "A", "enclosure": f"{BASE}download.php?id=1", "site": 1, "site_cookie": "old"}, False),
    ({}, {"title": "A", "enclosure": f"{BASE}download.php?id=1"}, False), ({}, {"title": "A"}, False),
    ({}, {"title": "A", "enclosure": ""}, True), ({"parser": "HDWing", "proxy": 0}, {"title": "A", "torrent_id": "3",
                                                                                  "site": 1, "enclosure": "x"}, False),
]
ORIGINS = ["https://a.example/x?y=1", "http://u:p@a.example:8080/x", "https://[::1]:8443/", "https://[bad/", "x", "",
           "https://a.example:99999/", "HTTPS://A.Example/"]
REDIRECTS = [
    ("https://a.example/x", "https://a.example/y"), ("https://a.example/", "https://a.example:443/"),
    ("http://a.example/", "https://a.example/"), ("http://a.example:80/", "https://a.example:443/"),
    ("http://a.example:8080/", "https://a.example/"), ("http://a.example/", "https://a.example:8443/"),
    ("https://a.example/", "http://a.example/"), ("https://a.example/", "https://b.example/"),
    ("http://a.example/", "https://u:p@a.example/"), ("http://A.example/", "https://a.example/"),
]


def nexus(**overrides: Any) -> dict[str, Any]:
    """合成 NexusPHP 站点：索引定义加上当前用户配置。"""
    return spider_contract._nexus_indexer(**{  # noqa: SLF001
        "id": 1, "name": "合成站", "cookie": "uid=1; pass=x", "ua": "UA/1", "proxy": 0, "pri": 2, "downloader": "qb",
        **overrides})


def rows(*specs: tuple[int, str], **options: Any) -> str:
    return spider_contract._nexus_page([  # noqa: SLF001
        spider_contract._nexus_row(tid, title, **options) for tid, title in specs])  # noqa: SLF001


RESULTS = rows((11, "Movie.One.2026.1080p"), (12, "Show.S01E02.2160p"), imdb="tt7654321", subtitle="副标题",
               promo=spider_contract.PROMOS["free"])
# 中文足量，chardet 与 chardetng 才会给出相同的编码判断。
GBK_PAGE = rows((21, "流浪地球第二部 国语中字 高清蓝光原盘"), (22, "长安三万里 动画电影 杜比视界"),
                subtitle="太空歌剧院出品的科幻冒险电影，内封简体中文与繁体中文字幕，欢迎大家下载保种")
WING_PAGE = RESULTS.replace("<head>", '<head><meta name="x-csrf" content="tok-1">').replace(
    '<b>Movie.One.2026.1080p</b></a>',
    '<b>Movie.One.2026.1080p</b></a><span class="sp_state_placeholder" id="11"></span>').replace(
    '<b>Show.S01E02.2160p</b></a>', '<b>Show.S01E02.2160p</b></a><span class="sp_state_placeholder" id="12"></span>')
WING_PROMO = {"status": 200, "message": {
    "11": {"sp_state": '<img class="pro_free2up" src="pic/trans.gif" alt="2XFree" />', "timeout": ""},
    "12": {"sp_state": '<img class="pro_50pct" src="pic/trans.gif" alt="50%" />', "timeout": ""}}}


def search_scenarios() -> list[dict[str, Any]]:
    ok = [html(RESULTS)]

    def case(name: str, indexer: dict[str, Any], replies: list[dict[str, Any]], *, check: Any = None,
             **args: Any) -> dict[str, Any]:
        return {"kind": "search", "name": name, "site": indexer, "replies": replies, "check": check or [False, ""],
                "calls": [args]}

    wing = nexus(name="合成翼", parser="HDWing")
    limited = nexus(limit_seconds=0, limit_interval=3600, limit_count=1)
    return [
        case("browse", nexus(), ok),
        case("keyword_cleaned", nexus(), ok, keyword="The Movie: Part-2 (2026)", page=2),
        case("movie_category", nexus(), ok, keyword="电影", mtype="movie", cat="401"),
        case("global_ua_and_proxy", nexus(ua="  ", proxy=1, cookie=None), ok, keyword="x"),
        case("site_ua_trimmed", nexus(ua="  UA/2  ", timeout=33), ok),
        case("priority_text", nexus(pri="7", downloader=None, name="乙"), ok),
        case("english_only", nexus(language="en"), ok, keyword="中文"),
        case("english_only_ascii", nexus(language="en"), ok, keyword="english"),
        case("resource_check_limited", nexus(), ok, check=[True, "站点 合成站 触发流控"], keyword="x"),
        case("english_and_limited", nexus(language="en"), ok, check=[True, "流控"], keyword="中文"),
        case("no_response", nexus(), [{"fail": True}], keyword="x"),
        case("empty_page", nexus(), [html("")]),
        case("no_rows", nexus(), [html(spider_contract._nexus_page([]))]),  # noqa: SLF001
        case("forbidden_page", nexus(), [html(CHALLENGE, 403)]),
        case("server_error_page", nexus(), [html("<title>Server\nError</title>", 500)]),
        case("login_page", nexus(), [html(LOGIN_PAGE)]),
        case("gbk_page", nexus(encoding="GBK"), [{"status": 200, "headers": {"content-type": "text/html; charset=gbk"},
                                                  "body_hex": GBK_PAGE.encode("gbk").hex()}]),
        case("wing", wing, [html(WING_PAGE), reply(WING_PROMO)], keyword="Movie.One"),
        case("wing_page_and_category", wing, [html(WING_PAGE), reply(WING_PROMO)], keyword="x", mtype="tv", page=1),
        case("wing_429", wing, [html(WING_PAGE), {"status": 429, "headers": HTML, "body": ""}]),
        case("wing_not_json", wing, [html(WING_PAGE), html("oops")]),
        case("wing_no_response", wing, [html(WING_PAGE), {"fail": True}]),
        case("wing_turnstile", wing, [html(WING_PAGE.replace("</body>", '<div id="turnstile_gate"></div></body>'))]),
        case("wing_no_placeholder", wing, ok),
        case("wing_page_failed", wing, [{"fail": True}]),
        {"kind": "search", "name": "local_limit", "site": limited, "replies": ok * 2, "check": [False, ""],
         "calls": [{"keyword": "a"}, {"keyword": "b"}]},
        {"kind": "search", "name": "wing_429_then_deferred", "site": wing, "check": [False, ""],
         "replies": [html(WING_PAGE), {"status": 429, "headers": HTML, "body": ""}], "calls": [{}, {}]},
    ]


def connection_scenarios() -> list[dict[str, Any]]:
    def case(name: str, replies: list[dict[str, Any]], *, indexer: dict[str, Any] | None = None, url: str = "example.org",
             **cols: Any) -> dict[str, Any]:
        row = {"cookie": "uid=1; pass=x", "ua": "UA/1", **cols}
        return {"kind": "connection", "name": name, "url": url, "replies": replies, "indexer": indexer or {},
                "seed": site_contract._rows_sql("site", [site(1, "站点甲", "example.org", BASE, **row)])}  # noqa: SLF001

    ok = [html(LOGGED_IN)]
    return [
        case("ok", ok), case("missing_site", ok, url="missing.example"), case("login_path", ok, indexer={"login_path": "/user"}),
        case("cookie_expired", [html(LOGIN_PAGE)]), case("no_response", [{"fail": True}]),
        case("invalid_url", [{"invalid": True}]), case("challenge_403", [html(CHALLENGE, 403)]),
        case("challenge_200", [html(CHALLENGE)]), case("forbidden_logged_out", [html("<p>no</p>", 403)]),
        case("forbidden_logged_in", [html(LOGGED_IN, 403)]), case("error_500_logged_in", [html(LOGGED_IN, 500)]),
        case("error_500_logged_out", [html("<p>x</p>", 500)]), case("not_found", [html("x", 404)]),
        case("rate_limited", [html("x", 429)]), case("public_ok", [html("<p>open</p>")], public=1),
        case("public_403", [html("<p>open</p>", 403)], public=1),
        case("proxy_timeout_ua", ok, proxy=1, timeout=None, ua=None), case("timeout_zero", ok, timeout=0),
        case("bad_ua", ok, ua="浏览器"), case("bad_ua_newline", ok, ua="a\r\nb"), case("no_cookie", ok, cookie=None),
        case("redirect_same_origin", [redirect("/index.php"), *ok]),
        case("redirect_cross_origin", [redirect("https://other.example/x"), *ok]),
        case("redirect_upgrade", [redirect("https://pt.example.org/"), *ok], url="example.org",
             ) | {"seed": site_contract._rows_sql("site", [site(1, "站点甲", "example.org", "http://pt.example.org/",  # noqa: SLF001
                                                               cookie="uid=1", ua="UA/1")])},
        case("redirect_loop", [redirect(BASE)]), case("redirect_no_target", [redirect(None)]),
        case("redirect_bad_target", [redirect("https://u:p@pt.example.org/")]),
        case("redirect_bad_scheme", [redirect("ftp://pt.example.org/")]),
        case("redirect_too_many", [redirect(f"/{n}") for n in range(10)]),
        case("render_ok", [], render=1) | {"rendered": LOGGED_IN},
        case("render_none", [], render=1) | {"rendered": None},
        case("render_challenge", [], render=1) | {"rendered": CHALLENGE},
        case("render_expired", [], render=1, proxy=1) | {"rendered": LOGIN_PAGE},
        case("render_public", [], render=1, public=1, timeout=None) | {"rendered": "<p>x</p>"},
    ]


TICKET = "https://api.tracker.example/token"
FINAL = "https://api.tracker.example/download?tid=39&t=1&sign=synthetic"


def ticket(url: str = TICKET, **options: Any) -> str:
    recipe = {"method": "post", "params": {"id": "39"}, "result": "data", "cookie": False, **options}
    recipe = {k: v for k, v in recipe.items() if v != "<drop>"}
    return f"[{base64.b64encode(json.dumps(recipe).encode()).decode()}]{url}"


def indirect_scenarios() -> list[dict[str, Any]]:
    seed = site_contract._rows_sql("site", [  # noqa: SLF001
        site(1, "站点甲", "example.org", BASE, limit_interval=3600, limit_count=1),
        site(2, "站点乙", "tracker.example", "https://tracker.example/")])

    def case(name: str, enclosure: str, replies: list[dict[str, Any]], *, times: int = 1, **args: Any) -> dict[str, Any]:
        return {"kind": "indirect", "name": name, "seed": seed, "replies": replies,
                "calls": [{"url": enclosure, "ua": "UA/1", "cookie": "uid=1; pass=secret9", "site_id": None, **args}] * times}

    ok = [reply({"data": FINAL})]
    encoded = base64.b64encode(b"[1]").decode()
    return [
        case("post_params", ticket(), ok), case("cookie_allowed", ticket(cookie=True), ok),
        case("post_json", ticket(json={"id": 39}, params="<drop>"), ok),
        case("post_no_redirects", ticket(allow_redirects=False), ok),
        case("post_redirect_response", ticket(allow_redirects=False), [redirect("https://x.example/")]),
        case("header_gets_ua", ticket(header={"X-Api-Key": "k-secret"}), ok),
        case("header_own_ua", ticket(header={"user-agent": "Own/1", "accept": "*/*"}), ok),
        case("default_ua", ticket(), ok, ua=None), case("proxy", ticket(proxy=True), ok),
        case("get", ticket(method="get"), ok), case("get_cookie", ticket(method="get", cookie=True), ok, ua="  "),
        case("get_list_params", ticket(method="get", params={"id": [1, 2], "x": None, "n": 3}), ok),
        case("get_redirect", ticket(method="get", cookie=True, header={"Authorization": "Bearer t-1", "X-A": "1"}),
             [redirect("https://cdn.example/x"), *ok]),
        case("get_redirect_loop", ticket(method="get"), [redirect(TICKET)]),
        case("get_redirect_upgrade_drops", ticket("http://api.tracker.example/token", method="get", cookie=True),
             [redirect(TICKET), *ok]),
        case("no_recipe", f"[]{FINAL}", []), case("no_brackets", FINAL, []), case("bad_base64", "[a]https://x.example/", []),
        case("bad_json", f"[{base64.b64encode(b'{').decode()}]https://x.example/", []),
        case("not_object", f"[{encoded}]https://x.example/", []),
        case("text_result", ticket(result="<drop>"), [html(FINAL)]), case("magnet", ticket(), [reply({"data": "magnet:?xt=urn:btih:a"})]),
        case("no_response", ticket(cookie=True), [{"fail": True}]),
        case("empty_body", ticket(), [{"status": 200, "headers": JSON, "body": ""}]),
        case("business_error", ticket(header={"X-Api-Key": "k-secret"}),
             [reply({"code": 1, "message": "key k-secret 无效 uid=1; pass=secret9", "msg": "token=abc sign: def",
                     "error": "见 https://api.tracker.example/x?sign=zzz，Bearer abc.def", "data": None}, 401)]),
        case("bool_code", ticket(header={"Cookie": "a=1"}), [reply({"code": False, "message": ["x"], "msg": 1.5})]),
        case("long_error", ticket(), [reply({"message": "错" * 700})]),
        case("invalid_address", ticket(), [reply({"data": "not a url"})]),
        case("html_error", ticket(), [html("<p>拒绝</p>", 500)]),
        case("result_not_text", ticket(), [reply({"data": {"x": 1}})]),
        case("rate_limited_429", ticket(), [{"status": 429, "headers": {**HTML, "retry-after": "120"}, "body": "slow"}], times=2),
        case("rate_limited_text", ticket(), [reply({"message": "请求过于频繁", "data": None})], times=2),
        case("unknown_protocol", ticket(protocol="Nope"), ok), case("site_id_limit", ticket(), ok * 2, times=2, site_id=1),
        case("site_id_missing", ticket(), ok, site_id=99),
    ]


def refresh_scenarios() -> list[dict[str, Any]]:
    signed = nexus(torrents={"list": {"selector": "tr.t"}, "fields": {
        "title": {"selector": "a.d"}, "details": {"selector": "a.d", "attribute": "href"},
        "download": {"selector": "a.g", "attribute": "href"}}})

    def page(*items: tuple[int, str]) -> list[dict[str, Any]]:
        return [html("<table>" + "".join(
            f'<tr class="t"><td><a class="d" href="details.php?id={i}">T{i}</a><a class="g" href="{url}">g</a></td></tr>'
            for i, url in items) + "</table>")]

    old = {"site": 1, "title": "My.Title-X", "page_url": f"{BASE}details.php?id=11",
           "enclosure": f"{BASE}download?tid=11&sign=old", "site_cookie": "old", "site_ua": "old", "site_proxy": False}

    def case(name: str, torrent: dict[str, Any], replies: list[dict[str, Any]], indexers: Any = None) -> dict[str, Any]:
        return {"kind": "refresh", "name": name, "torrent": torrent, "replies": replies, "check": [False, ""],
                "indexers": [nexus(id=9), signed] if indexers is None else indexers}

    fresh = page((12, "download?tid=12&sign=n"), (11, "download?tid=11&sign=new"))
    return [
        case("refreshed", old, fresh), case("same_url", old, page((11, "download?tid=11&sign=old"))),
        case("other_resource", old, page((12, "download?tid=12&sign=n"))), case("site_gone", old, [], []),
        case("no_site", {**old, "site": None}, []), case("no_title", {**old, "title": ""}, []),
        case("no_identity", {**old, "page_url": None, "enclosure": None}, []), case("search_failed", old, [{"fail": True}]),
        case("magnet_result", old, page((11, "magnet:?xt=urn:btih:abc"))),
    ]


API_INDEXERS = {
    "example.org": nexus(),
    "sample.net": nexus(id=3, name="站点丙", domain="https://www.sample.net/", category={"tv": [{"id": 1}]}),
    "fifth.org": nexus(id=5, name="站点戊", domain="https://fifth.org/", category={"music": [{"id": 1}]}),
    "u2.dmhy.org": nexus(id="2", name="U2", domain="https://u2.dmhy.org/", category=None),
    "declared.example": nexus(id="bad", name="声明", domain="https://declared.example/", media_type=" Movie "),
}


def api_scenarios() -> list[dict[str, Any]]:
    seed = [*site_contract._rows_sql("site", [  # noqa: SLF001
        *site_contract.SITES, site(6, "声明站", "declared.example", "https://declared.example/", pri=9, cookie="c6")])]

    def req(path: str, user: str = "manager", **query: str) -> dict[str, Any]:
        return {"path": path, "user": user, **({"query": query} if query else {})}

    agent = [req("/site/agent", user) for user in PRINCIPALS]
    agent += [req("/site/agent", "admin", **q) for q in (
        {"status": "active"}, {"status": "inactive"}, {"status": "all", "name": "站点"}, {"status": "bad"}, {"name": ""},
        {"page": "1", "count": "2"}, {"page": "2", "count": "2"}, {"count": "3"}, {"page": "0"}, {"name": "u2"})]
    media = [req(f"/site/media/{m}", "admin") for m in ("movie", "tv", " TV ", "电影", "电视剧", "音乐", "music", "x", "未知")]
    media += [req("/site/media/tv", user) for user in PRINCIPALS]
    media += [req("/site/media/tv", "admin", page="1", count="1"), req("/site/media/tv", "admin", page="9", count="1")]
    ok, wing = html(LOGGED_IN), html(RESULTS)
    test = [req("/site/test/1"), req("/site/test/99"), req("/site/test/4"), req("/site/test/x")]
    test += [req("/site/test/1", user) for user in PRINCIPALS]
    resource = [req("/site/resource/1", "admin"),
                req("/site/resource/1", "admin", keyword="Movie: One", mtype="movie", cat="401", page="2"),
                req("/site/resource/1", "admin", mtype="电视剧", keyword=""), req("/site/resource/1", "admin", page="x"),
                req("/site/resource/99", "admin"), req("/site/resource/4", "admin"), req("/site/resource/1", "admin", page="-1"),
                req("/site/resource/1", "admin", mtype="bad")]
    resource += [req("/site/resource/1", user) for user in PRINCIPALS]
    sunny = {"schema": "SunnyPT", "url": BASE, "apikey": "synthetic-key", "api_url": "https://api.example.org/mp"}
    profile = {"id": 42, "username": "tester", "level": "Power", "registered_at": "2020-01-02 03:04:05", "uploaded": 2048,
               "downloaded": 1024, "ratio": 2, "bonus": 1.5, "seeding_count": 3, "unread_messages": 0}
    refresh = {"example.org": nexus(**sunny)}
    done = [reply({"code": 0, "data": profile}), reply({"code": 0, "data": {"unread_count": 0, "items": []}})]
    post = lambda path, user="manager": {**req(path, user), "method": "POST"}  # noqa: E731
    userdata = [post("/site/userdata/1", user) for user in PRINCIPALS] + [post(f"/site/userdata/{sid}") for sid in (99, 4, "x")]
    return [
        {"name": "userdata", "seed": seed, "indexers": refresh, "replies": done * 2, "requests": userdata},
        {"name": "userdata_failed", "seed": seed, "indexers": refresh, "replies": [reply({"code": 1, "msg": "密钥无效"}), {"fail": True}],
         "requests": [post("/site/userdata/1")] * 2},
        {"name": "userdata_no_message", "seed": seed, "indexers": {"example.org": nexus(url=BASE, public=True)}, "replies": [html("x")] * 9,
         "requests": [post("/site/userdata/1")]},
        {"name": "userdata_no_parser", "seed": seed, "indexers": {"example.org": nexus(url=BASE, schema="None", public=True)},
         "requests": [post("/site/userdata/1")]},
        {"name": "userdata_unsupported", "seed": seed, "indexers": {}, "requests": [post("/site/userdata/1")]},
        {"name": "agent", "seed": seed, "requests": agent}, {"name": "media", "seed": seed, "requests": media},
        {"name": "media_empty", "seed": seed, "indexers": {}, "requests": [req("/site/media/tv", "admin")]},
        {"name": "test", "seed": seed, "replies": [ok] * len(test), "requests": test},
        {"name": "test_failed", "seed": seed, "replies": [html(LOGIN_PAGE)], "requests": [req("/site/test/1")]},
        {"name": "resource", "seed": seed, "replies": [wing] * len(resource), "requests": resource},
        {"name": "resource_unsupported", "seed": seed, "indexers": {}, "requests": [req("/site/resource/1", "admin")]},
        {"name": "resource_failed", "seed": seed, "replies": [{"fail": True}], "requests": [req("/site/resource/1", "admin")]},
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _error(err: BaseException) -> dict[str, Any]:
    return {"error": type(err).__name__, "message": str(err)}


def _attempt(fn: Any, *args: Any, **kwargs: Any) -> Any:
    try:
        return {"value": fn(*args, **kwargs)}
    except Exception as err:  # noqa: BLE001
        return _error(err)


def _setup(python_repo: str) -> Any:
    site_contract._setup(python_repo, {})  # noqa: SLF001
    from app.runtime.config import settings  # noqa: PLC0415

    # 与生产组合根一致，由索引器模块提供全部站点协议规则。
    from app.application.site.protocol import configure_site_protocol_port  # noqa: PLC0415
    from app.modules.indexer import IndexerModule  # noqa: PLC0415

    configure_site_protocol_port(IndexerModule)
    settings.PROXY_HOST = PROXY
    settings.SITE_USER_AGENT = SITE_UA
    return settings


def child_units(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    import app.modules.indexer as indexer  # noqa: PLC0415
    from app.application.site.protocol import is_music_only_indexer  # noqa: PLC0415
    from app.domain import site as site_rules  # noqa: PLC0415
    from app.domain.context import TorrentInfo  # noqa: PLC0415
    from app.domain.site import SiteUtils  # noqa: PLC0415
    from app.modules.indexer import IndexerModule, download  # noqa: PLC0415
    from app.schemas.exception import RateLimitExceededException  # noqa: PLC0415
    from app.startup.composition import site as composition  # noqa: PLC0415

    challenge = composition._SiteChallengeAdapter().detected  # noqa: SLF001

    def failure(kind: str | None, message: str | None, status: int | None) -> Any:
        if kind is None:
            return None
        error = {"ValueError": ValueError, "TimeoutError": TimeoutError,
                 "RateLimitExceededException": RateLimitExceededException}[kind](message)
        if status is not None:
            error.response = type("R", (), {"status_code": status})()  # type: ignore[union-attr]
            error.status_code = status  # type: ignore[union-attr]
        return error

    def restore(current: dict[str, Any], record: dict[str, Any], allow: bool) -> Any:
        result = IndexerModule.restore_search_torrent(current, record, allow)
        return result and {k: getattr(result, k) for k in ("title", "enclosure", "site_cookie", "site_ua", "site_proxy",
                                                           "site_downloader")}

    def identity(spec: dict[str, Any]) -> Any:
        torrent = TorrentInfo()
        for key, value in spec.items():
            setattr(torrent, key, value)
        return IndexerModule.torrent_resource_identity(torrent)

    original = download.os.urandom
    download.os.urandom = lambda n: bytes(range(n))
    try:
        encrypted = [{"data": d, "key": k, "result": _attempt(IndexerModule.encrypt_site_payload, d, k.encode())}
                     for d, k in ENCRYPT]
    finally:
        download.os.urandom = original
    clear = IndexerModule._IndexerModule__clear_search_text  # noqa: SLF001
    return {
        "pages": [{"html": p, "logged_in": SiteUtils.is_logged_in(p), "challenge": challenge(p)} for p in PAGES],
        "page_urls": [{"url": u, "path": p, "result": site_rules.resolve_page_url(u, p)} for u, p in PAGE_URLS],
        "header_values": [{"value": v, "valid": site_rules.is_valid_http_header_value(v)} for v in HEADER_VALUES],
        "identities": [{"torrent": t, "result": identity(t)} for t in IDENTITIES],
        "expiring": [{"url": u, "result": IndexerModule.is_expiring_download_url(u)} for u in EXPIRING],
        "download_responses": [{"params": p, "status": s, "payload": d, "text": t, "result": _attempt(
            IndexerModule.parse_torrent_download_response, p, s, d, t)} for p, s, d, t in DOWNLOAD_RESPONSES],
        "encrypt": encrypted,
        "music_only": [{"indexer": i, "result": is_music_only_indexer(i)} for i in MUSIC],
        "keywords": [{"text": k, "result": clear(k)} for k in KEYWORDS],
        "failures": [{"kind": k, "message": m, "status": s, "result": indexer._classify_search_failure(failure(k, m, s))}  # noqa: SLF001
                     for k, m, s in FAILURES],
        "page_sizes": [{"site": s, "keyword": k, "result": IndexerModule.get_search_page_size(s, k)} for s, k in PAGE_SIZES],
        "restores": [{"site": s, "record": r, "allow_missing": a, "result": restore(s, r, a)} for s, r, a in RESTORES],
        "origins": [{"url": u, "result": composition.url_origin_for_log(u)} for u in ORIGINS],
        "redirects": [{"source": s, "target": t, "result": composition._redirect_keeps_credentials(s, t)}  # noqa: SLF001
                      for s, t in REDIRECTS],
        "site_user_agent": SITE_UA,
    }


class FakeHttp:
    """按到达顺序应答并记录请求的 HTTP 替身。"""

    def __init__(self) -> None:
        self.replies: list[dict[str, Any]] = []
        self.requests: list[dict[str, Any]] = []

    @staticmethod
    def _proxy(value: Any) -> str | None:
        """同步客户端保存协议映射，异步客户端已归一成单个地址。"""
        return (value.get("http") if isinstance(value, dict) else value) or None

    def take(self, client: Any, method: str, url: str, options: dict[str, Any]) -> Any:
        default_type = "application/x-www-form-urlencoded; charset=UTF-8"
        headers = {str(k).lower(): v for k, v in (options.get("headers") or client._headers or {}).items()  # noqa: SLF001
                   if v and not (str(k).lower() == "content-type" and v == default_type)}
        pairs = lambda value: [[str(k), str(v)] for k, item in (value or {}).items() if item is not None  # noqa: E731
                               for v in (item if isinstance(item, list) else [item])]
        # 用户数据解析器逐次传入 Cookie、代理与超时，优先于客户端的默认值
        option = lambda name: options.get(name, getattr(client, f"_{name}"))  # noqa: E731
        cookies = option("cookies")
        if isinstance(cookies, str):
            from app.adapters.network.http import cookie_parse  # noqa: PLC0415

            cookies = cookie_parse(cookies)
        body: Any = None
        if options.get("json") is not None:
            # 解析器翻页时改写同一个字典，记录请求发出时的内容
            body = {"json": copy.deepcopy(options["json"])}
        elif options.get("data"):
            body = {"form": pairs(options["data"])}
        self.requests.append({
            "method": method.upper(), "url": url, "params": pairs(options.get("params")), "headers": headers,
            "cookies": dict(cookies or {}), "proxy": self._proxy(option("proxies")), "timeout": option("timeout"),
            "body": body, "redirects": options.get("follow_redirects", options.get("allow_redirects", True))})
        spec = self.replies.pop(0) if self.replies else {"status": 599, "headers": HTML, "body": "no route"}
        if spec.get("invalid"):
            raise ValueError("地址无效")
        return None if spec.get("fail") else spec


def _content(spec: dict[str, Any]) -> bytes:
    return bytes.fromhex(spec["body_hex"]) if "body_hex" in spec else spec["body"].encode()


def _install_http() -> FakeHttp:
    from http.client import responses  # noqa: PLC0415

    import httpx2  # noqa: PLC0415
    import requests  # noqa: PLC0415
    from app.adapters.network import http as network  # noqa: PLC0415

    fake = FakeHttp()

    def request(self: Any, method: str, url: str, raise_exception: bool = False, **options: Any) -> Any:  # noqa: ARG001
        spec = fake.take(self, method, url, options)
        if spec is None:
            return None
        response = requests.Response()
        response.status_code = spec["status"]
        response.reason = responses.get(spec["status"], "")
        response._content, response._content_consumed = _content(spec), True  # noqa: SLF001
        response.headers.update(spec["headers"])
        response.encoding = requests.utils.get_encoding_from_headers(response.headers)
        response.url = url
        return response

    async def async_request(self: Any, method: str, url: str, raise_exception: bool = False, **options: Any) -> Any:  # noqa: ARG001
        spec = fake.take(self, method, url, options)
        if spec is None:
            return None
        return httpx2.Response(spec["status"], headers=spec["headers"], content=_content(spec),
                               request=httpx2.Request(method, url))

    network.RequestUtils.request = request  # type: ignore[method-assign]
    network.AsyncRequestUtils.request = async_request  # type: ignore[method-assign]
    return fake


class Fakes:
    """合成的 ``SitesHelper`` 与浏览器替身。"""

    def __init__(self) -> None:
        self.indexers: dict[str, Any] = {}
        self.indexer_list: list[Any] = []
        self.check_reply: Any = [False, ""]
        self.checked: list[str] = []
        self.rendered: Any = None
        self.renders: list[Any] = []

    def __call__(self) -> "Fakes":
        return self

    def check(self, domain: str) -> tuple[bool, str]:
        self.checked.append(domain)
        return self.check_reply[0], self.check_reply[1]

    def get_indexer(self, domain: str) -> Any:
        return self.indexers.get(domain)

    async def async_get_indexer(self, domain: str) -> Any:
        return self.indexers.get(domain)

    def get_indexers(self) -> Any:
        return self.indexer_list

    async def async_get_indexers(self) -> Any:
        return self.indexer_list

    def render(self, *, url: str, cookies: str, ua: str, proxies: Any, timeout: int) -> Any:
        self.renders.append({"url": url, "cookie": cookies, "ua": ua, "proxy": bool(proxies), "timeout": timeout})
        return self.rendered


class Runtime:
    """两类有库子任务共用的装配：真实仓储、统计服务、HTTP 适配器与链，替换资源包、网络与浏览器。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        self.settings = _setup(payload_["python_repo"])
        from app.application.site import health, query, throttle  # noqa: PLC0415
        from app.chain import site as chain_site  # noqa: PLC0415
        from app.chain import torrents as chain_torrents  # noqa: PLC0415
        from app.chain.download import DownloadChain, submission  # noqa: PLC0415
        from app.chain.download.ports import configure_download_ports  # noqa: PLC0415
        from app.db.adapters.site import TransactionalSiteRepository  # noqa: PLC0415
        from app.application.configuration import get_chain_runtime_config_snapshot  # noqa: PLC0415
        import app.modules.indexer as indexer  # noqa: PLC0415
        from app.startup.composition import network, site as composition  # noqa: PLC0415

        self.engine, factory, _aengine, self.afactory = site_contract._engines(payload_["db_url"])  # noqa: SLF001
        repository = TransactionalSiteRepository(sync_session=factory, async_session=lambda: self.afactory())
        query.configure_site_query_service(query.SiteQueryService(repository))
        health.configure_site_health_service(health.SiteHealthService(repository))
        self.query_service, self.repository, self.throttle = query.SiteQueryService(repository), repository, throttle
        self.http, self.sites = _install_http(), Fakes()
        for module in (chain_site, chain_torrents, submission, indexer):
            module.SitesHelper = self.sites  # type: ignore[attr-defined]
        chain_site.configure_site_ports(http=composition._SiteHttpAdapter(), browser=self.sites,  # noqa: SLF001
                                        challenge=composition._SiteChallengeAdapter(), cookiecloud=None)  # noqa: SLF001
        configure_download_ports(http=network._DownloadHttpAdapter())  # noqa: SLF001
        self.module = indexer.IndexerModule()
        module = self.module

        class Chain:
            """替代链基类：不装配运行时上下文，模块调用直接进入真实的索引器模块。"""

            site_repository = repository

            def __init__(self) -> None:
                pass

            @property
            def runtime_config(self) -> Any:
                return get_chain_runtime_config_snapshot()

            def run_module(self, method: str, *args: Any, raise_exception: bool = False, **kwargs: Any) -> Any:  # noqa: ARG002
                return getattr(module, method)(*args, **kwargs)

            def search_site_torrents(self, **kwargs: Any) -> Any:
                return module.search_torrents(**kwargs)

            async def async_refresh_torrents(self, **kwargs: Any) -> Any:
                return await module.async_refresh_torrents(**kwargs)

        self.site_chain = type("SiteChain", (Chain, chain_site.SiteChain), {})
        self.download_chain = type("DownloadChain", (Chain, DownloadChain), {})
        self.torrents_chain = type("TorrentsChain", (Chain, chain_torrents.TorrentsChain), {})

    def reset(self, scenario: dict[str, Any]) -> None:
        from app.runtime.rate import RequestRateLimiter  # noqa: PLC0415

        site_contract._reset(self.engine, scenario.get("seed", []))  # noqa: SLF001
        self.throttle._site_requests = RequestRateLimiter()  # noqa: SLF001
        self.http.replies = list(scenario.get("replies", []))
        self.http.requests = []
        self.sites.check_reply = scenario.get("check") or [False, ""]
        self.sites.checked, self.sites.renders = [], []
        self.sites.rendered = scenario.get("rendered")

    def statistics(self) -> list[dict[str, Any]]:
        from sqlalchemy import text  # noqa: PLC0415

        with self.engine.connect() as conn:
            result = conn.execute(text("SELECT domain, success, fail, lst_state FROM sitestatistic ORDER BY id"))
            return [dict(row) for row in result.mappings()]


TORRENT_FIELDS_EXCLUDED = ("freedate_diff",)


def _torrent(torrent: Any) -> dict[str, Any]:
    return {k: v for k, v in torrent.to_dict().items() if k not in TORRENT_FIELDS_EXCLUDED}


def _mask_time(value: Any) -> Any:
    """限流说明里的墙上时间写成占位。"""
    return json.loads(re.sub(r"约 \d\d:\d\d 后", "约 <HH:MM> 后", json.dumps(value, ensure_ascii=False, default=str)))


def _mask_day(body: Any) -> Any:
    """用户数据的日期随导出时间变化。"""
    if isinstance(body, dict) and isinstance(body.get("data"), dict) and body["data"].get("updated_day"):
        body["data"]["updated_day"] = "<当天>"
    return body


def child_flows(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload_)
    from app.application.site.observation import capture_site_search_observation  # noqa: PLC0415
    from app.domain.context import TorrentInfo  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    mtypes = {None: None, "movie": MediaType.MOVIE, "tv": MediaType.TV}
    scenarios = []
    for scenario in [*search_scenarios(), *connection_scenarios(), *indirect_scenarios(), *refresh_scenarios()]:
        runtime.reset(scenario)
        results: list[Any] = []
        if scenario["kind"] == "search":
            for call in scenario["calls"]:
                with capture_site_search_observation() as seen:
                    torrents = site_contract.LOOP.run_until_complete(runtime.module.async_search_torrents(
                        site=scenario["site"], keyword=call.get("keyword"), mtype=mtypes[call.get("mtype")],
                        cat=call.get("cat"), page=call.get("page", 0)))
                results.append({"torrents": [_torrent(t) for t in torrents], "attempted": seen.attempted,
                                "outcome": seen.outcome, "error": seen.error, "raw_count": seen.raw_count})
        elif scenario["kind"] == "connection":
            runtime.sites.indexers = {"example.org": scenario["indexer"]}
            results.append(list(runtime.site_chain().test(scenario["url"])))
        elif scenario["kind"] == "indirect":
            results = [_attempt(runtime.download_chain()._resolve_indirect_download_url, **call)  # noqa: SLF001
                       for call in scenario["calls"]]
        else:
            runtime.sites.indexer_list = scenario["indexers"]
            torrent = TorrentInfo()
            for key, value in scenario["torrent"].items():
                setattr(torrent, key, value)
            refreshed = runtime.download_chain()._refresh_signed_torrent(torrent)  # noqa: SLF001
            results.append({"refreshed": refreshed, "torrent": {k: getattr(torrent, k) for k in scenario["torrent"]}})
        scenarios.append({**scenario, "results": _mask_time(results), "requests": runtime.http.requests,
                          "checked": runtime.sites.checked, "renders": runtime.sites.renders,
                          "statistics": runtime.statistics()})
    runtime.engine.dispose()
    return {"scenarios": scenarios, "site_user_agent": SITE_UA, "user_agent": runtime.settings.USER_AGENT, "proxy": PROXY}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload_)
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import site as site_deps  # noqa: PLC0415
    from app.api.endpoints import site as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.site.query import SiteQueryService  # noqa: PLC0415
    from app.db.adapters.site import SessionSiteRepository  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415

    endpoint.SitesHelper = runtime.sites  # type: ignore[assignment]
    endpoint.SiteChain = runtime.site_chain  # type: ignore[assignment]
    endpoint.TorrentsChain = runtime.torrents_chain  # type: ignore[assignment]

    async def query_service():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with runtime.afactory() as session:
            yield SiteQueryService(repository=SessionSiteRepository(session))

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                            purpose="authentication")

    token.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/site")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[access.verify_token] = token
    app.dependency_overrides[site_deps.get_site_query_service] = query_service
    app.dependency_overrides[site_deps.get_site_sync_query_service] = lambda: runtime.query_service
    client = TestClient(app, raise_server_exceptions=False)
    runtime.module.init_module()
    runtime.site_chain.eventmanager = SimpleNamespace(send_event=lambda *_args: None)
    runtime.site_chain.post_message = lambda *_args: None
    scenarios = []
    for scenario in api_scenarios():
        runtime.reset(scenario)
        indexers = scenario.get("indexers", API_INDEXERS)
        runtime.sites.indexers, runtime.sites.indexer_list = indexers, list(indexers.values())
        exchanges = []
        for request in scenario["requests"]:
            runtime.http.requests = []
            response = client.request(request.get("method", "GET"), "/api/v1" + request["path"], params=request.get("query"),
                                  headers={"x-contract-user": request["user"]})
            headers = {h: response.headers[h] for h in ("x-total-count", "x-result-count", "x-page", "x-page-size")
                       if h in response.headers}
            exchanges.append({"request": request, "http": runtime.http.requests,
                              "response": {"status": response.status_code, "headers": headers, "json": _mask_day(response.json())}})
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges,
                          "statistics": runtime.statistics()})
    runtime.engine.dispose()
    return {"principals": PRINCIPALS, "indexers": API_INDEXERS, "scenarios": scenarios, "site_user_agent": SITE_UA,
            "user_agent": runtime.settings.USER_AGENT, "proxy": PROXY}


CHILDREN = {"units": child_units, "flows": child_flows, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t67")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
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
        # 站点定义里 case 规则的先后有意义，按原顺序写出，不排序键。
        output.mkdir(parents=True, exist_ok=True)
        (output / f"{mode}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        print(f"{mode}：{items} 项")

    units = transfer._run_child("units", python_repo)  # noqa: SLF001
    write("units", units, sum(len(v) for v in units.values() if isinstance(v, list)))
    for mode in ("flows", "api"):
        data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env, m=mode: transfer._run_child(  # noqa: SLF001
            m, python_repo, {"db_url": url}, env))
        write(mode, data, sum(len(s.get("exchanges", [0])) for s in data["scenarios"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
