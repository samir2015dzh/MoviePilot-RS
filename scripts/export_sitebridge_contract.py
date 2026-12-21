#!/usr/bin/env python3
"""
从 Python 版导出站点资源辅助进程替身模块的契约（工单 #61）。

在 Python 仓的虚拟环境中运行，只读 Python 仓，不连数据库、不发网络请求（``requests`` 的发送被替换成
记录准备好的请求并返回固定响应）：

    /path/to/MoviePilot/.venv/bin/python scripts/export_sitebridge_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/sitebridge

输出：
- ``string.json``：闭源站点资源扩展经 ``StringUtils`` 调用的站点地址函数（``get_url_domain`` 即
  ``IndexerModule.get_site_domain``，以及 ``get_url_netloc``/``get_url_sld``/``get_url_host``/``get_base_url``）
  在固定输入上的结果。
- ``http.json``：``RequestUtils`` 的构造参数与请求方法组合，记录 ``requests`` 实际发出的方法、地址、请求头与
  请求体；替身 ``RequestUtils`` 在 ``helper/tests`` 里逐条对拍。

样本里的地址、Cookie 与 UA 都是固定测试值，不含真实凭据，也不含资源包里的站点定义。
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_sitebridge_contract.py"


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
    dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())
    return {"sha": sha, "dirty": dirty}


WORKER = r'''
import base64
import json
import sys

python_repo = sys.argv[1]
sys.path.insert(0, python_repo)

import types

import requests

# 索引模块包的 __init__ 导入闭源扩展；导出只用它的静态方法 get_site_domain，这里放一个空壳。
_shell = types.ModuleType("app.application.site.sites")
_shell.SitesHelper = type("SitesHelper", (), {})
sys.modules["app.application.site.sites"] = _shell

from app.adapters.network.http import RequestUtils
from app.foundation.url import base_url, host_label, second_level_label, split_netloc
from app.modules.indexer import IndexerModule

URLS = [
    "", "https://u2.dmhy.org/", "https://u2.dmhy.org", "http://www.u2.dmhy.org/torrents.php",
    "U2.DMHY.ORG", ".u2.dmhy.org", "https://pt.ecust.pp.ua/", "https://pt.gtkpw.xyz/x", "https://pt.gtk.pw",
    "https://audiences.me/", "https://www.hdsky.me/index.php", "https://pt.btschool.club/",
    "https://pt.0ff.cc/", "https://chdbits.co/", "https://p.t-baozi.cc/", "https://pt.agsvpt.cn/",
    "https://a.b.c.d.example.com/", "https://example.com:8443/path?q=1", "example.org", ".example.org",
    "pt.example.org", "http://localhost/", "http://127.0.0.1:8080/", "https://xn--fiq228c.com/",
    "https://totheglory.im/", "https://www.totheglory.im/browse.php?c=M", "https://kp.m-team.cc/",
    "https://api.m-team.io/api/member/profile", "ftp://files.example.com/", "https://", "http://:80/",
    "https://user:pass@private.example.net/", ".", "https://www.", "https://[::1]:8080/",
]

string_cases = []
for url in URLS:
    case = {"url": url}
    for name, func in (
        ("get_url_domain", IndexerModule.get_site_domain),
        ("get_url_netloc", split_netloc),
        ("get_url_sld", second_level_label),
        ("get_url_host", host_label),
        ("get_base_url", base_url),
    ):
        try:
            value = func(url)
            case[name] = list(value) if isinstance(value, tuple) else value
        except Exception as error:  # noqa: BLE001
            case[name] = {"error": type(error).__name__}
    string_cases.append(case)

captured = []


def fake_send(self, request, **kwargs):
    body = request.body
    if isinstance(body, str):
        body = body.encode("utf-8")
    captured.append({
        "method": request.method,
        "url": request.url,
        "headers": [[k, v] for k, v in request.headers.items()],
        "body_b64": base64.b64encode(body).decode() if body else None,
        "send_kwargs": {
            "timeout": kwargs.get("timeout"),
            "verify": kwargs.get("verify"),
            "allow_redirects": kwargs.get("allow_redirects"),
            "proxies": kwargs.get("proxies") or None,
        },
    })
    response = requests.Response()
    response.status_code = 200
    response._content = b'{"ok": true}'
    response.url = request.url
    response.request = request
    return response


requests.Session.send = fake_send
# 环境代理不进契约：替身把 proxies 原样交给主进程
requests.Session.merge_environment_settings = lambda self, url, proxies, stream, verify, cert: {
    "proxies": proxies or {}, "stream": stream, "verify": verify, "cert": cert,
}

CTORS = {
    "ua_default_types": {"ua": " MoviePilot/test ", "cookies": "a=1; b = x=y ;bad; c="},
    "auth_like": {"content_type": None, "accept_type": "application/json", "ua": "UA/1.0", "proxies": None},
    "explicit_headers": {
        "headers": {"Accept": "application/json, text/plain, */*", "User-Agent": "UA/2.0", "x-api-key": "k1"},
        "proxies": {"http": "http://127.0.0.1:7890", "https": "http://127.0.0.1:7890"},
        "timeout": 7,
    },
    "dict_cookies_referer": {"ua": None, "cookies": {"sid": "s1"}, "referer": "https://ref.example/", "verify": True},
    "nothing": {},
}
CALLS = [
    ["post_res", {"url": "https://auth.example/api.php?action=x", "data": {"uid": 123, "passkey": "p", "hash": "h"}, "raise_exception": True}],
    ["post_res", {"url": "https://auth.example/api/member/profile", "raise_exception": True}],
    ["post_res", {"url": "https://auth.example/json", "json": {"a": [1, "二"], "b": None}}],
    ["get_res", {"url": "https://auth.example/q", "params": {"k": "中 文", "n": 2, "l": ["x", "y"]}, "allow_redirects": False}],
    ["get_res", {"url": "https://auth.example/q?x=1", "params": {"y": "2"}, "headers": {"X-Only": "1"}, "cookies": "z=9"}],
    ["request", {"method": "put", "url": "https://auth.example/raw", "data": "raw-text", "timeout": (3, 4)}],
    ["post", {"url": "https://auth.example/form", "data": {"f": "1"}, "cookies": {"c2": "v2"}}],
    ["post_json", {"url": "https://auth.example/pj"}],
    ["get_json", {"url": "https://auth.example/gj", "params": {"p": "1"}}],
    ["delete_res", {"url": "https://auth.example/d", "data": {"x": "1"}}],
]

http_cases = []
for ctor_name, ctor in CTORS.items():
    for method, kwargs in CALLS:
        captured.clear()
        call_kwargs = {key: (tuple(value) if key == "timeout" and isinstance(value, list) else value) for key, value in kwargs.items()}
        utils = RequestUtils(**ctor)
        result = getattr(utils, method)(**call_kwargs)
        http_cases.append({
            "ctor": ctor_name,
            "call": method,
            "kwargs": kwargs,
            "sent": captured[0] if captured else None,
            "result_type": type(result).__name__,
        })

print(json.dumps({"string": string_cases, "http": {"ctors": CTORS, "cases": http_cases}}, ensure_ascii=False))
'''


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True, type=Path)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args()
    repo = args.python_repo.resolve()
    output = subprocess.check_output([sys.executable, "-c", WORKER, str(repo)], cwd=repo, text=True)
    data = json.loads(output.strip().splitlines()[-1])
    meta = {"generator": GENERATOR, "git": _git_provenance(repo), "python": sys.version.split()[0]}
    args.output_dir.mkdir(parents=True, exist_ok=True)
    (args.output_dir / "string.json").write_text(
        json.dumps({"meta": meta, "cases": data["string"]}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )
    (args.output_dir / "http.json").write_text(
        json.dumps({"meta": meta, **data["http"]}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )
    print(f"string: {len(data['string'])} 条，http: {len(data['http']['cases'])} 条")
    return 0


if __name__ == "__main__":
    sys.exit(main())
