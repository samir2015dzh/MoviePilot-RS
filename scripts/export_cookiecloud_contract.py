#!/usr/bin/env python3
"""
从 Python 版导出 CookieCloud 契约（工单 #66）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_cookiecloud_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/cookiecloud \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

用户 KEY、密码、Cookie、站点定义与页面都是合成的；载荷用固定盐按 CryptoJS 格式加密；站点 HTTP 用 #67 导出脚本的替身，
不访问网络。输出：

- ``units.json``：``CryptoJsUtils.decrypt`` 的明文或错误文案；``CookieCloudHelper.download`` 在各种配置、本地文件与远端
  应答下的结果、说明或异常，以及发出的请求。
- ``sync.json``：在一次性 PostgreSQL 库上执行真实的 ``SiteChain.sync_cookies``，记录返回值或异常、进度、系统消息、
  ``SiteUpdated`` 事件、RSS 补全调用、请求，以及结束后的站点表与访问统计。
- ``api.json``：用 ``TestClient`` 调用真实的 ``/cookiecloud/`` 路由，记录状态码、响应头、响应原文与落盘文件；另记录
  ``/site/cookiecloud``、``/site/reset`` 与 ``/system/runscheduler(2)`` 启动定时任务时的参数。
"""

from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import json
import os
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import export_site_access_contract as access_contract  # noqa: E402

GENERATOR = "scripts/export_cookiecloud_contract.py"
site_contract = access_contract.site_contract
transfer = access_contract.transfer
site = access_contract.site
html, reply, redirect = access_contract.html, access_contract.reply, access_contract.redirect
LOGGED_IN, LOGIN_PAGE = access_contract.LOGGED_IN, access_contract.LOGIN_PAGE
PRINCIPALS = access_contract.PRINCIPALS

KEY = "contractuser"
PASSWORD = "contract-pass"
HOST = "https://cc.example.org"
SALT = bytes(range(1, 9))
FAIL = {"fail": True}


def crypt_key(uuid: str, password: str) -> bytes:
    return hashlib.md5(f"{uuid}-{password}".encode()).hexdigest()[:16].encode()  # noqa: S324


def seal(plain: bytes, passphrase: bytes, *, pad: bytes | None = None, salt: bytes = SALT) -> str:
    """按 CryptoJS 格式加密；``pad`` 替换默认的 PKCS#7 填充。"""
    from Crypto.Cipher import AES  # noqa: PLC0415

    size = 16 - len(plain) % 16
    plain += bytes([size] * size) if pad is None else pad
    material = last = b""
    while len(material) < 48:
        last = hashlib.md5(last + passphrase + salt).digest()  # noqa: S324
        material += last
    body = AES.new(material[:32], AES.MODE_CBC, material[32:48]).encrypt(plain)
    return base64.b64encode(b"Salted__" + salt + body).decode()


def pack(value: Any, *, uuid: str = KEY, password: str = PASSWORD) -> str:
    return seal(json.dumps(value, ensure_ascii=False).encode(), crypt_key(uuid, password))


def cookie(name: Any, value: Any = "v", domain: Any = ".pt.example.org", **extra: Any) -> dict[str, Any]:
    return {"domain": domain, "name": name, "value": value, "path": "/", **extra}


# ---------------------------------------------------------------------------
# 单元样例
# ---------------------------------------------------------------------------
def decrypt_inputs() -> list[dict[str, Any]]:
    phrase = crypt_key(KEY, PASSWORD).decode()
    raw = phrase.encode()
    good = seal(b'{"a": 1}', raw)
    data = base64.b64decode(good)

    def b64(value: bytes) -> str:
        return base64.b64encode(value).decode()

    cases = {
        "正常": good, "空明文": seal(b"", raw), "整块明文": seal(b"0123456789abcdef", raw),
        "中文": seal("魔力值".encode(), raw), "换行与空格被忽略": good[:20] + "\r\n " + good[20:],
        "非字母表字符被忽略": "*" + good[:9] + "-_" + good[9:], "非 ASCII 字符被忽略": good[:8] + "中" + good[8:],
        "空串": "", "一个字符": "A", "五个字符": "AAAAA", "两个字符": "AA", "三个字符": "AAA", "补一个等号": "AA=",
        "补两个等号": "AA==", "提前结束": "AA==" + good, "等号在开头": "=" + good, "等号后继续": "AAA=AAAA",
        "等号在单字符后": "A=AAA", "等号打断": good[:6] + "=" + good[6:], "无前缀": b64(b"plain text here"),
        "只有前缀": b64(b"Salted__"), "盐不足": b64(b"Salted__1234"), "没有密文": b64(data[:16]),
        "密文不满块": b64(data[:-1]), "填充为零": seal(b"0123456789abcde", raw, pad=b"\x00"),
        "填充过长": seal(b"0123456789abcde", raw, pad=b"\xff"), "填充不一致": seal(b"0123456789abcd", raw, pad=b"\x09\x02"),
        "填充等于全长": seal(b"0123456789abcde", raw, pad=b"\x10"),
    }
    out = [{"name": k, "encrypted": v, "passphrase": phrase} for k, v in cases.items()]
    return [*out, {"name": "密码错误", "encrypted": good, "passphrase": "0000000000000000"},
            {"name": "空口令", "encrypted": seal(b"x", b""), "passphrase": ""}]


def download_scenarios() -> list[dict[str, Any]]:
    base = {"COOKIECLOUD_HOST": HOST, "COOKIECLOUD_KEY": KEY, "COOKIECLOUD_PASSWORD": PASSWORD,
            "COOKIECLOUD_ENABLE_LOCAL": False}
    out: list[dict[str, Any]] = []

    def case(name: str, replies: list[dict[str, Any]] | None = None, *, local: Any = None, **config: Any) -> None:
        if local is not None:
            config["COOKIECLOUD_ENABLE_LOCAL"] = True
        out.append({"name": name, "config": {**base, **config}, "files": local or {}, "replies": replies or []})

    def data(value: Any, name: str) -> None:
        case(name, [reply({"encrypted": pack(value)})])

    def body(plain: bytes, name: str) -> None:
        case(name, [reply({"encrypted": seal(plain, crypt_key(KEY, PASSWORD))})])

    ok = [reply({"encrypted": pack({"cookie_data": {"pt": [cookie("uid", "1"), cookie("pass", "x=y")]}})})]
    for name, config in {
        "没有服务地址": {"COOKIECLOUD_HOST": ""}, "地址为 None": {"COOKIECLOUD_HOST": None}, "没有 KEY": {"COOKIECLOUD_KEY": None},
        "KEY 为空白": {"COOKIECLOUD_KEY": "  "}, "没有密码": {"COOKIECLOUD_PASSWORD": None}, "密码为空白": {"COOKIECLOUD_PASSWORD": " \t"},
    }.items():
        case(name, ok, **config)
    case("正常", ok)
    case("KEY 与密码去空白", ok, COOKIECLOUD_KEY=f" {KEY} ", COOKIECLOUD_PASSWORD=f"{PASSWORD}\n")
    case("地址带路径", ok, COOKIECLOUD_HOST="https://cc.example.org/sub/dir")
    case("地址没有协议", ok, COOKIECLOUD_HOST="cc.example.org:8088")
    case("地址带查询", ok, COOKIECLOUD_HOST="https://cc.example.org/a?x=1")
    case("没有响应", [FAIL])
    for status in (400, 404, 500, 204, 302):
        case(f"状态码 {status}", [reply({"encrypted": "x"}, status)])
    for name, payload in {"空对象": {}, "空列表": [], "null": None, "零": 0, "空串": "", "没有密文": {"a": 1},
                          "密文为空": {"encrypted": ""}, "密文为 null": {"encrypted": None}, "密文是数字": {"encrypted": 5},
                          "密文是列表": {"encrypted": ["x"]}, "密文是 true": {"encrypted": True}, "列表载荷": [1], "字符串载荷": "abc",
                          "数字载荷": 1.5, "密文损坏": {"encrypted": "not base64 !"},
                          "其他密码加密": {"encrypted": pack({"cookie_data": {}}, password="other")}}.items():
        case(f"载荷：{name}", [reply(payload)])
    for name, text in {"空正文": "", "网页": "<html></html>", "截断": '{"encrypted": "a', "多余内容": "{} x", "缺少逗号": '{"a": 1 "b"}'}.items():
        case(f"正文：{name}", [html(text)])
    case("正文带 BOM", [{"status": 200, "headers": access_contract.JSON, "body_hex": (b"\xef\xbb\xbf{}").hex()}])

    for name, plain in {"空": b"", "null": b"null", "false": b"false", "零": b"0", "空对象": b"{}", "空列表": b"[]", "空串": b'""',
                        "非空列表": b"[1]", "数字": b"3", "字符串": b'"abc"', "不是 JSON": b"hello", "单引号": b"{'a': 1}",
                        "非 UTF-8": b"\xff\xfe", "UTF-8 截断": "中".encode()[:2], "中间坏字节": b'{"a": "\xc3("}',
                        "BOM": b"\xef\xbb\xbf{}", "控制字符": b'"a\nb"', "多余内容": b"{} {}", "列表末尾逗号": b"[1,]"}.items():
        body(plain, f"明文：{name}")

    data({"pt": [cookie("uid", "1")]}, "没有 cookie_data 时用整个对象")
    data({"cookie_data": {}, "pt": [cookie("uid", "1")]}, "cookie_data 为空时用整个对象")
    data({"cookie_data": None, "pt": [cookie("uid", "1")]}, "cookie_data 为 null 时遍历到 null")
    data({"cookie_data": [cookie("uid")]}, "cookie_data 是列表")
    data({"cookie_data": "abc"}, "cookie_data 是字符串")
    data({"cookie_data": {"a": []}}, "没有 Cookie")
    data({"cookie_data": {"a": [cookie("uid", "1", "www.pt.example.org"), cookie("x", "2", "a.example.net")],
                          "b": [cookie("pass", "3", ".example.org"), cookie("t", "4", "tracker.pt.example.org")]}}, "子域归组并保持顺序")
    data({"cookie_data": {"a": [cookie("cf_clearance", "1"), cookie("cf_clearance", "2")], "b": [cookie("uid", "1", "b.example.net")]}},
         "只有 Cloudflare 的域名不返回")
    data({"cookie_data": {"a": [cookie("cf_clearance", "1")]}}, "全部只有 Cloudflare")
    data({"cookie_data": {"a": [cookie("cf_clearance", "1"), cookie("uid", "2")]}}, "Cloudflare 与其他并存")
    data({"cookie_data": {"a": [cookie("CookieAutoDeleteBrowsingDataCleanup"), cookie("CookieAutoDeleteCleaningDiscarded"),
                                cookie("uid", "1")]}}, "跳过扩展标记")
    data({"cookie_data": {"a": [cookie("CookieAutoDeleteBrowsingDataCleanup")]}}, "只有扩展标记")
    data({"cookie_data": {"a": [cookie("", "1"), cookie(None, "2"), cookie("a", ""), cookie("b", None), cookie("c", 5),
                                cookie("d", 1.5), cookie("e", True), cookie("f", 1e20), cookie("名", "值")]}}, "名称与值的各种类型")
    data({"cookie_data": {"a": [{"domain": "pt.example.org", "name": "x"}]}}, "没有值")
    data({"cookie_data": {"a": [cookie("uid"), {"domain": "pt.example.org", "value": "1"}]}}, "后面的 Cookie 没有名称")
    data({"cookie_data": {"a": [{"domain": "pt.example.org", "value": "1"}]}}, "没有名称")
    data({"cookie_data": {"a": [cookie("uid", "1", ""), cookie("b", "2", None), {"name": "c", "value": "3"}]}}, "没有域名")
    for name, domain in {"数字": 5, "列表": ["x"], "true": True, "零": 0}.items():
        data({"cookie_data": {"a": [cookie("uid", "1", domain)]}}, f"域名是{name}")
    for name, domain in {"带端口": "pt.example.org:8080", "IP": "192.0.2.7", "单段": "localhost", "二级后缀": ".www.example.com.cn",
                         "大写": "PT.Example.ORG", "完整地址": "https://pt.example.org/x", "坏方括号": "http://[bad"}.items():
        data({"cookie_data": {"a": [cookie("uid", "1", domain)]}}, f"域名：{name}")
    for name, items in {"null": None, "数字": 5, "空串": "", "字符串": "ab", "空对象": {}, "对象": {"a": 1}, "列表里有字符串": ["x"],
                        "列表里有 null": [None]}.items():
        data({"cookie_data": {"a": items}}, f"Cookie 列表是{name}")

    sealed = pack({"cookie_data": {"pt": [cookie("uid", "1")]}})
    file = f"{KEY}.json"
    case("本地：正常", local={file: json.dumps({"encrypted": sealed})})
    case("本地：优先于远端且不需要地址", local={file: json.dumps({"encrypted": sealed})}, COOKIECLOUD_HOST="")
    case("本地：没有文件", COOKIECLOUD_ENABLE_LOCAL=True)
    for name, text in {"空对象": "{}", "列表": "[1]", "null": "null", "空文件": "", "坏 JSON": "{", "没有密文": '{"a": 1}'}.items():
        case(f"本地：{name}", local={file: text})
    return out


# ---------------------------------------------------------------------------
# 同步样例
# ---------------------------------------------------------------------------
def indexer(name: str, domain: str, **extra: Any) -> dict[str, Any]:
    return {"id": name, "name": name, "domain": domain, "public": False, **extra}


INDEXERS = {
    "example.org": indexer("样例站", "https://pt.example.org/"),
    "example.net": indexer("第二站", "https://pt.example.net/", ua="Indexer-UA/2.0", login_path="/index.php"),
    "example.com": indexer("公开站", "https://public.example.com/", public=True),
}


def sync_scenarios() -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []

    def case(name: str, cookies: Any, replies: list[dict[str, Any]], *, manual: bool = True, seed: Any = (),
             indexers: Any = None, stop_after: int | None = None, **config: Any) -> None:
        payload = {"cookie_data": {str(i): [cookie("uid", str(i), domain)] for i, domain in enumerate(cookies)}} \
            if isinstance(cookies, list) else cookies
        out.append({
            "name": name, "manual": manual, "stop_after": stop_after, "seed": site_contract._rows_sql("site", list(seed)),  # noqa: SLF001
            "indexers": INDEXERS if indexers is None else indexers,
            "config": {"COOKIECLOUD_HOST": HOST, "COOKIECLOUD_KEY": KEY, "COOKIECLOUD_PASSWORD": PASSWORD,
                       "COOKIECLOUD_ENABLE_LOCAL": False, "COOKIECLOUD_BLACKLIST": None, "PROXY_HOST": None, **config},
            "replies": [reply({"encrypted": pack(payload)}) if payload is not None else FAIL, *replies]})

    page, login = html(LOGGED_IN), html(LOGIN_PAGE)
    proxy = {"PROXY_HOST": access_contract.PROXY}
    org = "pt.example.org"

    def row(sid: int = 1, **cols: Any) -> dict[str, Any]:
        return site(sid, "样例站", "example.org", "https://pt.example.org/", **{"cookie": "old=1", "is_active": True, **cols})

    case("下载失败（手动）", None, [])
    case("下载失败（定时）", None, [], manual=False)
    case("没有 Cookie", [], [])
    case("数据结构异常", {"cookie_data": {"a": [{"domain": org}]}}, [])
    case("新增站点（手动）", [org], [page])
    case("新增站点（定时）", [org], [page], manual=False)
    case("新增：索引 UA 与登录页", ["www.example.net"], [page])
    case("新增：公开站点不要求登录", ["public.example.com"], [html("<html>welcome</html>")])
    case("新增：未登录", [org], [login])
    for status in (500, 403, 404, 503):
        case(f"新增：状态码 {status}", [org], [html(LOGGED_IN, status)])
    case("新增：没有响应且没有代理", [org], [FAIL])
    case("新增：经代理重试成功", [org], [FAIL, page], **proxy)
    case("新增：代理也失败", [org], [FAIL, FAIL], **proxy)
    case("新增：有代理但直连成功", [org], [page], **proxy)
    case("新增：重定向后登录", [org], [redirect("https://pt.example.org/index.php"), page])
    case("新增：重定向环路", [org], [redirect("https://pt.example.org/")], **proxy)
    case("新增：地址无效", [org], [{"invalid": True}])
    case("不支持的域名", ["unknown.example.edu"], [])
    case("空的索引定义", [org], [], indexers={"example.org": {}})
    case("扩展域名地址", ["alt.example.info"], [page], indexers={"example.info": indexer(
        "扩展站", "https://main.example.org/", ext_domains=[None, "https://other.example.net/", "https://alt.example.info/"])})
    case("地址都不对应时用域名本身", ["alt.example.info"], [page], indexers={"example.info": indexer(
        "扩展站", "https://main.example.org/", ext_domains="https://alt.example.info/")})
    case("索引没有地址", ["alt.example.info"], [page], indexers={"example.info": {"name": "无地址"}})
    for name, blacklist, replies in (
            ("命中", "example.org", []), ("子域命中", "x.test,www.example.org", []), ("完整地址命中", "https://pt.example.org/", []),
            ("带空格不命中", "x.test, example.org", [page]), ("未命中", "example.net", [page]), ("空配置", "", [page])):
        case(f"黑名单：{name}", [org], replies, COOKIECLOUD_BLACKLIST=blacklist)
    case("黑名单不影响已有站点", [org], [login], seed=[row()], COOKIECLOUD_BLACKLIST="example.org")

    case("已有站点连通", [org], [page], seed=[row(rss="https://pt.example.org/rss")])
    case("已有站点连通：没有 RSS", [org], [page], seed=[row()])
    case("已有站点连通：RSS 为空白", [org], [page], seed=[row(rss="  ")])
    case("已有公开站点连通：没有 RSS", [org], [page], seed=[row(public=1)])
    case("已有站点失效：更新 Cookie", [org], [login], seed=[row()])
    case("已有站点没有响应：更新 Cookie", [org], [FAIL], seed=[row(ua="Site-UA/1.0")])
    case("已有站点失效：没有索引定义", [org], [login], seed=[row()], indexers={})
    case("已停用站点：再次新增冲突", [org], [page], seed=[row(is_active=False)])
    case("已停用站点：没有索引定义", [org], [], seed=[row(is_active=False)], indexers={})
    many = [org, "unknown.example.edu", "pt.example.net", "public.example.com"]
    case("多个域名", many, [login, html("", 502), page], seed=[row()])
    case("同名站点与重复域名", [org, "www.example.org", "tracker.example.org"], [page])
    case("开始前停止", many, [], stop_after=0)
    case("处理一个后停止", many, [login], seed=[row()], stop_after=1)
    return out


# ---------------------------------------------------------------------------
# 接口样例
# ---------------------------------------------------------------------------
def api_scenarios() -> list[dict[str, Any]]:
    on: dict[str, Any] = {"COOKIECLOUD_ENABLE_LOCAL": True, "COOKIECLOUD_AUTH_HEADER": None}
    out: list[dict[str, Any]] = []
    json_type = [["content-type", "application/json"]]
    gz = [*json_type, ["content-encoding", "gzip"]]

    def req(method: str, path: str, body: Any = ..., headers: Any = (), **extra: Any) -> dict[str, Any]:
        spec: dict[str, Any] = {"method": method, "path": path, "headers": [list(h) for h in headers], **extra}
        if body is not ...:
            content = body if isinstance(body, bytes) else json.dumps(body, ensure_ascii=False).encode()
            spec["body_hex"] = content.hex()
            spec["headers"] = spec["headers"] or json_type
        return spec

    def case(name: str, requests: list[dict[str, Any]], files: Any = None, **config: Any) -> None:
        out.append({"name": name, "config": {**on, **config}, "files": files or {}, "requests": requests})

    root, update, get = "/cookiecloud/", "/cookiecloud/update", f"/cookiecloud/get/{KEY}"
    good = {"uuid": KEY, "encrypted": "payload"}
    for value in (False, None):
        case(f"未启用（{value}）", [req("GET", root), req("POST", root), req("POST", update, good), req("GET", get), req("POST", get),
                               req("GET", "/cookiecloud/get/a")], COOKIECLOUD_ENABLE_LOCAL=value)
    case("服务说明与方法", [req("GET", root), req("POST", root), req("POST", root, b"not json"), req("PUT", root), req("GET", "/cookiecloud"),
                     req("POST", "/cookiecloud"), req("GET", update), req("DELETE", get), req("GET", "/cookiecloud/get"),
                     req("GET", "/cookiecloud/get/"), req("GET", get + "/"), req("GET", "/cookiecloud/none"), req("GET", root + "?a=1")])
    case("保存并读取", [req("GET", get), req("POST", update, good), req("GET", get), req("POST", update, {**good, "encrypted": "中文\"\\\n\u007f😀"}),
                  req("GET", get), req("POST", update, {**good, "crypto_type": "legacy"}), req("POST", update, {**good, "uuid": "ABC12"})])
    for value in (None, "", "   "):
        case(f"未配置认证头（{value!r}）", [req("POST", update, good)], COOKIECLOUD_AUTH_HEADER=value)
    auth = "X-CookieCloud-Auth"
    case("配置了认证头", [req("POST", update, good), *(req("POST", update, good, [*json_type, [auth, v]]) for v in (
        "wrong", "", "Secret", "secret", " secret ", "secret1")), req("GET", get), req("GET", root), req("POST", get)],
        COOKIECLOUD_AUTH_HEADER=" secret ")
    zipped = gzip.compress(json.dumps(good).encode(), mtime=0)
    half = len(json.dumps(good)) // 2
    members = gzip.compress(json.dumps(good)[:half].encode(), mtime=0) + gzip.compress(json.dumps(good)[half:].encode(), mtime=0)
    case("gzip 请求体", [
        req("POST", update, zipped, gz), req("GET", get), req("POST", update, members, gz), req("POST", update, zipped, json_type),
        req("POST", update, zipped, [*json_type, ["content-encoding", "GZIP"]]),
        req("POST", update, zipped, [*json_type, ["content-encoding", "gzip, deflate"]]),
        req("POST", update, zipped, [*json_type, ["content-encoding", "br"], ["content-encoding", "gzip"]]),
        req("POST", update, good, gz), req("POST", update, zipped[:-6], gz), req("POST", update, zipped[:12], gz),
        req("POST", update, b"", gz), req("POST", get, gzip.compress(b'{"password": "x"}', mtime=0), gz), req("POST", get, b"bad", gz)])
    case("保存：校验", [req("POST", update, body) for body in (
        {}, {"uuid": KEY}, {"encrypted": "x"}, {"uuid": "abcd", "encrypted": ""}, {"uuid": "", "encrypted": "x"}, {"uuid": "ab-de", "encrypted": "x"},
        {"uuid": "../../etc", "encrypted": "x"}, {"uuid": "abcde\n", "encrypted": "x"}, {"uuid": "用户标识符", "encrypted": "x"},
        {"uuid": "用户", "encrypted": "x"}, {"uuid": 12345, "encrypted": 1}, {"uuid": None, "encrypted": None}, {"uuid": ["a"], "encrypted": {"a": 1}},
        None, [], [good], "text", 5, b"", b"{", b'{"uuid": }', b"\xff\xfe\xfd")]
        + [req("POST", update), req("POST", update, good, [["content-type", "text/plain"]]),
           req("POST", update, good, [["content-type", "application/vnd.api+json; charset=utf-8"]]), req("POST", update, good, [["x-none", "1"]])])
    case("读取：路径", [req("GET", f"/cookiecloud/get/{uuid}") for uuid in (
        "a", "abcd", "abcde", "ab-de", "abcde.json", "%E7%94%A8%E6%88%B7%E6%A0%87%E8%AF%86%E7%AC%A6", "..%2F..%2Fsecret", "a%2Fb", "abcde%0A",
        "a" * 300, "%20abcde")])
    decrypted = {"zzz": 1, "cookie_data": {"pt": [cookie("uid", "值", expires=1.5, big=2 ** 60, small=1e-7)]}, "update_time": "now", "aaa": None}
    files = {f"{KEY}.json": json.dumps({"encrypted": pack(decrypted), "extra": 1})}
    case("读取：解密", [req("GET", get), req("POST", get), req("POST", get, b""), req("POST", get, None), req("POST", get, {"password": PASSWORD}),
                  req("POST", get, {"password": "wrong"}), req("POST", get, {"password": ""}), req("POST", get, {"password": PASSWORD, "x": 1}),
                  req("POST", get, {}), req("POST", get, {"password": 5}), req("POST", get, {"password": None}), req("POST", get, []),
                  req("POST", get, b"  "), req("POST", get, b" null "), req("POST", get, b"{"),
                  req("POST", get, {"password": PASSWORD}, [["content-type", "text/plain"]]), req("POST", get, b"null", [["content-type", "text/plain"]]),
                  req("POST", "/cookiecloud/get/a", {"password": 5}), req("POST", "/cookiecloud/get/a", b"{"), req("POST", "/cookiecloud/get/a-bcd"),
                  req("POST", "/cookiecloud/get/other1", {"password": PASSWORD}), req("POST", "/cookiecloud/get/other1", {})], files)
    for name, text in {
        "没有 cookie_data": json.dumps({"encrypted": pack({"a": 1})}), "cookie_data 为 null": json.dumps({"encrypted": pack({"cookie_data": None})}),
        "明文是列表": json.dumps({"encrypted": pack(["cookie_data"])}), "明文是字符串": json.dumps({"encrypted": pack("cookie_data")}),
        "明文是数字": json.dumps({"encrypted": pack(5)}), "密文为空": '{"encrypted": ""}', "密文损坏": '{"encrypted": "AAAA"}',
        "没有密文": "{}", "密文不是字符串": '{"encrypted": 5}', "内容是列表": "[]", "坏 JSON": "{", "空文件": "",
    }.items():
        case(f"文件：{name}", [req("GET", get), req("POST", get, {"password": PASSWORD})], {f"{KEY}.json": text})
    users = [req(method, "/api/v1/site/cookiecloud", user=user) for method in ("GET", "POST") for user in ("admin", "manager", "viewer")]
    case("启动同步任务", [*users, req("GET", "/api/v1/site/reset", user="admin"), req("POST", "/api/v1/site/reset", user="admin"),
                    req("GET", "/api/v1/system/runscheduler?jobid=cookiecloud", user="admin"),
                    req("GET", "/api/v1/system/runscheduler?jobid=other", user="admin"),
                    req("GET", "/api/v1/system/runscheduler?jobid=", user="admin"),
                    req("GET", "/api/v1/system/runscheduler2?jobid=cookiecloud", user="token"),
                    req("GET", "/api/v1/system/runscheduler2?jobid=other", user="token")])
    return out


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _attempt(fn: Any, *args: Any, **kwargs: Any) -> dict[str, Any]:
    try:
        return {"value": fn(*args, **kwargs)}
    except Exception as err:  # noqa: BLE001
        return {"error": type(err).__name__, "message": str(err)}


def _write_files(settings: Any, files: dict[str, str]) -> Path:
    directory = Path(settings.COOKIE_PATH)
    directory.mkdir(parents=True, exist_ok=True)
    for path in directory.iterdir():
        path.unlink()
    for name, text in files.items():
        (directory / name).write_text(text, encoding="utf-8")
    return directory


def _configure(settings: Any, config: dict[str, Any]) -> None:
    for key, value in config.items():
        setattr(settings, key, value)


def child_units(payload_: dict[str, Any]) -> dict[str, Any]:
    settings = access_contract._setup(payload_["python_repo"])  # noqa: SLF001
    from app.adapters.external.cookiecloud import CookieCloudHelper  # noqa: PLC0415
    from app.application.site.protocol import site_domain  # noqa: PLC0415
    from app.foundation.crypto import CryptoJsUtils  # noqa: PLC0415

    http = access_contract._install_http()  # noqa: SLF001
    decrypt = []
    for case in decrypt_inputs():
        result = _attempt(CryptoJsUtils.decrypt, case["encrypted"], case["passphrase"].encode())
        if "value" in result:
            result = {"value": result["value"].hex()}
        decrypt.append({**case, "result": result})
    downloads = []
    for case in download_scenarios():
        _configure(settings, case["config"])
        _write_files(settings, case["files"])
        http.replies, http.requests = list(case["replies"]), []
        result = _attempt(CookieCloudHelper(domain_resolver=site_domain).download)
        if "value" in result:
            cookies, message = result["value"]
            result = {"cookies": None if cookies is None else [list(item) for item in cookies.items()], "message": message}
        downloads.append({**case, "result": result, "requests": http.requests})
    return {"decrypt": decrypt, "downloads": downloads}


def child_sync(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = access_contract.Runtime(payload_)
    settings = runtime.settings
    from app.chain import site as chain_site  # noqa: PLC0415
    from app.db.models.site import Site  # noqa: PLC0415
    from app.startup.composition import site as composition  # noqa: PLC0415

    site_contract._IMPORT[0] = Site.__table__.c.lst_mod_date.default.arg  # noqa: SLF001
    chain_site.configure_site_ports(http=composition._SiteHttpAdapter(), browser=runtime.sites,  # noqa: SLF001
                                    challenge=composition._SiteChallengeAdapter(),  # noqa: SLF001
                                    cookiecloud=composition._SiteCookieCloudAdapter())  # noqa: SLF001
    state: dict[str, Any] = {}

    class Stop:
        @property
        def is_system_stopped(self) -> bool:
            state["checks"] += 1
            return state["stop_after"] is not None and state["checks"] > state["stop_after"]

    chain_site.runtime_stop_state = Stop()  # type: ignore[assignment]
    chain_site.ensure_site_rss = lambda domain, _repository, helper=None: state["rss"].append(domain)  # noqa: ARG005  # type: ignore[assignment]

    class Recorder:
        def send_event(self, event: Any, data: Any) -> None:
            state["events"].append({"event": event.value, "data": data})

        def put(self, message: str, title: str, role: str, level: str) -> None:
            state["messages"].append({"message": message, "title": title, "role": role, "level": level})

    recorder = Recorder()
    chain_class = type("SyncChain", (runtime.site_chain,), {"eventmanager": recorder, "messagehelper": recorder})
    scenarios = []
    for scenario in sync_scenarios():
        runtime.reset(scenario)
        _configure(settings, scenario["config"])
        runtime.sites.indexers = scenario["indexers"]
        state.update(checks=0, stop_after=scenario["stop_after"], rss=[], events=[], messages=[], progress=[])

        def progress(value: float | None = None, text: str | None = None, data: Any = None) -> None:
            state["progress"].append({"value": None if value is None else float(value), "text": text, "data": data})

        result = _attempt(chain_class().sync_cookies, manual=scenario["manual"], progress_callback=progress)
        rows = site_contract._tables(runtime.engine)["site"]  # noqa: SLF001
        scenarios.append({**scenario, "result": result, **{k: state[k] for k in ("progress", "messages", "events", "rss")},
                          "requests": runtime.http.requests, "sites": rows, "statistics": runtime.statistics()})
    runtime.engine.dispose()
    return {"scenarios": scenarios, "site_user_agent": access_contract.SITE_UA, "user_agent": settings.USER_AGENT}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    settings = access_contract._setup(payload_["python_repo"])  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from starlette.exceptions import HTTPException as StarletteHTTPException  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.context import get_background_task_registry  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import site as site_deps  # noqa: PLC0415
    from app.api.endpoints import site as site_endpoint  # noqa: PLC0415
    from app.api.endpoints import system as system_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.api.servcookie import cookie_router  # noqa: PLC0415
    from app.runtime.tasks import TaskRegistry  # noqa: PLC0415

    starts: list[Any] = []
    scheduler = SimpleNamespace(start=lambda job_id, *args, **kwargs: starts.append({"job": job_id, "args": list(args), "kwargs": kwargs}))

    class Inline(TaskRegistry):
        """在调用处直接执行后台函数。"""

        def create_sync(self, function: Any, *args: Any, owner: str, **kwargs: Any) -> Any:  # noqa: ARG002
            return function(*args, **kwargs)

    async def nothing(*_args: Any, **_kwargs: Any) -> Any:
        return SimpleNamespace(success=True, message="")

    site_endpoint.get_scheduler = system_endpoint.get_scheduler = lambda: scheduler
    site_endpoint.get_configured_system_config = lambda: SimpleNamespace(async_set=nothing)

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    for kind in (HTTPException, StarletteHTTPException):
        app.add_exception_handler(kind, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(site_endpoint.router, prefix="/api/v1/site")
    app.include_router(system_endpoint.router, prefix="/api/v1/system")
    app.include_router(cookie_router, prefix="/cookiecloud")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[access.verify_apitoken] = lambda: "token"
    app.dependency_overrides[get_background_task_registry] = Inline
    app.dependency_overrides[site_deps.get_site_mutation_command] = lambda: SimpleNamespace(reset=nothing)
    client = TestClient(app, raise_server_exceptions=False, follow_redirects=False)
    # 客户端默认请求头会改变校验结果，只保留请求自己声明的。
    client.headers.clear()
    scenarios = []
    for scenario in api_scenarios():
        _configure(settings, scenario["config"])
        directory = _write_files(settings, scenario["files"])
        exchanges = []
        for request in scenario["requests"]:
            starts.clear()
            headers = [tuple(h) for h in request["headers"]]
            if "user" in request:
                headers.append(("x-contract-user", request["user"]))
            response = client.request(request["method"], request["path"], headers=headers,
                                      content=bytes.fromhex(request["body_hex"]) if "body_hex" in request else None)
            exchanges.append({"request": request, "response": {
                "status": response.status_code,
                "headers": {h: response.headers[h] for h in ("content-type", "location", "allow") if h in response.headers},
                "text": response.text}, "starts": list(starts),
                "files": {p.name: p.read_text(encoding="utf-8") for p in sorted(directory.iterdir())}})
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges})
    return {"principals": PRINCIPALS, "scenarios": scenarios}


CHILDREN = {"units": child_units, "sync": child_sync, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t66")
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
        output.mkdir(parents=True, exist_ok=True)
        (output / f"{mode}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        print(f"{mode}：{items} 项")

    units = transfer._run_child("units", python_repo)  # noqa: SLF001
    write("units", units, sum(len(v) for v in units.values()))
    sync = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
        "sync", python_repo, {"db_url": url}, env))
    write("sync", sync, len(sync["scenarios"]))
    api = transfer._run_child("api", python_repo)  # noqa: SLF001
    write("api", api, sum(len(s["exchanges"]) for s in api["scenarios"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
