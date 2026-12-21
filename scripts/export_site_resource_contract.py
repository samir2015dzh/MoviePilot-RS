#!/usr/bin/env python3
"""
从 Python 版导出站点资源包更新、用户站点认证与站点目录接口契约（工单 #63）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_resource_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/site_resource \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出（全部用合成数据，不含任何真实站点定义；网络请求都由替身应答，不联网）：

- ``units.json``：``compare_version``；``normalize_site_auth_params``、``normalize_site_auth_config``；
  ``ResourceHelper._get_needed_files``（Python 版本标签与系统、架构组合）、``_proxied``（``GITHUB_PROXY`` 前缀）与
  ``proxies``（有镜像前缀时不走全局代理）。
- ``fetch.json``：``ResourceHelper.get_update_info``、``get_download_files``、``download_files`` 在替身
  ``RequestUtils`` 上的场景：每个场景给出配置（``AUTO_UPDATE_RESOURCE``、``GITHUB_PROXY``、``PROXY``、
  ``GITHUB_HEADERS``）、按地址排队的应答（状态码与正文、传输异常、分块流与中途断流），记录结果或异常文案、发出的请求
  （地址、代理、请求头、超时、是否流式）、退避等待秒数与下载文件的摘要。
- ``update.json``：``SiteResourceUpdateManager`` 的操作序列（检查、定时检查、后台下载（同步执行）、请求安装、
  撤销安装、重启前安装后把已加载版本换成目标版本），每步记录状态快照（``to_status``）、动作返回值、暂存目录与站点
  资源目录的文件清单。时间戳写成 ``<now>``，临时根目录写成 ``<root>``。
- ``auth.json``：定时任务 ``user_auth``（``SchedulerReconcileOwner.user_auth``，计数到 30 次后停止）与启动时的
  ``user_auth`` 在替身 ``SitesHelper`` 上的序列：每步记录 ``check_user`` 的调用参数、计数与发出的消息。
- ``api.json``：用 ``TestClient`` 调用 ``app/api/endpoints/site.py`` 中工单 #63 的接口（``GET|POST /site/auth``、
  ``GET /site/supporting``、``GET /site/category/{site_id}``、``GET|POST /site/reset``）：资源包换成合成的
  ``SitesHelper`` 替身，记录状态码、响应体、``check_user`` 的调用、写入的系统配置、触发的定时任务与执行后的站点表。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），一次性库名随机、用完即删。
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_site_resource_contract.py"
SCRIPTS = Path(__file__).resolve().parent
ROOT = "<root>"
NOW = "<now>"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


site_contract = _load("export_site_contract")
transfer = site_contract.transfer


# ---------------------------------------------------------------------------
# 样例
# ---------------------------------------------------------------------------
VERSION_CASES = [
    ("1.0.1", ">", "1.0.0"), ("1.0.0", ">", "1.0.0"), ("1.0", "==", "1.0.0"), ("v1.2.3", ">=", "1.2.3"),
    ("V2.0", "<", "10.0"), ("3.0.11", ">", "3.0.9"), ("3.0.42", ">", "3.0.42"), ("3.0.43", "gt", "3.0.42"),
    ("1.0-beta", "<", "1.0"), ("1.0-rc", ">", "1.0-beta"), ("1.0-stable", "<", "1.0"), ("1.0-dev", "<", "1.0-alpha"),
    ("1.0.0", "le", "1.0.0"), ("1.0.0", "lt", "1.0.0"), ("1.0.0", "eq", "1.0.1"), ("1.0.0", "ge", "0.9.9"),
    ("", ">", "1.0"), ("1.0", ">", ""), ("1.0", "", "1.0"), ("1.0", "~", "1.0"), ("0", ">", "0"),
    ("3.0.42", ">", "0"), ("1.2.3.4", ">", "1.2.3"), ("1..2", ">", "1.1"), (" 1.2 ", "==", "1.2"),
    ("1.2a", ">", "1.2"), ("2026.12.21", ">", "2026.12.3"), ("v3.0.11", ">", "v3.0.11"), ("1-2-3", "==", "1.2.3"),
]

AUTH_SITES = {
    "alpha": {"name": "Alpha", "params": {"uid": {"name": "UID"}, "passkey": {"name": "Passkey"}}},
    "beta": {"name": "Beta", "params": {"uid": {"name": "UID"}}},
    "gamma": {"name": "Gamma", "params": ["uid"]},
    "delta": {"name": "Delta"},
    "eps": "not-a-dict",
}

NORMALIZE_CASES = [
    ("alpha", {"uid": "1", "passkey": "p"}),
    ("alpha", {"ALPHA_UID": "2", "uid": "1"}),
    ("alpha", {"uid": "1", "BETA_UID": "9", "extra": "x"}),
    ("alpha", {"ALPHA_PASSKEY": "pk", "BETA_UID": "9", "GAMMA_UID": "8"}),
    ("alpha", {}),
    ("alpha", None),
    (None, {"uid": "1"}),
    ("", {"uid": "1"}),
    ("beta", {"uid": 12345}),
    ("gamma", {"uid": "1"}),
    ("delta", {"uid": "1"}),
    ("eps", {"uid": "1"}),
    ("zeta", {"uid": "1", "ALPHA_UID": "3"}),
    ("alpha", {"Uid": "1"}),
]

CONFIG_CASES = [
    None, {}, {"site": "alpha", "params": {"uid": "1"}}, {"site": "alpha"}, {"site": 1, "params": {"uid": "1"}},
    {"site": "alpha", "params": "x"}, {"site": "beta", "params": {"uid": "1", "ALPHA_UID": "2"}, "extra": True},
    {"site": "zeta", "params": {"uid": "1"}},
]

NEEDED_FILES = [
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "Linux", "machine": "x86_64"},
    {"major": 3, "minor": 14, "gil_disabled": 1, "system": "Linux", "machine": "x86_64"},
    {"major": 3, "minor": 14, "gil_disabled": 0, "system": "Linux", "machine": "AMD64"},
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "Linux", "machine": "aarch64"},
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "Linux", "machine": "ARM64"},
    {"major": 3, "minor": 13, "gil_disabled": None, "system": "Linux", "machine": "armv7l"},
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "Darwin", "machine": "arm64"},
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "Windows", "machine": "AMD64"},
    {"major": 3, "minor": 14, "gil_disabled": None, "system": "FreeBSD", "machine": "amd64"},
]

PROXY_CASES = [None, "", "  ", "https://ghproxy.example.org/", "ghproxy.example.org", "http://mirror.example.org/gh",
               " https://ghproxy.example.org "]

PROXY = {"http": "http://127.0.0.1:7890", "https": "http://127.0.0.1:7890"}
HEADERS = {"Accept": "application/vnd.github.v3+json", "Authorization": "Bearer ghp_contract"}
MANIFEST_URL = "https://raw.githubusercontent.com/jxxghp/MoviePilot-Resources/main/package.v3.json"
FILES_API = "https://api.github.com/repos/jxxghp/MoviePilot-Resources/contents/resources.v3"
DATA_FILE = "user.sites.v3.bin"
NATIVE_FILE = "sites.cpython-314-x86_64-linux-gnu.so"
TARGET = "app/application/site"
DOWNLOAD_BASE = "https://raw.githubusercontent.com/jxxghp/MoviePilot-Resources/main/resources.v3/"
DATA_BYTES = "合成站点数据 v3".encode() * 7
NATIVE_BYTES = b"\x7fELF-synthetic-extension-" * 11
NATIVE_BYTES_OLD = b"\x7fELF-old-extension"


def entry(name: str, kind: str, version: str, **extra: Any) -> dict[str, Any]:
    return {name: {"type": kind, "version": version, "target": TARGET, "platform": "Linux", **extra}}


def manifest(auth: str = "3.0.12", sites: str = "3.0.43", package: str = "3.2.0", **extra: Any) -> dict[str, Any]:
    resources = {**entry(DATA_FILE, "sites", sites, platform=None), **entry(NATIVE_FILE, "auth", auth),
                 **entry("sites.cp314-win_amd64.pyd", "auth", auth, platform="Windows")}
    resources.update(extra.pop("resources", {}))
    return {"version": package, "resources": resources, **extra}


def ok(body: Any, status: int = 200) -> dict[str, Any]:
    return {"status": status, "body": body if isinstance(body, str) else json.dumps(body, ensure_ascii=False)}


def raise_(name: str, message: str) -> dict[str, Any]:
    return {"raise": name, "message": message}


def files_listing(*names: str, sizes: dict[str, int] | None = None, url: bool = True) -> list[dict[str, Any]]:
    sizes = sizes or {}
    listing = [{"name": "README.md", "download_url": DOWNLOAD_BASE + "README.md", "size": 10}, "junk"]
    for name in names:
        item: dict[str, Any] = {"name": name, "size": sizes.get(name, len(_content(name)))}
        if url:
            item["download_url"] = DOWNLOAD_BASE + name
        listing.append(item)
    return listing


def _content(name: str) -> bytes:
    return DATA_BYTES if name == DATA_FILE else NATIVE_BYTES


def stream(name: str, chunks: int = 3, **extra: Any) -> dict[str, Any]:
    data = _content(name)
    size = max(1, len(data) // chunks + 1)
    return {"status": 200, "chunks": [data[i:i + size].hex() for i in range(0, len(data), size)], **extra}


BASE_SETTINGS = {"AUTO_UPDATE_RESOURCE": True, "GITHUB_PROXY": "", "PROXY": PROXY, "GITHUB_HEADERS": HEADERS}


def fetch_scenarios() -> list[dict[str, Any]]:
    def sc(name: str, op: str, routes: dict[str, list[dict[str, Any]]], settings: dict[str, Any] | None = None,
           **extra: Any) -> dict[str, Any]:
        return {"name": name, "op": op, "settings": {**BASE_SETTINGS, **(settings or {})}, "routes": routes,
                "versions": extra.pop("versions", ["3.0.11", "3.0.42"]), **extra}

    m = MANIFEST_URL
    info = {"package_version": "3.2.0", "auth_version": "3.0.12", "indexer_version": "3.0.43",
            "files": [{"name": DATA_FILE, "type": "indexer", "version": "3.0.43", "target": TARGET},
                      {"name": NATIVE_FILE, "type": "auth", "version": "3.0.12", "target": TARGET}]}
    both = [stream(DATA_FILE), stream(NATIVE_FILE)]
    return [
        sc("disabled", "info", {m: [ok(manifest())]}, {"AUTO_UPDATE_RESOURCE": False}),
        sc("up_to_date", "info", {m: [ok(manifest("3.0.11", "3.0.42"))]}),
        sc("auth_newer", "info", {m: [ok(manifest("3.0.12", "3.0.42"))]}),
        sc("both_newer", "info", {m: [ok(manifest())]}),
        sc("older_remote", "info", {m: [ok(manifest("3.0.10", "3.0.41"))]}),
        sc("fresh_install", "info", {m: [ok(manifest())]}, versions=["0", "0"]),
        sc("empty_versions", "info", {m: [ok(manifest())]}, versions=["", None]),
        sc("prefixed_versions", "info", {m: [ok(manifest("v3.0.12", "3.0.42.1"))]}),
        sc("missing_native", "info", {m: [ok({"version": "3.2.0", "resources": entry(DATA_FILE, "sites", "3.0.43")})]}),
        sc("unknown_type", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "plugin", "1.0")))]}),
        sc("platform_mismatch", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "auth", "3.0.12",
                                                                         platform="MacOS")))]}),
        sc("unsafe_target", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "auth", "3.0.12",
                                                                     target="app/../etc")))]}),
        sc("target_dot_slash", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "auth", "3.0.12",
                                                                        target="./app/application/site/")))]}),
        sc("missing_version", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "auth", "  ")))]}),
        sc("numeric_version", "info", {m: [ok(manifest(resources=entry(NATIVE_FILE, "auth", 4)))]}),
        sc("not_object", "info", {m: [ok([1, 2])]}),
        sc("resources_null", "info", {m: [ok({"version": "1", "resources": None})]}),
        sc("invalid_json", "info", {m: [ok("{not json")]}),
        sc("http_503_exhausted", "info", {m: [ok("", 503), ok("", 502), ok("", 500)]}),
        sc("http_404", "info", {m: [ok("Not Found", 404)]}),
        sc("http_429_then_ok", "info", {m: [ok("", 429), ok(manifest())]}),
        sc("connection_then_ok", "info", {m: [raise_("ConnectionError", "连接被拒绝"), ok(manifest())]}),
        sc("timeout_exhausted", "info", {m: [raise_("ReadTimeout", "读取超时")] * 3}),
        sc("non_retryable_error", "info", {m: [raise_("InvalidURL", "地址无效")]}),
        sc("github_proxy", "info", {"http://ghproxy.example.org/" + m: [ok(manifest())]},
           {"GITHUB_PROXY": "ghproxy.example.org"}),
        sc("no_proxy_configured", "info", {m: [ok(manifest())]}, {"PROXY": None, "GITHUB_HEADERS": {}}),
        sc("files_ok", "files", {FILES_API: [ok(files_listing(DATA_FILE, NATIVE_FILE))]}, info=info),
        sc("files_missing_url", "files", {FILES_API: [ok(files_listing(DATA_FILE, NATIVE_FILE, url=False))]},
           info=info),
        sc("files_missing_entry", "files", {FILES_API: [ok(files_listing(DATA_FILE))]}, info=info),
        sc("files_github_proxy_ignored", "files", {FILES_API: [ok(files_listing(DATA_FILE, NATIVE_FILE))]},
           {"GITHUB_PROXY": "https://ghproxy.example.org/"}, info=info),
        sc("files_retry", "files", {FILES_API: [ok("", 500), ok(files_listing(DATA_FILE, NATIVE_FILE))]}, info=info),
        sc("download_ok", "download", {DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE)],
                                       DOWNLOAD_BASE + NATIVE_FILE: [stream(NATIVE_FILE, 1)]},
           files=[{**f, "download_url": DOWNLOAD_BASE + f["name"], "size": len(_content(f["name"]))}
                  for f in info["files"]]),
        sc("download_unknown_size", "download", {DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE)]},
           files=[{**info["files"][0], "download_url": DOWNLOAD_BASE + DATA_FILE, "size": 0}]),
        sc("download_length_mismatch_then_ok", "download",
           {DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE, truncate=5), stream(DATA_FILE)]},
           files=[{**info["files"][0], "download_url": DOWNLOAD_BASE + DATA_FILE, "size": len(DATA_BYTES)}]),
        sc("download_broken_stream_exhausted", "download",
           {DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE, fail_after=1)] * 3},
           files=[{**info["files"][0], "download_url": DOWNLOAD_BASE + DATA_FILE, "size": len(DATA_BYTES)}]),
        sc("download_http_403", "download", {DOWNLOAD_BASE + DATA_FILE: [ok("denied", 403)]},
           files=[{**info["files"][0], "download_url": DOWNLOAD_BASE + DATA_FILE, "size": 9}]),
        sc("download_unsafe_name", "download", {}, files=[{"name": "../evil.so", "type": "auth", "version": "1",
                                                           "download_url": DOWNLOAD_BASE + "x", "size": 1}]),
        sc("download_github_proxy", "download",
           {"https://ghproxy.example.org/" + DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE)]},
           {"GITHUB_PROXY": "https://ghproxy.example.org"},
           files=[{**info["files"][0], "download_url": DOWNLOAD_BASE + DATA_FILE, "size": len(DATA_BYTES)}]),
        sc("download_second_fails", "download", {DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE)],
                                                 DOWNLOAD_BASE + NATIVE_FILE: [ok("", 404)]},
           files=[{**f, "download_url": DOWNLOAD_BASE + f["name"], "size": len(_content(f["name"]))}
                  for f in info["files"]]),
    ]


def _download_routes(native: bytes | None = None) -> dict[str, list[dict[str, Any]]]:
    return {FILES_API: [ok(files_listing(DATA_FILE, NATIVE_FILE))] * 4,
            DOWNLOAD_BASE + DATA_FILE: [stream(DATA_FILE)] * 4,
            DOWNLOAD_BASE + NATIVE_FILE: [stream(NATIVE_FILE)] * 4 if native is None else
            [{"status": 200, "chunks": [native.hex()]}] * 4}


def update_scenarios() -> list[dict[str, Any]]:
    """每步：``op`` 为 status/check/check_manual/check_scheduled/download/install/cancel/apply/set_versions/
    set_settings/set_routes/corrupt/state_file/restart（新进程，下载标记清空）。"""
    m = MANIFEST_URL
    full = {m: [ok(manifest())] * 6, **_download_routes()}
    return [
        {"name": "happy_path", "routes": full, "steps": [
            {"op": "status"}, {"op": "check"}, {"op": "download"}, {"op": "status"}, {"op": "install"},
            {"op": "apply"}, {"op": "set_versions", "versions": ["3.0.12", "3.0.43"]}, {"op": "status"}]},
        {"name": "up_to_date", "versions": ["3.0.12", "3.0.43"], "routes": {m: [ok(manifest())] * 2},
         "steps": [{"op": "check"}, {"op": "download"}, {"op": "install"}]},
        {"name": "check_failure", "routes": {m: [ok("", 503)] * 3}, "steps": [{"op": "check"}, {"op": "status"}]},
        {"name": "scheduled_disabled", "settings": {"AUTO_UPDATE_RESOURCE": False}, "routes": {m: [ok(manifest())]},
         "steps": [{"op": "check_scheduled"}, {"op": "set_settings", "settings": {"AUTO_UPDATE_RESOURCE": True}},
                   {"op": "check_scheduled"}]},
        {"name": "manual_check_disabled", "settings": {"AUTO_UPDATE_RESOURCE": False},
         "routes": {m: [ok(manifest())]}, "steps": [{"op": "check_manual"}, {"op": "download"}]},
        {"name": "download_failure", "routes": {m: [ok(manifest())] * 3, FILES_API: [ok("", 404)]},
         "steps": [{"op": "download"}, {"op": "status"}, {"op": "install"},
                   {"op": "set_routes", "routes": {m: [ok(manifest())], **_download_routes()}},
                   {"op": "download"}]},
        {"name": "install_before_download", "routes": {m: [ok(manifest())]},
         "steps": [{"op": "install"}, {"op": "check"}, {"op": "install"}]},
        {"name": "ready_skip_scheduled_refresh_manual", "routes": {
            m: [ok(manifest()), ok(manifest(package="3.2.1", auth="3.0.13")),
                ok(manifest(package="3.2.1", auth="3.0.13"))], **_download_routes()},
         "steps": [{"op": "download"}, {"op": "check"}, {"op": "check_manual"}, {"op": "status"},
                   {"op": "download"}, {"op": "status"}]},
        {"name": "ready_manual_same_version", "routes": {m: [ok(manifest())] * 3, **_download_routes()},
         "steps": [{"op": "download"}, {"op": "check_manual"}, {"op": "status"}]},
        {"name": "cancel_install", "routes": full, "steps": [
            {"op": "download"}, {"op": "install"}, {"op": "cancel", "reason": "重启失败：测试"}, {"op": "status"},
            {"op": "install"}, {"op": "status"}]},
        {"name": "tampered_before_install", "routes": full, "steps": [
            {"op": "download"}, {"op": "corrupt", "file": NATIVE_FILE}, {"op": "install"}, {"op": "status"}]},
        {"name": "tampered_before_apply", "routes": full, "steps": [
            {"op": "download"}, {"op": "install"}, {"op": "corrupt", "file": DATA_FILE}, {"op": "apply"},
            {"op": "status"}]},
        {"name": "interrupted_download", "routes": {m: [ok(manifest())] * 2},
         "steps": [{"op": "state_file", "state": {"state": "downloading", "version": "3.2.0", "downloaded_bytes": 5,
                                                   "total_bytes": 10}}, {"op": "restart"}, {"op": "status"}]},
        {"name": "restart_restores_ready", "routes": {m: [ok(manifest())] * 3, **_download_routes()},
         "steps": [{"op": "download"}, {"op": "restart"}, {"op": "status"}, {"op": "check"}, {"op": "status"}]},
        {"name": "available_restores_prepared", "routes": {m: [ok(manifest())] * 4, **_download_routes()},
         "steps": [{"op": "download"}, {"op": "state_file", "state": {"state": "available", "version": "3.2.0",
                                                                      "auth_version": "3.0.12",
                                                                      "indexer_version": "3.0.43",
                                                                      "can_update": True}},
                   {"op": "status"}]},
        {"name": "applied_externally", "routes": full, "steps": [
            {"op": "download"}, {"op": "set_versions", "versions": ["3.0.12", "3.0.43"]}, {"op": "status"}]},
        {"name": "corrupt_state_file", "routes": {m: [ok(manifest())]},
         "steps": [{"op": "state_file", "raw": "{broken"}, {"op": "status"}, {"op": "check"}]},
        {"name": "state_file_unknown_fields", "routes": {},
         "steps": [{"op": "state_file", "state": {"state": "idle", "error": "旧错误", "extra": 1,
                                                   "progress": 99, "current_auth_version": "9"}},
                   {"op": "status"}]},
        {"name": "old_native_replaced", "site_dir": {"sites.cpython-313-x86_64-linux-gnu.so": NATIVE_BYTES_OLD.hex(),
                                                     "sites.cpython-314-x86_64-linux-gnu.so": NATIVE_BYTES_OLD.hex(),
                                                     "sites.pyi": b"stub".hex(), "user.sites.v3.bin": b"old".hex(),
                                                     "__init__.py": b"".hex()},
         "routes": full, "steps": [{"op": "download"}, {"op": "install"}, {"op": "apply"}]},
    ]


def auth_scenarios() -> list[dict[str, Any]]:
    """``user_auth`` 定时任务与启动认证的序列：``helper`` 给替身的认证等级与 ``check_user`` 应答队列。"""
    stored = {"site": "alpha", "params": {"uid": "1", "BETA_UID": "9"}}
    return [
        {"name": "already_authenticated", "mode": "job", "auth_level": 2, "stored": stored, "steps": 2,
         "replies": []},
        {"name": "stored_params_success", "mode": "job", "auth_level": 1, "stored": stored, "steps": 2,
         "replies": [[True, "Alpha"]]},
        {"name": "auth_site_env", "mode": "job", "auth_level": 1, "stored": stored, "auth_site": "alpha",
         "steps": 1, "replies": [[True, "Alpha"]]},
        {"name": "no_stored_params", "mode": "job", "auth_level": 1, "stored": None, "steps": 1,
         "replies": [[False, "未配置认证"]]},
        {"name": "invalid_stored_params", "mode": "job", "auth_level": 1, "stored": {"site": 1, "params": {}},
         "steps": 1, "replies": [[False, "未配置认证"]]},
        {"name": "failures_until_limit", "mode": "job", "auth_level": 1, "stored": stored, "steps": 34,
         "replies": [[False, "认证失败"]] * 40},
        {"name": "failure_then_success_resets", "mode": "job", "auth_level": 1, "stored": stored, "steps": 4,
         "replies": [[False, "认证失败"], [False, "认证失败"], [True, "Alpha"], [True, "Alpha"]],
         "reset_level_after_success": True},
        {"name": "startup_authenticated", "mode": "startup", "auth_level": 2, "stored": stored, "steps": 1,
         "replies": []},
        {"name": "startup_stored", "mode": "startup", "auth_level": 1, "stored": stored, "steps": 1,
         "replies": [[False, "认证失败"]]},
        {"name": "startup_auth_site", "mode": "startup", "auth_level": 1, "stored": stored, "auth_site": "beta",
         "steps": 1, "replies": [[True, "Beta"]]},
    ]


SITES = [
    site_contract.site(1, "站点甲", "alpha.test", "https://www.alpha.test/", cookie="c=1"),
    site_contract.site(2, "U2", "u2.dmhy.org", "https://u2.dmhy.org/"),
    site_contract.site(3, "无域名", None, "https://nodomain.test/"),
    site_contract.site(4, "未支持", "unknown.test", "https://unknown.test/"),
    site_contract.site(5, "非字典分类", "flat.test", "https://flat.test/"),
    site_contract.site(6, "分类缺失", "nocat.test", "https://nocat.test/"),
]

INDEXERS = {
    "alpha.test": {"id": "alpha", "name": "Alpha", "domain": "https://www.alpha.test/", "category": {
        "field": "cat", "delimiter": "&", "param": {"x": 1},
        "movie": [{"id": 401, "cat": "Movies", "desc": "电影"}, {"id": "402", "cat": "Movies/HD", "desc": "高清"}],
        "tv": [{"id": 402, "cat": "TV", "desc": "剧集"}, {"id": "402", "cat": "Movies/HD", "desc": "高清"},
               {"id": "a1", "cat": "Anime", "desc": "动漫"}, "junk", {"id": 401, "cat": "Movies", "desc": "电影"}],
    }},
    "u2.dmhy.org": {"id": "u2", "name": "U2", "domain": "https://u2.dmhy.org/", "category": {
        "movie": [{"id": 1, "cat": "BDMV"}], "tv": [{"cat": "无标识"}, {"id": None, "desc": None}]}},
    "flat.test": {"id": "flat", "name": "Flat", "category": ["a", "b"]},
    "nocat.test": {"id": "nocat", "name": "NoCat"},
}

INDEXSITES = {"alpha.test": {"id": "alpha", "name": "Alpha", "url": "https://www.alpha.test/", "public": False},
              "u2.dmhy.org": {"id": "u2", "name": "U2", "url": "https://u2.dmhy.org/", "public": False}}


def api_requests() -> list[dict[str, Any]]:
    def req(method: str, path: str, user: str = "admin", **extra: Any) -> dict[str, Any]:
        return {"method": method, "path": path, "user": user, **extra}

    seed = site_contract._rows_sql("site", SITES)  # noqa: SLF001
    return [
        {"name": "catalog", "seed": seed, "auth_level": 2, "system_config": {}, "requests": [
            req("GET", "/site/auth"), req("GET", "/site/auth", "viewer"), req("GET", "/site/supporting"),
            req("GET", "/site/supporting", "manager"), req("GET", "/site/category/1"),
            req("GET", "/site/category/1", "viewer", query={"page": "1", "count": "1"}),
            req("GET", "/site/category/2"), req("GET", "/site/category/3"), req("GET", "/site/category/4"),
            req("GET", "/site/category/5"), req("GET", "/site/category/6"), req("GET", "/site/category/99"),
            req("GET", "/site/category/abc"),
        ]},
        {"name": "catalog_unauthenticated", "seed": seed, "auth_level": 1, "system_config": {}, "requests": [
            req("GET", "/site/category/1"), req("GET", "/site/auth"), req("GET", "/site/supporting"),
        ]},
        {"name": "auth", "seed": seed, "auth_level": 1, "system_config": {"UserSiteAuthParams": {"site": "beta"}},
         "check_user": [[False, "认证失败：参数错误"], [True, "Alpha"], [True, "Beta"]], "requests": [
            req("POST", "/site/auth", body={}), req("POST", "/site/auth", body={"site": "alpha"}),
            req("POST", "/site/auth", body={"site": "alpha", "params": {}}),
            req("POST", "/site/auth", body={"params": {"uid": "1"}}),
            req("POST", "/site/auth", body={"site": "alpha", "params": {"uid": "1", "BETA_UID": "9"}}),
            req("POST", "/site/auth", body={"site": "alpha", "params": {"uid": 100, "passkey": "pk"}}),
            req("POST", "/site/auth", body={"site": "zeta", "params": {"uid": "1"}}),
            req("POST", "/site/auth", "manager", body={"site": "alpha", "params": {"uid": "1"}}),
            req("POST", "/site/auth", body={"site": "alpha", "params": {"uid": [1]}}),
            req("POST", "/site/auth", raw="{bad"),
        ]},
        {"name": "reset", "seed": seed, "auth_level": 2,
         "system_config": {"IndexerSites": [1, 2], "RssSites": [2], "Other": 1}, "requests": [
             req("POST", "/site/reset", "manager"), req("POST", "/site/reset"), req("GET", "/site/reset"),
         ]},
    ]


PRINCIPALS = site_contract.PRINCIPALS


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _error(err: BaseException) -> dict[str, Any]:
    return {"error": type(err).__name__, "message": str(err)}


def _setup(python_repo: str, system_config: dict[str, Any], overrides: dict[str, Any]) -> None:
    site_contract._setup(python_repo, system_config)  # noqa: SLF001
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    base: dict[str, Any] = {"FS_PROXY_ENABLED": False}

    def provider(key: str, *default: Any) -> Any:
        if key in overrides:
            return overrides[key]
        if key in base:
            return base[key]
        return getattr(settings, key)

    configure_runtime_setting_provider(provider)


def child_units(payload_: dict[str, Any]) -> dict[str, Any]:
    overrides: dict[str, Any] = {}
    _setup(payload_["python_repo"], {}, overrides)
    import platform  # noqa: PLC0415
    import sysconfig  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app.adapters.system import resource  # noqa: PLC0415
    from app.application.site.auth import normalize_site_auth_config, normalize_site_auth_params  # noqa: PLC0415
    from app.foundation.version import compare_version  # noqa: PLC0415

    versions = [{"source": s, "op": o, "target": t, "result": compare_version(s, o, t)} for s, o, t in VERSION_CASES]
    params = [{"site": s, "params": p, "auth_sites": AUTH_SITES,
               "result": normalize_site_auth_params(s, p, AUTH_SITES)} for s, p in NORMALIZE_CASES]
    params.append({"site": "alpha", "params": {"uid": "1"}, "auth_sites": None,
                   "result": normalize_site_auth_params("alpha", {"uid": "1"}, None)})  # type: ignore[arg-type]
    configs = [{"config": c, "auth_sites": AUTH_SITES, "result": normalize_site_auth_config(c, AUTH_SITES)}
               for c in CONFIG_CASES]

    needed = []
    original = (sys.version_info, sysconfig.get_config_var, platform.system, platform.machine)
    for case in NEEDED_FILES:
        sys.version_info = SimpleNamespace(major=case["major"], minor=case["minor"])  # type: ignore[assignment]
        sysconfig.get_config_var = lambda name, c=case: c["gil_disabled"] if name == "Py_GIL_DISABLED" else None
        platform.system = lambda c=case: c["system"]  # type: ignore[assignment]
        platform.machine = lambda c=case: c["machine"]  # type: ignore[assignment]
        try:
            needed.append({**case, "files": resource.ResourceHelper._get_needed_files()})  # noqa: SLF001
        finally:
            sys.version_info, sysconfig.get_config_var, platform.system, platform.machine = original  # type: ignore
    proxied = []
    for value in PROXY_CASES:
        overrides.update({"GITHUB_PROXY": value, "PROXY": PROXY})
        helper = resource.ResourceHelper()
        proxied.append({"github_proxy": value, "url": helper._proxied(MANIFEST_URL),  # noqa: SLF001
                        "proxies": helper.proxies})
    return {"compare_version": versions, "normalize_params": params, "normalize_config": configs,
            "needed_files": needed, "proxied": proxied, "proxy": PROXY}


class _Routes:
    """按地址排队的替身应答；每次请求取队首，最后一个应答不重复使用。"""

    def __init__(self, routes: dict[str, list[dict[str, Any]]]) -> None:
        self.routes = {url: list(items) for url, items in routes.items()}
        self.requests: list[dict[str, Any]] = []

    def take(self, url: str) -> dict[str, Any]:
        queue = self.routes.get(url) or []
        if not queue:
            return {"status": 599, "body": "no route"}
        return queue.pop(0)


def _install_fake_http(resource: Any, routes: _Routes) -> None:
    import requests  # noqa: PLC0415

    classes = {"ConnectionError": requests.exceptions.ConnectionError, "ReadTimeout": requests.exceptions.ReadTimeout,
               "ChunkedEncodingError": requests.exceptions.ChunkedEncodingError,
               "InvalidURL": requests.exceptions.InvalidURL}

    class FakeResponse:
        def __init__(self, spec: dict[str, Any]) -> None:
            self.status_code = spec["status"]
            self.spec = spec

        @property
        def text(self) -> str:
            return self.spec.get("body", "")

        def json(self) -> Any:
            return json.loads(self.text)

        def close(self) -> None:
            pass

        def iter_content(self, chunk_size: int = 1) -> Any:
            del chunk_size
            chunks = [bytes.fromhex(c) for c in self.spec.get("chunks", [])]
            if self.spec.get("truncate"):
                chunks = chunks[:-1] + [chunks[-1][: -self.spec["truncate"]]]
            for index, chunk in enumerate(chunks):
                if self.spec.get("fail_after") is not None and index >= self.spec["fail_after"]:
                    raise requests.exceptions.ChunkedEncodingError("连接中断")
                yield chunk
            yield b""

        def __enter__(self) -> "FakeResponse":
            return self

        def __exit__(self, *exc: Any) -> None:
            pass

    class FakeRequestUtils:
        def __init__(self, proxies: Any = None, headers: Any = None, timeout: Any = None, **kwargs: Any) -> None:
            assert not kwargs, kwargs
            self.options = {"proxies": proxies, "headers": dict(headers or {}), "timeout": timeout}

        def _respond(self, url: str, stream: bool) -> FakeResponse:
            routes.requests.append({"url": url, "stream": stream, **self.options})
            spec = routes.take(url)
            if "raise" in spec:
                raise classes[spec["raise"]](spec["message"])
            return FakeResponse(spec)

        def get_res(self, url: str, raise_exception: bool = False) -> FakeResponse:
            assert raise_exception
            return self._respond(url, False)

        def get_stream(self, url: str, raise_exception: bool = False) -> FakeResponse:
            assert raise_exception
            return self._respond(url, True)

    resource.RequestUtils = FakeRequestUtils


def child_fetch(payload_: dict[str, Any]) -> dict[str, Any]:
    overrides: dict[str, Any] = {}
    _setup(payload_["python_repo"], {}, overrides)
    from app.adapters.system import resource  # noqa: PLC0415

    sleeps: list[float] = []
    resource.time.sleep = sleeps.append  # type: ignore[assignment]
    resource.ResourceHelper._get_needed_files = classmethod(  # type: ignore[assignment]  # noqa: SLF001
        lambda cls: [DATA_FILE, NATIVE_FILE])
    resource.SystemUtils.platform = staticmethod(lambda: "Linux")  # type: ignore[assignment]
    resource.SystemUtils.is_frozen = staticmethod(lambda: False)  # type: ignore[assignment]
    scenarios = []
    for scenario in fetch_scenarios():
        overrides.clear()
        overrides.update(scenario["settings"])
        routes = _Routes(scenario["routes"])
        _install_fake_http(resource, routes)
        sleeps.clear()
        auth, indexer = scenario["versions"]
        resource.configure_resource_version_provider(lambda a=auth, i=indexer: (a, i))
        helper = resource.ResourceHelper()
        progress: list[list[int]] = []
        outcome: dict[str, Any]
        tmp = tempfile.mkdtemp(prefix="mp63f-")
        try:
            if scenario["op"] == "info":
                kwargs = {} if scenario["name"] != "empty_versions" else {"auth_version": auth,
                                                                            "indexer_version": indexer}
                outcome = {"result": helper.get_update_info(**kwargs)}
            elif scenario["op"] == "files":
                outcome = {"result": helper.get_download_files(scenario["info"])}
            else:
                prepared = helper.download_files(scenario["files"], Path(tmp) / "dl",
                                                 lambda delta, total: progress.append([delta, total]))
                files = sorted(p.name for p in (Path(tmp) / "dl").iterdir())
                outcome = {"result": [{**item, "path": item["path"].replace(tmp, ROOT)} for item in prepared],
                           "listed": files}
        except Exception as error:  # noqa: BLE001
            outcome = {"exception": _error(error)}
            if (Path(tmp) / "dl").is_dir():
                outcome["listed"] = sorted(p.name for p in (Path(tmp) / "dl").iterdir())
        finally:
            shutil.rmtree(tmp)
        scenarios.append({**scenario, **outcome, "requests": routes.requests, "sleeps": list(sleeps),
                          "progress": progress})
    return {"manifest_url": MANIFEST_URL, "files_api": FILES_API, "needed_files": [DATA_FILE, NATIVE_FILE],
            "target": TARGET, "scenarios": scenarios,
            "content": {DATA_FILE: hashlib.sha256(DATA_BYTES).hexdigest(),
                        NATIVE_FILE: hashlib.sha256(NATIVE_BYTES).hexdigest()}}


def _listing(path: Path) -> dict[str, str]:
    if not path.is_dir():
        return {}
    return {str(p.relative_to(path)): hashlib.sha256(p.read_bytes()).hexdigest()[:16]
            for p in sorted(path.rglob("*")) if p.is_file()}


def _mask(value: Any, tmp: str) -> Any:
    if isinstance(value, dict):
        return {k: (NOW if k in {"checked_at", "prepared_at"} and v else _mask(v, tmp)) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_mask(v, tmp) for v in value]
    if isinstance(value, str):
        return value.replace(tmp, ROOT)
    return value


def _state_file(path: Path, tmp: str) -> Any:
    if not path.is_file():
        return None
    text = path.read_text(encoding="utf-8")
    try:
        return _mask(json.loads(text), tmp)
    except json.JSONDecodeError:
        return {"raw": text}


def child_update(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    overrides: dict[str, Any] = {}
    _setup(payload_["python_repo"], {}, overrides)
    from app.adapters.system import resource, update  # noqa: PLC0415
    from app.foundation.singleton import SingletonClass  # noqa: PLC0415

    sleeps: list[float] = []
    resource.time.sleep = sleeps.append  # type: ignore[assignment]
    resource.ResourceHelper._get_needed_files = classmethod(  # type: ignore[assignment]  # noqa: SLF001
        lambda cls: [DATA_FILE, NATIVE_FILE])
    resource.SystemUtils.platform = staticmethod(lambda: "Linux")  # type: ignore[assignment]
    resource.SystemUtils.is_frozen = staticmethod(lambda: False)  # type: ignore[assignment]

    class SyncThread:
        def submit(self, fn: Any, *args: Any, **kwargs: Any) -> None:
            fn(*args, **kwargs)

    update.ThreadHelper = SyncThread  # type: ignore[assignment]
    scenarios = []
    for scenario in update_scenarios():
        tmp = tempfile.mkdtemp(prefix="mp63u-")
        try:
            temp_path = Path(tmp) / "temp"
            root_path = Path(tmp) / "root"
            site_dir = root_path / "app" / "application" / "site"
            site_dir.mkdir(parents=True)
            for name, data in (scenario.get("site_dir") or {"sites.pyi": b"stub".hex()}).items():
                (site_dir / name).write_bytes(bytes.fromhex(data))
            overrides.clear()
            overrides.update({**BASE_SETTINGS, **scenario.get("settings", {}), "TEMP_PATH": temp_path,
                              "ROOT_PATH": root_path})
            routes = _Routes(scenario["routes"])
            _install_fake_http(resource, routes)
            versions = list(scenario.get("versions", ["3.0.11", "3.0.42"]))
            resource.configure_resource_version_provider(lambda: (versions[0], versions[1]))
            SingletonClass._instances.pop(update.SiteResourceUpdateManager, None)  # noqa: SLF001
            manager = update.SiteResourceUpdateManager()
            steps = []
            for step in scenario["steps"]:
                op = step["op"]
                returned: Any = None
                sleeps.clear()
                if op == "status":
                    pass
                elif op == "check":
                    manager.check()
                elif op == "check_manual":
                    manager.check(refresh_ready=True)
                elif op == "check_scheduled":
                    manager.check_scheduled()
                elif op == "download":
                    manager.start_download()
                elif op == "install":
                    returned = list(manager.request_install())
                elif op == "cancel":
                    manager.cancel_install(step["reason"])
                elif op == "apply":
                    returned = list(manager.apply_prepared_update())
                elif op == "set_versions":
                    versions[:] = step["versions"]
                elif op == "set_settings":
                    overrides.update(step["settings"])
                elif op == "set_routes":
                    routes.routes = {url: list(items) for url, items in step["routes"].items()}
                elif op == "corrupt":
                    with (temp_path / "site-resource-update" / "resources" / step["file"]).open("ab") as handle:
                        handle.write(b"tampered")
                elif op == "state_file":
                    target = temp_path / "site-resource-update" / "state.json"
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(step.get("raw") or json.dumps(step["state"]), encoding="utf-8")
                elif op == "restart":
                    SingletonClass._instances.pop(update.SiteResourceUpdateManager, None)  # noqa: SLF001
                    manager = update.SiteResourceUpdateManager()
                else:
                    raise AssertionError(op)
                status = manager.to_status(manager.get_status()).model_dump()
                update_root = temp_path / "site-resource-update"
                state_file = update_root / "state.json"
                steps.append({
                    "step": step, "returned": returned, "status": _mask(status, tmp),
                    "state_file": _state_file(state_file, tmp),
                    "update_dir": _listing(update_root), "site_dir": _listing(site_dir),
                    "requests": len(routes.requests), "sleeps": list(sleeps),
                })
            scenarios.append({**scenario, "versions": scenario.get("versions", ["3.0.11", "3.0.42"]),
                              "settings": {**BASE_SETTINGS, **scenario.get("settings", {})},
                              "site_dir": scenario.get("site_dir") or {"sites.pyi": b"stub".hex()},
                              "steps": steps, "requests": routes.requests})
        finally:
            shutil.rmtree(tmp)
    return {"needed_files": [DATA_FILE, NATIVE_FILE], "manifest_url": MANIFEST_URL, "files_api": FILES_API,
            "scenarios": scenarios}


class FakeSites:
    """合成的 ``SitesHelper``：认证等级、认证站点、索引目录与索引定义都来自上面的样例。"""

    def __init__(self, state: dict[str, Any]) -> None:
        self.state = state

    @property
    def auth_level(self) -> int:
        return self.state["auth_level"]

    def get_authsites(self) -> dict[str, Any]:
        return AUTH_SITES

    def get_indexsites(self) -> dict[str, Any]:
        return INDEXSITES

    async def async_get_indexer(self, domain: str) -> dict[str, Any]:
        if self.state["auth_level"] < 2:
            return {}
        return INDEXERS.get(domain) or {}

    def check_user(self, site: Any = None, params: Any = None) -> tuple[bool, str]:
        self.state["calls"].append({"site": site, "params": params})
        replies = self.state["replies"]
        reply = replies.pop(0) if replies else [False, "无应答"]
        if reply[0] and self.state.get("level_on_success", True):
            self.state["auth_level"] = 2
        return reply[0], reply[1]


def child_auth(payload_: dict[str, Any]) -> dict[str, Any]:
    overrides: dict[str, Any] = {}
    system_config: dict[str, Any] = {}
    _setup(payload_["python_repo"], system_config, overrides)
    from types import SimpleNamespace  # noqa: PLC0415

    from app.scheduler import reconcile  # noqa: PLC0415
    from app.startup.initializers import modules  # noqa: PLC0415

    state: dict[str, Any] = {}
    messages: list[dict[str, Any]] = []
    plugin_calls: list[str] = []
    reconcile.SitesHelper = lambda: FakeSites(state)  # type: ignore[assignment]
    modules.SitesHelper = lambda: FakeSites(state)  # type: ignore[assignment]
    reconcile.get_plugin_manager = lambda: SimpleNamespace(init_config=lambda: plugin_calls.append("init_config"))
    reconcile.register_plugin_api = lambda: plugin_calls.append("register_plugin_api")
    reconcile.get_scheduler_runtime_config = lambda: SimpleNamespace(site_link="http://mp.test/#/site")

    def services() -> Any:
        return SimpleNamespace(
            put_message=lambda **kw: messages.append({"kind": "put_message", **kw}),
            post_message=lambda message: messages.append({"kind": "post_message", "title": message.title,
                                                          "text": message.text, "link": message.link,
                                                          "mtype": str(message.mtype.value)}))

    scenarios = []
    for scenario in auth_scenarios():
        overrides.clear()
        overrides["AUTH_SITE"] = scenario.get("auth_site") or ""
        system_config.clear()
        if scenario["stored"] is not None:
            system_config["UserSiteAuthParams"] = scenario["stored"]
        state.clear()
        state.update({"auth_level": scenario["auth_level"], "replies": [list(r) for r in scenario["replies"]],
                      "calls": []})
        owner = SimpleNamespace(_auth_count=0, _auth_message=False, _auth_plugin_routes_pending=False,
                                _scheduler_services=services, init_plugin_jobs=lambda: plugin_calls.append("jobs"))
        steps = []
        for _ in range(scenario["steps"]):
            state["calls"] = []
            messages.clear()
            plugin_calls.clear()
            if scenario["mode"] == "job":
                reconcile.SchedulerReconcileOwner.user_auth(owner)  # type: ignore[arg-type]
            else:
                modules.user_auth()
            steps.append({"calls": list(state["calls"]), "auth_level": state["auth_level"],
                          "auth_count": owner._auth_count, "auth_message": owner._auth_message,  # noqa: SLF001
                          "messages": list(messages), "plugin_calls": list(plugin_calls)})
            if scenario.get("reset_level_after_success") and state["auth_level"] >= 2:
                state["auth_level"] = 1
        scenarios.append({**scenario, "steps": steps})
    return {"auth_sites": AUTH_SITES, "scenarios": scenarios}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    system_config: dict[str, Any] = {}
    overrides: dict[str, Any] = {}
    _setup(payload_["python_repo"], system_config, overrides)
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api import context as api_context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import site as site_deps  # noqa: PLC0415
    from app.api.endpoints import site as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.site.mutation import SiteMutationCommand  # noqa: PLC0415
    from app.application.site.protocol import site_domain  # noqa: PLC0415
    from app.application.site.query import SiteQueryService  # noqa: PLC0415
    from app.db.adapters.site import SessionSiteRepository  # noqa: PLC0415
    from app.db.uow import SqlAlchemyAsyncUnitOfWork  # noqa: PLC0415
    from app.foundation import url as url_tools  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415

    engine, _factory, _aengine, afactory = site_contract._engines(payload_["db_url"])  # noqa: SLF001
    state: dict[str, Any] = {"auth_level": 2, "calls": [], "replies": [], "events": [], "jobs": []}
    endpoint.SitesHelper = lambda: FakeSites(state)  # type: ignore[assignment]
    endpoint.get_plugin_manager = lambda: SimpleNamespace(init_config=lambda: None)
    endpoint.init_commands = lambda: None
    endpoint.register_plugin_api = lambda: None

    def start_job(job_id: str, **kwargs: Any) -> None:
        state["jobs"].append({"job_id": job_id, **kwargs})

    endpoint.get_scheduler = lambda: SimpleNamespace(start=start_job, init_plugin_jobs=lambda: None)

    class SyncRegistry:
        def create_sync(self, fn: Any, *args: Any, owner: str = "", **kwargs: Any) -> None:
            fn(*args, **kwargs)
            state["jobs"][-1]["owner"] = owner

    async def query_service():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with afactory() as session:
            yield SiteQueryService(repository=SessionSiteRepository(session))

    def recorder(kind: str) -> Any:
        async def publish(data: dict[str, Any]) -> None:
            state["events"].append({"event": kind, "data": data})
        return publish

    def normalize_url(value: str) -> str:
        scheme, netloc = url_tools.split_netloc(value)
        return f"{scheme}://{netloc}/"

    async def indexer_loader(domain: str) -> Any:
        return INDEXERS.get(domain)

    async def mutation_command():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with afactory() as session:
            yield SiteMutationCommand(
                repository=SessionSiteRepository(session), unit_of_work=SqlAlchemyAsyncUnitOfWork(session),
                auth_level_provider=lambda: state["auth_level"], indexer_loader=indexer_loader,
                domain_extractor=site_domain, url_normalizer=normalize_url,
                publish_updated=recorder("site.updated"), publish_deleted=recorder("site.deleted"))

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
    app.dependency_overrides[site_deps.get_site_mutation_command] = mutation_command
    app.dependency_overrides[api_context.get_background_task_registry] = lambda: SyncRegistry()
    endpoint.resolve_background_task_registry = lambda registry: registry
    client = TestClient(app, raise_server_exceptions=False)

    scenarios = []
    for scenario in api_requests():
        site_contract._reset(engine, scenario["seed"])  # noqa: SLF001
        system_config.clear()
        system_config.update(json.loads(json.dumps(scenario["system_config"])))
        state.update({"auth_level": scenario["auth_level"], "replies": [list(r) for r in
                                                                         scenario.get("check_user", [])]})
        exchanges = []
        for request in scenario["requests"]:
            state.update({"calls": [], "events": [], "jobs": []})
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "raw" in request:
                kwargs["content"] = request["raw"].encode()
                kwargs["headers"]["content-type"] = "application/json"
            elif "body" in request:
                kwargs["content"] = json.dumps(request["body"], ensure_ascii=False).encode()
                kwargs["headers"]["content-type"] = "application/json"
            if "query" in request:
                kwargs["params"] = request["query"]
            response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
            headers = {h: response.headers[h] for h in ("x-total-count", "x-result-count", "x-page", "x-page-size")
                       if h in response.headers}
            exchanges.append({"request": request, "response": {"status": response.status_code, "headers": headers,
                                                               "text": response.text, "json": response.json()},
                              "check_user": state["calls"], "jobs": state["jobs"], "events": state["events"],
                              "auth_level": state["auth_level"],
                              "system_config": json.loads(json.dumps(system_config, default=str))})
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges,
                          "sites": site_contract._tables(engine)["site"]})  # noqa: SLF001
    engine.dispose()
    return {"principals": PRINCIPALS, "indexers": INDEXERS, "indexsites": INDEXSITES, "auth_sites": AUTH_SITES,
            "scenarios": scenarios}


CHILDREN = {"units": child_units, "fetch": child_fetch, "update": child_update, "auth": child_auth, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t63")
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

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001

    counts = {}
    for mode in ("units", "fetch", "update", "auth"):
        data = transfer._run_child(mode, python_repo)  # noqa: SLF001
        counts[mode] = sum(len(v) for v in data.values() if isinstance(v, list))
        transfer._write(output / f"{mode}.json", {"meta": meta({"items": counts[mode]}), **data})  # noqa: SLF001
    api = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
        "api", python_repo, {"db_url": url}, env))
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({"scenarios": len(api["scenarios"]),  # noqa: SLF001
                                                        "exchanges": exchanges}), **api})
    print(f"{counts}，api {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
