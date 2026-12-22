#!/usr/bin/env python3
"""
从 Python 版导出网络测试与系统自检契约（工单 #93）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_diagnosis_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/diagnosis

输出：

- ``nettest.json``：目标目录、展示地址、重定向规则、一次测试的请求序列与结果，以及实际发出的请求头。目录与服务是真实
  代码，传输是替身；请求头取自本机回环地址上的服务，不访问外网。
- ``doctor.json``：各项检查的发现，以及报告的结构、文本与退出码。检查函数是真实代码，在临时目录里运行；备份归档的
  校验、容器判断与模块管理器是替身，时钟固定，监听端口取自合成的 ``procfs``。

不需要数据库。口令、令牌都是合成值。
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib.util
import json
import os
import platform
import shutil
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_diagnosis_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


ops = _load("export_system_ops_contract")
activity, transfer = ops.activity, ops.transfer

# ---------------------------------------------------------------------------
# 样例：网络测试
# ---------------------------------------------------------------------------
MODULES = ["TheMovieDbModule", "FanartModule", "DoubanModule", "TelegramModule", "WechatModule", "WechatClawBotModule"]
COOKIECLOUD = {"COOKIECLOUD_KEY": "synthetic-key", "COOKIECLOUD_PASSWORD": "synthetic-password"}
CATALOGUES: list[dict[str, Any]] = [
    {"name": "默认配置", "settings": {}},
    {"name": "没有启用模块", "settings": {}, "enabled": []},
    {"name": "其他模块不影响目录", "settings": {}, "enabled": ["EmbyModule", "TelegramModule"]},
    {"name": "GitHub 令牌", "settings": {"GITHUB_TOKEN": "synthetic-github-token"}},
    {"name": "GitHub 加速", "settings": {"GITHUB_PROXY": "https://gh.example.test", "GITHUB_TOKEN": "synthetic-github-token"}},
    {"name": "GitHub 加速带路径与结尾斜杠", "settings": {"GITHUB_PROXY": "https://gh.example.test:8443/proxy/"}},
    {"name": "GitHub 加速没有协议", "settings": {"GITHUB_PROXY": "gh.example.test"}},
    *({"name": f"系统代理 {value}", "settings": {"PROXY_HOST": value}} for value in (
        "http://127.0.0.1:7890", "http://user:synthetic-pw@proxy.example.test:80", "socks5://proxy.example.test:1080", "socks5h://[::1]:1080",
        "proxy.example.test:7890", "proxy.example.test", "http://proxy.example.test:99999", "  http://proxy.example.test  ", "http://", "ftp://proxy.example.test")),
    {"name": "自定义 TMDB 域名", "settings": {"TMDB_API_DOMAIN": "tmdb.example.test"}},
    {"name": "TMDB 备用域名", "settings": {"TMDB_API_DOMAIN": "api.tmdb.org"}},
    *({"name": f"中心服务地址 {value}", "settings": {"MP_SERVER_HOST": value}, "enabled": []} for value in (
        "https://mp.example.test", "https://mp.example.test/base/", "https://mp.example.test:8443/base", "http://mp.example.test", "HTTPS://MP.Example.test",
        "https://user:pw@mp.example.test", "https://mp.example.test/?q=1", "https://mp.example.test/#part", "https://mp.example.test:bad", "https://", "mp.example.test",
        " https://mp.example.test ")),
    {"name": "识别服务地址", "settings": {"OCR_HOST": "https://ocr.example.test/api"}, "enabled": []},
    {"name": "CookieCloud", "settings": {**COOKIECLOUD, "COOKIECLOUD_HOST": "https://cc.example.test/cookiecloud"}, "enabled": []},
    {"name": "CookieCloud 缺少口令", "settings": {"COOKIECLOUD_KEY": "synthetic-key"}, "enabled": []},
    {"name": "CookieCloud 使用本地服务", "settings": {**COOKIECLOUD, "COOKIECLOUD_ENABLE_LOCAL": True}, "enabled": []},
]
ADDRESSES = [
    "https://a.example.test/path?api_key=x#f", "https://a.example.test:443/x", "https://a.example.test:8443", "http://a.example.test:80", "http://a.example.test:443",
    "ws://a.example.test:80", "wss://a.example.test:443/ws", "wss://a.example.test:9443", "socks5://u:p@a.example.test:1080", "socks5h://a.example.test", "SOCKS5://A.Example.test:1",
    "https://user:pw@a.example.test/x", "https://user@a.example.test:1/x", "https://[2001:db8::1]:8443/x", "https://[::1]/x", "https://[::1", "https://a.example.test:0", "https://a.example.test:",
    "https://a.example.test:99999", "https://a.example.test:x", "ftp://a.example.test", "a.example.test", "a.example.test:80", "//a.example.test", "https://", "https:///x", "", "https://A.EXAMPLE.test",
]
PREFIXES = [
    "https://a.example.test/", "https://b.example.test/base", "https://b.example.test/dir/", "https://c.example.test:8443/x/", "https://gh.example.test/https://github.com/", "http://d.example.test/",
]
REDIRECTS = [
    "https://a.example.test/", "https://a.example.test", "https://a.example.test/x?y=1#z", "https://A.example.TEST/x", "HTTPS://a.example.test/x", "https://a.example.test:443/x", "https://a.example.test:/x",
    "https://a.example.test:8443/x", "https://a.example.test:0/x", "https://a.example.test:bad/x", "http://a.example.test/x", "https://user@a.example.test/x", "https://user:pw@a.example.test/x", "https://:pw@a.example.test/x",
    "https://@a.example.test/x", "https://a.example.test.evil.test/x", "https://evil.test/https://a.example.test/", "https://evil.test/?u=https://a.example.test/", "https://a.example.test@evil.test/x",
    "https://b.example.test/base", "https://b.example.test/base/x", "https://b.example.test/based", "https://b.example.test/base?x=1", "https://b.example.test/", "https://b.example.test/dir", "https://b.example.test/dir/", "https://b.example.test/Dir/x",
    "https://c.example.test/x/", "https://c.example.test:8443/x/y", "https://c.example.test:8443/y", "http://d.example.test/x", "https://d.example.test/x",
    "https://gh.example.test/https://github.com/a", "https://gh.example.test/https://github.com.evil.test/a", "https://gh.example.test/http://127.0.0.1/", "https://127.0.0.1/", "https://[::1]/", "ftp://a.example.test/", "//a.example.test/x", "/x", "", "https:///x",
    "javascript:alert(1)", "file:///etc/passwd", "https://169.254.169.254/latest/meta-data",
    # 两种解析规则读法不同的写法
    "https://b.example.test/base/../x", "https://b.example.test/base/%2e%2e/x", "https://a.example.test\\@evil.test/x", "https://a.example.test\\.evil.test/x", "https:\\\\a.example.test\\x", "https:a.example.test/x",
    "https://a.example.test/\tx", "https://a.exa\tmple.test/x", " https://a.example.test/x", "https://a.example.test /x", "https://a%2eexample.test/x", "https://ａ.example.test/x",
]


def reply(status: int, location: str | None = None, text: str = "") -> dict[str, Any]:
    return {"status": status, "location": location, "text": text}


GITHUB = "https://github.com/jxxghp/MoviePilot/blob/v2/README.md"
CLAWBOT = "https://ilinkai.weixin.qq.com"
RUNS: list[dict[str, Any]] = [
    {"name": "成功", "id": "github_api", "replies": [reply(200)]},
    {"name": "旧地址参数", "url": "https://api.github.com", "replies": [reply(200)]},
    {"name": "编号优先于地址", "id": "tmdb_web", "url": "https://api.github.com", "replies": [reply(200)]},
    {"name": "编号为空时用地址", "id": "", "url": "https://www.themoviedb.org", "replies": [reply(200)]},
    {"name": "没有参数", "replies": []},
    {"name": "参数都为空", "id": "", "url": "", "replies": []},
    {"name": "未登记的编号", "id": "missing", "replies": []},
    {"name": "编号错误时不看地址", "id": "missing", "url": "https://api.github.com", "replies": []},
    {"name": "未登记的地址", "url": "http://127.0.0.1:3001/", "replies": []},
    {"name": "地址多一个斜杠", "url": "https://api.github.com/", "replies": []},
    {"name": "旧地址带密钥", "url": "https://api.themoviedb.org/3/movie/550?api_key=synthetic-tmdb-key", "replies": [reply(200)]},
    {"name": "include 不起作用", "id": "github_api", "include": "不存在的文字", "replies": [reply(200)]},
    {"name": "没有启用的模块", "id": "tmdb_api", "enabled": [], "replies": []},
    {"name": "无法连接", "id": "github_api", "replies": [None]},
    {"name": "加速代理无法连接", "id": "github_proxy_web", "settings": {"GITHUB_PROXY": "https://gh.example.test"}, "replies": [None]},
    {"name": "错误码", "id": "tmdb_api", "replies": [reply(503)]},
    {"name": "重定向状态没有地址", "id": "tmdb_web", "replies": [reply(302)]},
    {"name": "304 不是重定向", "id": "tmdb_web", "replies": [reply(304, "https://evil.test/")]},
    {"name": "令牌失效", "id": "github_api", "replies": [reply(401)]},
    {"name": "限流", "id": "github_codeload", "replies": [reply(429)]},
    {"name": "被拒绝", "id": "network_proxy", "settings": {"PROXY_HOST": "http://127.0.0.1:7890"}, "replies": [reply(403)]},
    {"name": "非 GitHub 被拒绝", "id": "tmdb_web", "replies": [reply(403)]},
    {"name": "加速代理错误码", "id": "github_proxy_raw", "settings": {"GITHUB_PROXY": "https://gh.example.test"}, "replies": [reply(401)]},
    {"name": "正文相符", "id": "github_proxy_web", "replies": [reply(200, text="<h1>MOVIEPILOT</h1>")]},
    {"name": "正文不符", "id": "github_proxy_raw", "replies": [reply(200, text="movie pilot")]},
    {"name": "加速代理正文不符", "id": "github_proxy_web", "settings": {"GITHUB_PROXY": "https://gh.example.test"}, "replies": [reply(200, text="")]},
    {"name": "跟随登记的重定向", "id": "github_codeload", "replies": [reply(302, "https://github.com/features"), reply(200)]},
    {"name": "相对重定向", "id": "tmdb_web", "replies": [reply(301, "/zh?x=1"), reply(302, "movie"), reply(200)]},
    {"name": "跳到未登记的主机", "id": "tmdb_web", "replies": [reply(302, "https://evil.test/")]},
    {"name": "跳到内网", "id": "tmdb_web", "replies": [reply(302, "https://192.168.1.1/")]},
    {"name": "降级为 http", "id": "tmdb_web", "replies": [reply(302, "http://www.themoviedb.org/")]},
    {"name": "第二跳未登记", "id": "github_codeload", "replies": [reply(302, "https://github.com/"), reply(302, "https://github.com.evil.test/")]},
    {"name": "离开登记的路径", "id": "tmdb_api", "replies": [reply(301, "/4/movie")]},
    {"name": "三次重定向", "id": "tmdb_web", "replies": [*(reply(302, f"/{i}") for i in range(3)), reply(200)]},
    {"name": "四次重定向", "id": "tmdb_web", "replies": [reply(302, f"/{i}") for i in range(4)]},
    {"name": "第四次跳到未登记的主机", "id": "tmdb_web", "replies": [*(reply(302, f"/{i}") for i in range(3)), reply(302, "https://evil.test/")]},
    {"name": "重定向后无法连接", "id": "tmdb_web", "replies": [reply(302, "/a"), None]},
    {"name": "加速代理的重定向", "id": "github_proxy_web", "settings": {"GITHUB_PROXY": "https://gh.example.test"}, "replies": [
        reply(302, "https://gh.example.test/https://github.com/x"), reply(302, "https://github.com/x"), reply(200, text="MoviePilot")]},
    {"name": "加速代理带令牌", "id": "github_proxy_raw", "settings": {"GITHUB_PROXY": "https://gh.example.test", "GITHUB_TOKEN": "synthetic-github-token"},
     "replies": [reply(302, "https://raw.githubusercontent.com/x"), reply(200, text="moviepilot")]},
    {"name": "POST 探测", "id": "wechatclawbot_api", "replies": [reply(405)]},
    *({"name": f"POST 的 {status} 重定向", "id": "wechatclawbot_api", "replies": [reply(status, f"{CLAWBOT}/x"), reply(200)]} for status in (301, 302, 303, 307, 308)),
    {"name": "直连目标", "id": "douban_api", "settings": {"PROXY_HOST": "http://127.0.0.1:7890"}, "replies": [reply(302, "https://www.douban.com/doubanapp/frodo"), reply(200)]},
    {"name": "WebSocket 成功", "id": "wechat_bot_websocket", "replies": [reply(101)]},
    {"name": "WebSocket 失败", "id": "wechat_bot_websocket", "replies": [None]},
    {"name": "加速代理不是 https", "id": "github_proxy_web", "settings": {"GITHUB_PROXY": "gh.example.test"}, "replies": []},
    {"name": "加速代理带账号", "id": "github_proxy_web", "settings": {"GITHUB_PROXY": "https://user:synthetic-pw@gh.example.test"}, "replies": []},
]


# ---------------------------------------------------------------------------
# 样例：自检
# ---------------------------------------------------------------------------
NOW = "2026-12-22T08:00:00"
APP, STDOUT, FRONT = "logs/moviepilot.log", "logs/moviepilot.stdout.log", "logs/moviepilot.frontend.stdout.log"


def at(text: str, hours: float = 1, level: str = "ERROR") -> str:
    moment = dt.datetime.fromisoformat(NOW) - dt.timedelta(hours=hours)
    return f"【{level}】{moment:%Y-%m-%d %H:%M:%S},123 {text}\n"


MASKED = (
    "https://u.example.test/rss?passkey=synthetic-passkey&id=3", "https://user:synthetic-pw@host.example.test/x", "token=synthetic-token&x=1", "API-TOKEN: synthetic-token", "password = synthetic-password 后文",
    "Cookie: session=synthetic-session", "ghp_" + "a1" * 12, "github_pat_" + "a_1" * 9, "sign=synthetic-sign", "?sign=synthetic-sign", "postgresql://mp:synthetic-pw@db:5432/mp", "没有凭据",
)
LOGS: list[dict[str, Any]] = [
    {"name": "没有日志", "files": {}},
    {"name": "空日志", "files": {APP: ""}},
    {"name": "没有错误", "files": {APP: at("a.py - 正常", level="INFO"), "logs/plugins/demo.log": at("demo - 正常", level="INFO")}},
    {"name": "核心错误", "files": {APP: at("db.py - 数据库更新失败") + at("a.py - boom Exception: x") + at("a.py - 正常", level="INFO")}},
    {"name": "各种关键词", "files": {APP: "".join(at(f"a.py - {text}", level="INFO") for text in (
        "traceback", "Traceback (most recent call last):", "an error", "errors", "error_code", "CRITICAL!", "myException", "exception:", "加载插件 x 出错", "加载插件出错", "错误", "数据库更新失败"))}},
    {"name": "插件日志", "files": {APP: at("a.py - 正常", level="INFO"), "logs/plugins/demo.log": at("demo - 失败 error"), "logs/plugins/sub/other.log": at("other - error two")}},
    {"name": "主日志里的插件错误", "files": {APP: at("plugin.py - 加载插件 Demo 出错") + "Traceback (most recent call last):\n  File \"x\"\nValueError: error\n" + at("a.py - 正常", level="INFO")}},
    {"name": "核心与插件混合", "files": {APP: at("plugin.py - 加载插件 Demo 出错") + at("a.py - 核心 error") + at("b.py - 插件 Demo 失败 error")}},
    {"name": "控制台里的插件记录器", "files": {STDOUT: at("a.py - [demo] error 一") + at("a.py - [Demo] error 二") + at("a.py - [core] error 三"), "logs/plugins/demo.log": ""}},
    {"name": "镜像去重", "files": {APP: at("a.py - 同一个 error"), STDOUT: at("a.py - 同一个 error"), FRONT: at("a.py - 同一个 error") + at("b.py - 另一个 error")}},
    {"name": "同一错误不同时间", "files": {APP: at("a.py - 同一个 error", 3) + at("a.py - 同一个 error", 2) + at("a.py - 同一个 error", 1)}},
    {"name": "超出时间范围", "files": {APP: at("a.py - 旧 error", 25) + "Traceback 续行\n" + at("a.py - 新 error", 1)}},
    {"name": "恰好二十四小时", "files": {APP: at("a.py - 边界 error", 24) + at("a.py - 之前 error", 24.001)}},
    {"name": "未来时间", "files": {APP: at("a.py - 未来 error", -5)}},
    {"name": "没有时间戳", "files": {APP: "启动 error 一\n启动 error 二\n"}},
    {"name": "时间戳无效", "files": {APP: "【ERROR】2026-13-45 99:00:00 error\n"}},
    {"name": "超过十二条", "files": {APP: "".join(at(f"a.py - error 第 {i} 条") for i in range(20))}},
    {"name": "只看末尾一百二十行", "files": {APP: at("a.py - 太早的 error") + "".join(at(f"a.py - 第 {i} 行", level="INFO") for i in range(120))}},
    {"name": "超过二十份插件日志", "files": {APP: "", **{f"logs/plugins/p{i:02}.log": at(f"p{i:02} - 独有 error {'abcdefghijklmnopqrstuvwxyz'[i]}") for i in range(23)}}},
    {"name": "遮盖凭据", "files": {APP: "".join(at(f"a.py - error {text}") for text in MASKED)}},
    {"name": "只有前端日志", "files": {FRONT: "npm error something\n"}},
    {"name": "插件目录里没有日志", "files": {APP: at("a.py - [demo] error"), "logs/plugins/readme.txt": "error"}},
    {"name": "空行与空白", "files": {APP: "\n  \n" + at("a.py -   error   ") + "\n"}},
]
CONFIG: list[dict[str, Any]] = [
    {"name": "默认端口", "settings": {}},
    {"name": "端口冲突", "settings": {"PORT": 3000, "NGINX_PORT": 3000}},
    {"name": "令牌为空", "settings": {"API_TOKEN": ""}},
    {"name": "令牌只有空白", "settings": {"API_TOKEN": "   "}},
    {"name": "令牌过短", "settings": {"API_TOKEN": "a" * 15}},
    {"name": "令牌恰好够长", "settings": {"API_TOKEN": "a" * 16}},
    {"name": "令牌为空并修复", "settings": {"API_TOKEN": ""}, "fix": True},
    {"name": "令牌过短并修复", "settings": {"API_TOKEN": "short"}, "fix": True},
    {"name": "令牌由环境变量提供", "settings": {"API_TOKEN": ""}, "env": {"API_TOKEN": ""}, "fix": True},
    *({"name": f"代理 {value!r}", "settings": {"PROXY_HOST": value}} for value in (
        "http://127.0.0.1:7890", "HTTPS://proxy.example.test", "socks5://a:1", "Socks5h://a:1", "socks4://a:1", "proxy.example.test:7890", "  ", " proxy.example.test ", "http:/a")),
]
DATABASE: list[dict[str, Any]] = [
    {"name": "离线", "settings": {}},
    {"name": "缺少配置", "settings": {"DB_POSTGRESQL_HOST": " ", "DB_POSTGRESQL_USERNAME": ""}},
    {"name": "缺少库名", "settings": {"DB_POSTGRESQL_DATABASE": ""}, "deep": True},
    {"name": "套接字", "settings": {"DB_POSTGRESQL_HOST": "/run/postgresql"}, "deep": True},
    {"name": "端口可连接", "settings": {"DB_POSTGRESQL_HOST": "127.0.0.1"}, "listen": True, "deep": True},
    {"name": "监听地址换成回环", "settings": {"DB_POSTGRESQL_HOST": "localhost"}, "listen": True, "deep": True},
    {"name": "端口不可连接", "settings": {"DB_POSTGRESQL_HOST": "127.0.0.1"}, "listen": False, "deep": True},
]
GOOD, BAD, TOOL = "valid", "broken", "unavailable"
BACKUPS: list[dict[str, Any]] = [
    {"name": "目录不存在", "files": {}},
    {"name": "无关文件", "files": {"backup/readme.txt": GOOD, "backup/postgresql_20261220_010101.sql": GOOD}},
    {"name": "只有旧类型", "files": {"backup/sqlite_20261220_010101.db": GOOD, "backup/sqlite_20261221_010101.db": GOOD}},
    {"name": "可用与损坏", "files": {"backup/moviepilot_v3.0.0_postgresql_20261221_010101.dump": BAD, "backup/moviepilot_postgresql_20261220_010101.dump": GOOD,
                                "backup/postgresql_20261219_010101.dump": GOOD, "backup/sqlite_20261218_010101.db": GOOD}},
    {"name": "全部损坏", "files": {"backup/postgresql_20261221_010101.dump": BAD, "backup/postgresql_20261220_010101.dump": BAD}},
    {"name": "没有客户端", "files": {"backup/postgresql_20261221_010101.dump": TOOL}},
    {"name": "最新的无法校验", "files": {"backup/postgresql_20261221_010101.dump": TOOL, "backup/postgresql_20261220_010101.dump": GOOD}},
]
FRONTEND: list[dict[str, Any]] = [
    {"name": "目录不存在", "files": {}},
    {"name": "容器目录", "files": {"app/public/version.txt": "v3.0.0\n", "app/public/service.js": ""}},
    {"name": "静态页面", "files": {"app/public/version.txt": " v3.0.0 ", "app/public/index.html": ""}},
    {"name": "缺少版本", "files": {"app/public/index.html": ""}},
    {"name": "缺少入口", "files": {"app/public/version.txt": "v1"}},
    {"name": "版本为空", "files": {"app/public/version.txt": "", "app/public/index.html": ""}},
    {"name": "相对目录", "settings": {"FRONTEND_PATH": "web"}, "files": {"app/web/version.txt": "v2", "app/web/index.html": ""}},
    {"name": "绝对目录", "settings": {"FRONTEND_PATH": "{root}/other"}, "files": {"other/version.txt": "v2", "other/index.html": ""}},
    {"name": "固定目录优先", "settings": {"FRONTEND_PATH": "{root}/other"}, "files": {"app/public/x": "", "other/version.txt": "v2", "other/index.html": ""}},
]


def issue(module: str, name: str, kind: str, error: str | None, errors: dict[str, str], lifecycle: str = "degraded") -> dict[str, Any]:
    return {"id": module, "name": name, "type": kind, "lifecycle": lifecycle, "error": error, "init_errors": errors}


RUNTIME: list[dict[str, Any]] = [
    {"name": "没有运行时", "issues": None},
    {"name": "全部正常", "issues": []},
    {"name": "部分实例不可用", "issues": [issue("QbittorrentModule", "Qbittorrent", "downloader", "qb-1：认证失败；qb-2：超时", {"qb-1": "认证失败", "qb-2": "超时"})]},
    {"name": "没有名称的实例", "issues": [issue("EmbyModule", "Emby", "mediaserver", "未命名：地址无效", {"": "地址无效"})]},
    {"name": "整个模块不可用", "issues": [
        issue("EmbyModule", "Emby", "mediaserver", "甲：超时", {"甲": "超时"}), issue("TelegramModule", "Telegram", "notification", None, {}, "failed")]},
]
DOCKER: list[dict[str, Any]] = [
    {"name": "容器缺少入口", "docker": True, "files": {}},
    {"name": "容器缺少命令", "docker": True, "files": {"config/x": ""}},
]


def listener(port: int, inode: int, *owners: int, v6: bool = False, state: str = "0A") -> dict[str, Any]:
    return {"port": port, "inode": inode, "owners": list(owners), "v6": v6, "state": state}


PORTS: list[dict[str, Any]] = [
    {"name": "都没有监听", "processes": [[7, "nginx", ""]], "listeners": []},
    {"name": "只有已建立的连接", "processes": [[7, "nginx", ""]], "listeners": [listener(3000, 11, 7, state="01")]},
    {"name": "Nginx 监听前端", "processes": [[7, "nginx", ""]], "listeners": [listener(3000, 11, 7)]},
    {"name": "Node 监听前端", "processes": [[7, "node", ""]], "listeners": [listener(3000, 11, 7, v6=True)]},
    {"name": "命令行带参数", "processes": [[7, "nginx", "nginx\0-g\0password=synthetic-pw\0"]], "listeners": [listener(3000, 11, 7)]},
    {"name": "前端被占用", "processes": [[7, "sshd", ""], [8, "other (x)", ""]], "listeners": [listener(3000, 11, 7)]},
    {"name": "后端被占用", "processes": [[9, "postgres", ""]], "listeners": [listener(3001, 12, 9)]},
    {"name": "看不到属主", "processes": [[9, "postgres", ""]], "listeners": [listener(3001, 12)]},
    {"name": "健康接口确认", "processes": [[9, "python3", ""]], "listeners": [listener(3001, 12, 9)], "health": {"success": True, "data": {"BACKEND_VERSION": "v3.1.0"}}},
    {"name": "健康接口没有版本", "processes": [[9, "python3", ""]], "listeners": [listener(3001, 12, 9)], "health": {"success": True, "data": {}}},
    {"name": "健康接口失败", "processes": [[9, "python3", ""]], "listeners": [listener(3001, 12, 9)], "health": {"success": False, "data": {"BACKEND_VERSION": "v3.1.0"}}},
    {"name": "健康接口不是对象", "processes": [[9, "python3", ""]], "listeners": [listener(3001, 12, 9)], "health": [1]},
]
FINDINGS: dict[str, dict[str, Any]] = {
    "正常": {"id": "a.ok", "severity": "info", "status": "ok", "title": "甲", "detail": "说明", "recommendation": "无需处理。", "context": {"n": 1, "名": ["x"]}},
    "跳过": {"id": "a.skipped", "severity": "info", "status": "skipped", "title": "乙", "detail": "", "recommendation": ""},
    "警告": {"id": "b.warn", "severity": "warn", "status": "degraded", "title": "丙", "detail": "多行\n说明", "recommendation": "处理"},
    "仅供参考的错误": {"id": "c.advisory", "severity": "error", "status": "failed", "title": "丁", "detail": "x", "recommendation": "y", "affects_report_status": False},
    "已修复": {"id": "d.fixed", "severity": "info", "status": "fixed", "title": "戊", "detail": "x", "recommendation": "y", "fixable": True, "fixed": True},
    "已修复的错误": {"id": "d.error", "severity": "error", "status": "fixed", "title": "己", "detail": "x", "recommendation": "y", "fixable": True, "fixed": True, "affects_report_status": False},
    "错误": {"id": "e.error", "severity": "error", "status": "failed", "title": "庚", "detail": "x", "recommendation": "y", "fixable": True},
}
REPORTS = [[], ["正常"], ["正常", "跳过", "已修复"], ["警告", "正常"], ["仅供参考的错误"], ["仅供参考的错误", "警告"], ["已修复的错误", "正常"], list(FINDINGS)]


# ---------------------------------------------------------------------------
# 子进程：网络测试
# ---------------------------------------------------------------------------
class Sink:
    """丢弃日志。"""

    def __getattr__(self, _name: str) -> Any:
        return lambda *args, **kwargs: None


def _heads(action: Any) -> str:
    """运行 ``action(port)``，返回本机服务收到的请求原文。"""
    import socket  # noqa: PLC0415

    received: list[bytes] = []
    with socket.create_server(("127.0.0.1", 0)) as server:
        def serve() -> None:
            connection, _ = server.accept()
            with connection:
                data = b""
                while b"\r\n\r\n" not in data:
                    data += connection.recv(65536)
                head, _, body = data.partition(b"\r\n\r\n")
                length = next((int(line.split(b":")[1]) for line in head.split(b"\r\n") if line.lower().startswith(b"content-length")), 0)
                while len(body) < length:
                    body += connection.recv(65536)
                received.append(head + b"\r\n\r\n" + body)
                connection.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")

        thread = threading.Thread(target=serve)
        thread.start()
        port = server.getsockname()[1]
        action(port)
        thread.join(10)
    return received[0].decode().replace(f":{port}", ":{port}")


def child_nettest(payload: dict[str, Any]) -> dict[str, Any]:
    activity._setup(payload["python_repo"])  # noqa: SLF001
    import asyncio  # noqa: PLC0415

    from app.application.nettest.catalogue import build_network_rules  # noqa: PLC0415
    from app.application.nettest.domain import NetworkTestRule, _safe_display_address  # noqa: PLC0415
    from app.application.network import NetworkTestService  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.version import get_app_version  # noqa: PLC0415
    from app.startup.composition.network import _NetworkTestTransportAdapter  # noqa: PLC0415

    def configured(values: dict[str, Any]) -> Any:
        # 自动修正的值会写回配置文件，不能带到下一个样例。
        (Path(os.environ["CONFIG_DIR"]) / "app.env").unlink(missing_ok=True)
        # 程序内置的 TMDB 密钥不写进契约。
        current = type(settings)(**{"TMDB_API_KEY": "synthetic-tmdb-key", **values})
        return lambda key, default=None: getattr(current, key, default)

    def dump(rule: Any) -> dict[str, Any]:
        out = {name: getattr(rule, name) for name in rule.__slots__}
        return {**out, "address": rule.public_target().address}

    catalogues = []
    for case in CATALOGUES:
        enabled = case.get("enabled", MODULES)
        rules = build_network_rules(configured(case["settings"]), lambda enabled=enabled: enabled)
        catalogues.append({**case, "enabled": enabled, "rules": [dump(rule) for rule in rules]})

    probe = NetworkTestRule(id="x", name="x", icon="x", url="https://a.example.test/", proxy=False, allowed_redirect_prefixes=tuple(PREFIXES))
    redirects = [[url, NetworkTestService._is_allowed_redirect(url, probe)] for url in REDIRECTS]  # noqa: SLF001

    runs = []
    for case in RUNS:
        requests: list[dict[str, Any]] = []
        replies = iter(case["replies"])

        class Transport:
            """按次序返回样例响应，并记录请求。"""

            async def request(self, method: str, url: str, *, proxy: Any = None, headers: Any = None, user_agent: Any = None, json_body: Any = None) -> Any:
                requests.append({"method": method, "url": url, "proxy": proxy, "headers": headers, "user_agent": user_agent, "json": json_body})
                item = next(replies)
                if item is None:
                    return None
                return SimpleNamespace(status_code=item["status"], text=item["text"], headers={"location": item["location"]} if item["location"] else {})

            async def websocket(self, url: str, *, headers: Any = None, user_agent: Any = None, timeout: float = 10) -> bool:
                requests.append({"method": "WEBSOCKET", "url": url, "headers": headers, "user_agent": user_agent, "timeout": timeout})
                return next(replies) is not None

        enabled = case.get("enabled", MODULES)
        service = NetworkTestService(transport=Transport(), settings=configured(case.get("settings", {})), logger=Sink(), enabled_module_ids=lambda enabled=enabled: enabled)
        result = asyncio.run(service.execute(target_id=case.get("id"), url=case.get("url"), include=case.get("include")))
        assert next(replies, "end") == "end", case["name"]
        runs.append({**case, "settings": case.get("settings", {}), "enabled": enabled, "requests": requests,
                     "result": {"success": result.success, "message": result.message or "", "timed": result.elapsed_ms is not None}})

    agent = configured({})("NORMAL_USER_AGENT")
    adapter = _NetworkTestTransportAdapter()
    custom = {"User-Agent": "MoviePilot/x", "Authorization": "Bearer synthetic-token"}
    wire = []
    for method, headers in (("GET", None), ("GET", custom), ("POST", None), ("WEBSOCKET", None)):
        if method == "WEBSOCKET":
            raw = _heads(lambda port: asyncio.run(adapter.websocket(f"ws://127.0.0.1:{port}/x", headers=headers, user_agent=agent, timeout=5)))
        else:
            body = {} if method == "POST" else None
            raw = _heads(lambda port: asyncio.run(adapter.request(method, f"http://127.0.0.1:{port}/x", headers=headers, user_agent=agent, json_body=body)))  # noqa: B023
        head, _, body_text = raw.partition("\r\n\r\n")
        first, *lines = head.split("\r\n")
        pairs = [line.split(": ", 1) for line in lines]
        wire.append({"method": method, "headers": headers, "line": first, "sent": {k.lower(): v for k, v in pairs if k.lower() != "sec-websocket-key"}, "body": body_text})
    return {"version": get_app_version(), "catalogues": catalogues, "addresses": [[url, _safe_display_address(url)] for url in ADDRESSES],
            "prefixes": PREFIXES, "redirects": redirects, "runs": runs, "wire": wire}


# ---------------------------------------------------------------------------
# 子进程：自检
# ---------------------------------------------------------------------------
def child_doctor(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    activity._setup(payload["python_repo"])  # noqa: SLF001
    import socket  # noqa: PLC0415

    import psutil  # noqa: PLC0415

    from app.adapters.system.backup.database import DatabaseBackupCheck  # noqa: PLC0415
    from app.doctor import checks  # noqa: PLC0415
    from app.doctor.formatters import format_text_report  # noqa: PLC0415
    from app.doctor.models import DoctorFinding, DoctorFindingStatus, DoctorReport, DoctorSeverity  # noqa: PLC0415
    from app.doctor.runner import DoctorRunner  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    now = dt.datetime.fromisoformat(NOW)

    class Fixed(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return now

    checks.datetime = Fixed
    sandbox = Path(tempfile.mkdtemp(prefix="mp-doctor-"))
    root = sandbox / "case"
    current: dict[str, Any] = {}
    read_setting, real_path = checks.get_runtime_setting, checks.Path

    def setting(key: str, *default: Any) -> Any:
        paths = {"ROOT_PATH": root / "app", "DATABASE_BACKUP_PATH": root / "backup", "LOG_PATH": root / "logs", "TEMP_PATH": root / "temp"}
        return paths[key] if key in paths else read_setting(key, *default)

    def verify(path: Path, **_kwargs: Any) -> Any:
        content = path.read_text()
        if content == TOOL:
            raise RuntimeError("未找到 pg_restore，请安装 PostgreSQL client 并加入 PATH")
        valid = content == GOOD
        return DatabaseBackupCheck(valid, "pg_restore --list", None if valid else "pg_restore 退出码 1")

    checks.get_runtime_setting = setting
    checks.verify_database_backup = verify
    checks.SystemUtils = SimpleNamespace(is_docker=lambda: bool(current.get("docker")))
    checks.get_existing_module_manager = lambda: None if current.get("issues") is None else SimpleNamespace(get_unhealthy_module_issues=lambda: list(current["issues"]))
    checks._backend_health_payload = lambda port, timeout=0.5: current["health"] if checks._is_moviepilot_backend_payload(current.get("health")) else None  # noqa: SLF001

    baseline = {"CONFIG_DIR": str(root / "conf"), "API_TOKEN": "synthetic-api-token-93", "PROXY_HOST": None, "PORT": 3001, "NGINX_PORT": 3000, "FRONTEND_PATH": "/public",
                "DB_POSTGRESQL_HOST": "localhost", "DB_POSTGRESQL_PORT": "5432", "DB_POSTGRESQL_DATABASE": "moviepilot", "DB_POSTGRESQL_USERNAME": "moviepilot"}

    def run(case: dict[str, Any], check: Any) -> dict[str, Any]:
        if root.exists():
            shutil.rmtree(root)
        (root / "conf").mkdir(parents=True)
        current.clear()
        current.update(case)
        for path, content in case.get("files", {}).items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(content, encoding="utf-8")
        values = {**baseline, **{k: v.replace("{root}", str(root)) if isinstance(v, str) else v for k, v in case.get("settings", {}).items()}}
        server = None
        if "listen" in case:
            server = socket.create_server(("127.0.0.1", 0))
            values["DB_POSTGRESQL_PORT"] = str(server.getsockname()[1])
            if not case["listen"]:
                server.close()
        for key, value in values.items():
            setattr(settings, key, value)
        for key in ("API_TOKEN",):
            os.environ.pop(key, None)
        os.environ.update(case.get("env", {}))
        runner = DoctorRunner(fix=bool(case.get("fix")), deep=bool(case.get("deep")))
        check(runner)
        text = json.dumps([finding.to_dict() for finding in runner.report.findings], ensure_ascii=False).replace(str(root), "{root}")
        if server is not None:
            server.close()
            text = text.replace(values["DB_POSTGRESQL_PORT"], "{port}")
        out = {**case, "findings": json.loads(text)}
        if case.get("fix"):
            # 重新生成的令牌是随机的，只记录是否生成与是否写入文件。
            env_file = Path(os.environ["CONFIG_DIR"]) / "app.env"
            generated = settings.API_TOKEN or ""
            out["generated"] = len(generated) >= 16
            out["written"] = out["generated"] and generated in env_file.read_text()
        for key in case.get("env", {}):
            os.environ.pop(key, None)
        return out

    def ports(case: dict[str, Any]) -> dict[str, Any]:
        tables: dict[bool, list[str]] = {False: [], True: []}
        for number, item in enumerate(case["listeners"]):
            address = "0" * (32 if item["v6"] else 8)
            tables[item["v6"]].append(f"{number}: {address}:{item['port']:04X} {address}:0000 {item['state']} 00000000:00000000 00:00000000 00000000 0 0 {item['inode']} 1 0 100 0 0 10 0\n")
        tree = ops.tree(*(ops.proc(pid, name, "S", 0, 1, cmdline=cmdline) for pid, name, cmdline in case["processes"]))
        head = "sl local_address rem_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode\n"
        files = {**tree["files"], "net/tcp": head + "".join(tables[False]), "net/tcp6": head + "".join(tables[True]), "net/udp": head, "net/udp6": head}
        links = {f"{pid}/fd/{item['inode']}": f"socket:[{item['inode']}]" for item in case["listeners"] for pid in item["owners"]}

        def check(runner: Any) -> None:
            for pid, _, _ in case["processes"]:
                (root / "proc" / str(pid) / "fd").mkdir()
            for path, target in links.items():
                (root / "proc" / path).symlink_to(target)
            psutil.PROCFS_PATH = str(root / "proc")
            for name, port in (("backend", 3001), ("frontend", 3000)):
                checks._check_port(runner, name=name, port=port, managed_process=None)  # noqa: SLF001

        out = run({**case, "files": {f"proc/{path}": content for path, content in files.items()}}, check)
        psutil.PROCFS_PATH = "/proc"
        return {**out, "links": {f"proc/{path}": target for path, target in links.items()}}

    def docker(runner: Any) -> None:
        checks.Path = lambda path: root / path.lstrip("/")
        try:
            checks._check_docker(runner)  # noqa: SLF001
        finally:
            checks.Path = real_path

    groups = {
        "logs": [run(case, checks._check_logs) for case in LOGS],  # noqa: SLF001
        "config": [run(case, checks._check_config) for case in CONFIG],  # noqa: SLF001
        "database": [run(case, checks._check_postgresql_database) for case in DATABASE],  # noqa: SLF001
        "backups": [run(case, checks._check_database_backups) for case in BACKUPS],  # noqa: SLF001
        "frontend": [run(case, checks._check_frontend_assets) for case in FRONTEND],  # noqa: SLF001
        "modules": [run(case, checks._check_runtime_modules) for case in RUNTIME],  # noqa: SLF001
        "docker": [run(case, docker) for case in DOCKER],
        "ports": [ports(case) for case in PORTS],
    }
    shutil.rmtree(sandbox)

    reports = []
    environment = {"runtime": "Docker", "platform": "Linux", "config_path": "/config"}
    for names in REPORTS:
        items = [FINDINGS[name] for name in names]
        report = DoctorReport(generated_at=dt.datetime(2026, 12, 22, 8, 0, 0, 123456), version="v3.0.0", environment=environment)
        for item in items:
            report.add_finding(DoctorFinding(**{**item, "severity": DoctorSeverity(item["severity"]), "status": DoctorFindingStatus(item["status"])}))
        reports.append({"findings": items, "json": report.to_dict(), "text": format_text_report(report), "exit_code": report.exit_code()})
    runner = DoctorRunner()
    order = [check.__name__ for check in checks.default_checks()]

    def broken(_runner: Any) -> None:
        raise ValueError("示例")

    from app.doctor import runner as module  # noqa: PLC0415

    broken.__name__ = "_check_logs"
    module.default_checks = lambda: [broken]
    return {"now": NOW, "settings": {k: v for k, v in baseline.items() if k != "CONFIG_DIR"}, "checks": order, "environment": sorted(runner.report.environment),
            "failed_check": [finding.to_dict() for finding in runner.run().findings], "groups": groups, "reports": reports}


CHILDREN = {"nettest": child_nettest, "doctor": child_doctor}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    counts = []
    for name, note in (
        ("nettest", {"timed": "是否给出耗时，具体数值不比较", "{port}": "本机服务的端口", "{release}": "本机的内核版本"}),
        ("doctor", {"{root}": "临时目录", "{port}": "临时端口"}),
    ):
        document = transfer._run_child(name, python_repo)  # noqa: SLF001
        if name == "nettest":
            # 默认浏览器标识带有导出时所在机器的内核版本。
            document = json.loads(json.dumps(document).replace(platform.release(), "{release}"))
            size = {key: len(document[key]) for key in ("catalogues", "addresses", "redirects", "runs", "wire")}
        else:
            size = {**{key: len(cases) for key, cases in document["groups"].items()}, "reports": len(document["reports"])}
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **size, "normalization": note})  # noqa: SLF001
        transfer._write(output / f"{name}.json", {"meta": meta, **document})  # noqa: SLF001
        counts.append(f"{name} {size}")
    print(f"{'，'.join(counts)}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
