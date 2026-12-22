#!/usr/bin/env python3
"""
从 Python 版导出仪表盘、日志与运行控制接口契约（工单 #92）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_system_ops_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/system_ops

输出：

- ``logs.json``：日志读取、下载、末尾查询、进度与重启接口。普通请求逐个记录响应；实时流直接驱动端点的响应体，按
  轮询分段记录。重启端口是只计数的替身，不会重启任何东西。
- ``host.json``：进程列表与网络流量。psutil 读取临时目录里合成的 ``procfs``，时钟固定。
- ``modules.json``：模块连接测试。管理器与各模块的 ``test`` 是真实代码，外部请求与客户端是替身，不访问网络。

不需要数据库。超过 2000 字的文本只记录字数、SHA-256 与结尾；写入日志的长内容记为若干 ``[文本, 重复次数]``。
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_system_ops_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


activity = _load("export_subscribe_activity_contract")
base, transfer = activity.base, activity.transfer
put, append, rename, link = activity.put, activity.append, activity.rename, activity.link
ADMIN, USER = base.ADMIN, base.USER
START = activity.execution.START


# ---------------------------------------------------------------------------
# 样例：日志、进度与重启
# ---------------------------------------------------------------------------
def get(path: str, user: str = ADMIN, **query: Any) -> dict[str, Any]:
    out: dict[str, Any] = {"path": path, "user": user}
    if query:
        out["query"] = {key: str(value) for key, value in query.items()}
    return out


def logging(user: str = ADMIN, **query: Any) -> dict[str, Any]:
    return get("/system/logging", user, **query)


def download(name: str, user: str = ADMIN) -> dict[str, Any]:
    return get(f"/system/logging/download/{name}", user)


def read(user: str = ADMIN, **query: Any) -> dict[str, Any]:
    return get("/system/logs/read", user, **query)


def follow(length: int | None, *actions: Any, logfile: str | None = None) -> dict[str, Any]:
    """日志实时流；每个动作（``None`` 为没有动作）之后轮询一次。"""
    return {"stream": {"length": length, "logfile": logfile}, "actions": list(actions)}


def progress(key: str, *actions: Any) -> dict[str, Any]:
    return {"progress": key, "actions": list(actions)}


def step(action: str, key: str = "search", **args: Any) -> dict[str, Any]:
    return {"op": action, "key": key, **args}


def big(path: str, *parts: tuple[str, int]) -> dict[str, Any]:
    """写入由重复文本组成的大文件。"""
    return {**put(path, ""), "parts": [list(part) for part in parts]}


def expand(action: dict[str, Any]) -> dict[str, Any]:
    if "parts" not in action:
        return action
    return {**action, "content": "".join(text * count for text, count in action["parts"])}


def shorten(value: Any) -> Any:
    """长文本换成字数、摘要与结尾。"""
    if isinstance(value, str) and len(value) > 2000:
        return {"chars": len(value), "sha256": hashlib.sha256(value.encode()).hexdigest(), "end": value[-100:]}
    if isinstance(value, dict):
        return {key: shorten(item) for key, item in value.items()}
    return [shorten(item) for item in value] if isinstance(value, list) else value


def rows(count: int, start: int = 0) -> str:
    return "".join(f"【INFO】2026-12-10 08:00:00,000 示例.py - 第 {index} 行\n" for index in range(start, start + count))


RECORDS = (
    "没有级别的开头\n续行\n"
    "【INFO】1 - 开始\n"
    "【ERROR】2 - 出错\nTraceback (most recent call last):\n  File \"a.py\"\nValueError: Bad Value\n"
    "【WARNING】3 - 警告\n\n"
    "【DEBUG】4 - 调试 KEY\n"
    "【info】5 - 小写级别不算新记录\n"
    " 【INFO】6 - 前面有空格\n"
    "【CRITICAL】7 - 严重\r\n"
    "【INFO】8 - 末尾没有换行"
)
#: 不能读到的文件名：离开日志目录、绝对路径、编码绕过、其他文件类型
ESCAPES = (
    "../secret.log", "plugins/../../secret.log", "..\\secret.log", "/etc/passwd", "/etc/hostname.log", "%2e%2e/secret.log",
    "..%2Fsecret.log", "....//secret.log", "plugins", "plugins/", ".", "..", "moviepilot", "moviepilot.log.1", "note.txt", ".log",
    "out.log", "linked/secret.log", "missing.log", "plugins/missing.log", "moviepilot.log/x.log", "~/secret.log", "长" * 100 + ".log",
)


def log_scenarios() -> list[dict[str, Any]]:
    tree = [
        put("moviepilot.log", rows(3)), put("moviepilot.log.1", "旧\n"), put("note.txt", "文本\n"),
        put("plugins/demo.log", "【INFO】插件\n"), put("plugins/Upper.LOG", "【INFO】大写后缀\n"),
        put("../secret.log", "目录外\n"), link("out.log", "../secret.log"), link("linked", ".."), link("inside.log", "moviepilot.log"),
    ]
    main = "moviepilot.log"
    return [
        {"name": "倒序全文", "steps": [
            put(main, "一\n二\r\n三\r四\n\n五"), logging(length=-1), put(main, ""), logging(length=-1),
            put(main, "\n"), logging(length=-1, logfile=main), put("plugins/demo.log", "甲\n乙\n"),
            logging(length=-1, logfile="plugins/demo.log"), logging(length=-1, logfile=""), logging(length=-1, logfile="./plugins//demo.log"),
        ]},
        {"name": "没有日志", "steps": [
            logging(length=-1), logging(length=5), logging(length=-1, logfile="subscriptions/1.log"), read(), download("moviepilot"),
        ]},
        {"name": "文件名限制", "steps": [
            *tree, *(logging(length=-1, logfile=name) for name in ESCAPES), *(logging(length=5, logfile=name) for name in ESCAPES[:9]),
            *(read(logfile=name) for name in (*ESCAPES, "", "  ", " moviepilot.log ", "plugins\\demo.log", "\\etc\\a.log", "plugins/Upper.LOG")),
            logging(length=-1, logfile="plugins/Upper.LOG"), logging(length=-1, logfile="inside.log"), read(logfile="inside.log"),
            logging(length=-1, logfile="plugins/../moviepilot.log"), read(logfile="plugins/../moviepilot.log"),
        ]},
        {"name": "权限与参数", "steps": [
            *tree[:1], logging(USER, length=-1), logging(USER), logging(USER, length="x"), logging(length="x"), download("moviepilot", USER),
            read(USER), read(tail=0), read(tail=1001), read(tail="x"), read(logfile="a" * 256), read(level="a" * 65), read(keyword="a" * 201),
            get("/system/restart", USER), read(USER, logfile="../secret.log"),
        ]},
        {"name": "归档", "steps": [
            put(main, "当前\n", 1_796_889_600), put("moviepilot.log.1", "一\n", 1_796_800_000), put("moviepilot.log.2", "二\n", 1_796_850_000),
            put("moviepilot.logs", "别的\n"), put("plugins/moviepilot.log", "同名插件\n"), put("plugins/demo.log", "【ERROR】插件\n"),
            put("plugins/demo.log.1", "备份\n"), put("plugins/demo2.log", "别的插件\n"), put("plugins/only.log.1", "只有备份\n"),
            *(download(name) for name in ("moviepilot", "MoviePilot", "%20moviepilot%20", "demo", "DEMO", "only", "missing", "a.b", "a%2Fb",
                                          "%2E%2E", "..%2Fmoviepilot", "插件", "subscriptions%2F1", "demo%00", "plugins")),
        ]},
        {"name": "归档最多十个", "steps": [
            *(put(f"moviepilot.log.{index}", f"{index}\n", 1_796_889_600 - index) for index in range(1, 13)), download("moviepilot"),
            put(main, "当前\n"), download("moviepilot"),
        ]},
        {"name": "归档里的符号链接", "steps": [
            put(main, "当前\n"), put("../secret.log", "目录外\n"), link("moviepilot.log.1", "../secret.log"), download("moviepilot"),
        ]},
        {"name": "末尾记录", "steps": [
            put(main, RECORDS), read(), read(tail=1), read(tail=3), read(level="ERROR"), read(level="error, warn"), read(level="fatal/crit info"),
            read(level=","), read(level="无"), read(keyword="KEY"), read(keyword="bad value"), read(keyword="  "), read(keyword=" 没有 "),
            read(level="INFO", keyword="末尾"), read(tail=2, level="INFO"), put(main, ""), read(), put(main, "\n"), read(),
        ]},
        {"name": "末尾记录的长度上限", "steps": [
            big(main, (rows(3), 1000)), read(tail=1000), big(main, ("【ERROR】", 1), ("长", 50_000)), read(tail=1),
            big(main, (rows(2) + "【ERROR】", 1), ("长", 50_000)), read(), big(main, ("首行", 200_000), ("\n", 1), (rows(3), 10_000)), read(tail=2),
        ]},
        {"name": "实时跟随", "steps": [
            put(main, rows(5)),
            follow(2, None, append(main, rows(2, 5)), append(main, "【ERROR】半行"), append(main, "，补全\n\n"),
                   rename(main, "moviepilot.log.1"), put(main, "【INFO】新文件\n"), put(main, "【INFO】截断\n")),
            follow(None), follow(0), follow(-2, append(main, "【INFO】负数之后\n")), follow(1000),
        ]},
        {"name": "跟随从大文件的末尾开始", "steps": [
            big(main, (rows(5), 1000)), follow(3, append(main, rows(1, 5000))), follow(-3), logging(length=-1),
        ]},
        {"name": "先打开还没有产生的订阅日志", "steps": [
            follow(5, put("subscriptions/7.log", "【INFO】开始\n"), None, logfile="subscriptions/7.log"),
            logging(logfile="subscriptions/0.log"), logging(logfile="subscriptions/x.log"), logging(logfile="other/7.log"),
        ]},
        {"name": "进度", "steps": [
            progress("search", step("start"), step("update", value=12.5, text="正在搜索 甲", data={"n": [1, None], "site": "甲"}),
                     step("update", value=130.5), step("update", key="other", text="别的键"), step("end"), step("update", text="结束后")),
            progress("search"), progress("missing"), progress("a.b-c"), get("/system/progress/search/x"),
        ]},
        {"name": "重启", "steps": [
            {"control": {"can": False, "result": [True, "不应调用"]}}, get("/system/restart"),
            {"control": {"can": True, "result": [True, ""]}}, get("/system/restart"),
            {"control": {"can": True, "result": [False, "容器内 supervisor 未安装"]}}, get("/system/restart"), get("/system/restart", USER),
        ]},
    ]


# ---------------------------------------------------------------------------
# 样例：进程与网络
# ---------------------------------------------------------------------------
BOOT = 1_796_000_000
NOW = "2026-12-22T08:00:00.700000+00:00"
SECRET = "synthetic-argument-secret"


def proc(pid: int, name: str, state: str, started: int, pages: int, exe: str | None = None, cmdline: str = "") -> dict[str, Any]:
    """一个进程的 ``stat``、``statm``、``cmdline`` 与 ``exe`` 链接；``started`` 为启动后的时钟节拍。"""
    fields = [state, "1", str(pid), str(pid), "0", "-1", "4194560", *(["0"] * 12), str(started), "1000000", str(pages), *(["0"] * 28)]
    files = {f"{pid}/stat": f"{pid} ({name}) {' '.join(fields)}\n", f"{pid}/statm": f"{pages * 4} {pages} 10 1 0 {pages} 0\n",
             f"{pid}/cmdline": cmdline, f"{pid}/environ": f"TOKEN={SECRET}\0"}
    return {"files": files, "links": {f"{pid}/exe": exe} if exe else {}}


def tree(*items: dict[str, Any], **extra: str) -> dict[str, Any]:
    out: dict[str, Any] = {"files": {"stat": f"cpu 1 2 3 4\nbtime {BOOT}\nprocesses 1\n", **extra}, "links": {}}
    for item in items:
        out["files"].update(item["files"])
        out["links"].update(item["links"])
    return out


LONG = "a-very-long-process-name"
PROCESSES = [
    {"name": "状态、内存与运行时长", "tree": tree(
        proc(1, "init", "S", 0, 0), proc(10, "tini (x) y", "R", 6_636_800, 256), proc(9, "worker", "D", 66_368_69, 25_600, cmdline=f"/bin/worker\0--token\0{SECRET}\0"),
        proc(300, "gone", "Z", 100, 0), proc(4, "stopped", "T", 8_640_100, 13), proc(5, "half", "S", 1, 6_413), proc(6, "tie", "I", 1, 64),
        proc(7, "名称", "S", 88_646_670, 999))},
    {"name": "补全被截断的名称", "tree": tree(
        proc(1, LONG[:15], "S", 0, 1, f"/usr/bin/{LONG}", f"/usr/bin/{LONG}\0--password\0{SECRET}\0"),
        proc(2, "fourteen-chars", "S", 0, 1, "/usr/bin/fourteen-chars-and-more", "/usr/bin/fourteen-chars-and-more\0"),
        proc(3, "renamed-by-prct", "S", 0, 1, "/usr/bin/python3", f"python3\0-c\0{SECRET}\0"))},
    {"name": "脚本名称", "intended": "只用可执行文件名补全", "tree": tree(
        proc(1, LONG[:15], "S", 0, 1, "/usr/bin/python3", f"/opt/{LONG}\0{SECRET}\0"))},
    {"name": "没有进程", "tree": tree()},
]


def dev(**counts: tuple[int, int]) -> str:
    """``net/dev``：每个网卡的接收与发送字节数。"""
    head = "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop\n"
    return head + "".join(f"{name:>6}: {received} 1 0 0 0 0 0 0 {sent} 2 0 0 0 0 0 0\n" for name, (received, sent) in counts.items())


NETWORK = [
    {"name": "多个网卡求和", "before": dev(lo=(10, 10), eth0=(1000, 100)), "after": dev(lo=(15, 15), eth0=(6000, 400))},
    {"name": "没有变化", "before": dev(lo=(10, 10)), "after": dev(lo=(10, 10))},
    {"name": "计数回绕", "before": dev(eth0=(5000, 4000)), "after": dev(eth0=(100, 4100))},
    {"name": "网卡消失", "before": dev(lo=(10, 10), eth0=(5000, 4000)), "after": dev(lo=(11, 12))},
    {"name": "网卡出现", "before": dev(lo=(10, 10)), "after": dev(lo=(10, 10), eth0=(7, 8))},
    {"name": "只取一项", "query": {"page": "1", "count": "1"}, "before": dev(lo=(1, 1)), "after": dev(lo=(4, 3))},
    {"name": "没有网卡", "before": dev(), "after": dev()},
    {"name": "读不到统计", "before": None, "after": None},
]


# ---------------------------------------------------------------------------
# 样例：模块连接测试
# ---------------------------------------------------------------------------
def module(name: str, module_id: str, **extra: Any) -> dict[str, Any]:
    return {"name": name, "module": module_id, **extra}


def directory(**extra: Any) -> dict[str, Any]:
    return {"name": "目录", "storage": "local", "download_path": "{root}/download", "library_storage": "local",
            "library_path": "{root}/library", "transfer_type": "link", **extra}


def instance(name: str | None, state: str = "up") -> dict[str, Any]:
    """``up`` 可用，``down`` 不可用，``broken`` 初始化失败，``raising`` 测试时抛出异常。"""
    return {"name": name, "state": state}


def module_scenarios() -> list[dict[str, Any]]:
    probes = [
        module(f"{module_id} 响应 {status}", module_id, status=status)
        for module_id in ("DoubanModule", "FanartModule", "TheMovieDbModule") for status in (200, 204, 302, 401, 404, 500, None)
    ]
    files = [
        module("未设置目录", "FileManagerModule", directories=[]),
        module("目录可用", "FileManagerModule", directories=[directory()]),
        *(module(f"目录：{label}", "FileManagerModule", directories=[directory(**extra)]) for label, extra in (
            ("下载目录未设置", {"download_path": ""}), ("下载目录为空值", {"download_path": None}), ("名称为空值", {"name": None, "download_path": None}),
            ("下载目录不存在", {"download_path": "{root}/missing"}), ("不整理时不看媒体库", {"transfer_type": "", "library_path": None}),
            ("媒体库目录未设置", {"library_path": ""}), ("媒体库目录不存在", {"library_path": "{root}/missing"}),
            ("硬链接跨盘", {"library_path": "/proc"}), ("引用链接跨盘", {"library_path": "/proc", "transfer_type": "reflink"}),
            ("复制可以跨盘", {"library_path": "/proc", "transfer_type": "copy"}), ("移动", {"transfer_type": "move"}),
            ("软链接", {"transfer_type": "softlink"}), ("不支持的整理方式", {"transfer_type": "rclone_copy"}),
            ("没有实现的存储", {"storage": "alipan", "transfer_type": "copy"}), ("没有设置存储", {"storage": None}),
            ("存储实例", {"storage": "st-local"}), ("存储实例不支持的整理方式", {"storage": "st-local", "transfer_type": "bogus"}),
            ("已删除的实例", {"storage": "storage_deleted", "transfer_type": "bogus"}), ("远端媒体库", {"library_storage": "alipan", "library_path": "/x"}),
            ("远端下载目录", {"storage": "alipan", "download_path": "/x", "transfer_type": "link"}),
        )),
        module("首个问题", "FileManagerModule", directories=[
            directory(), directory(name="乙", download_path="{root}/missing"), directory(name="丙", library_path="")]),
    ]
    groups = ("EmbyModule", "QbittorrentModule", "TelegramModule", "WechatModule", "WechatClawBotModule")
    instances = [
        module(f"{module_id}：{label}", module_id, instances=items)
        for module_id in groups for label, items in (
            ("全部可用", [instance("甲"), instance("乙")]), ("其中一个不可用", [instance("甲"), instance("乙", "down"), instance("丙", "down")]),
            ("其中一个初始化失败", [instance("甲", "down"), instance("乙", "broken")]), ("初始化失败的没有名称", [instance("甲"), instance("", "broken")]),
            ("全部初始化失败", [instance("乙", "broken")]), ("没有实例", []),
        )
    ]
    return [
        *probes, *files, *instances, module("企业微信取令牌重试用尽", "WechatModule", instances=[instance("甲", "raising")]),
        module("过滤", "FilterModule"), module("有站点", "IndexerModule", indexers=1), module("没有站点", "IndexerModule", indexers=0),
        module("数据库可用", "PostgreSQLModule"), module("关闭的模块", "FanartModule", disabled=True),
        *(module(f"不移植或未知：{name}", name) for name in ("PlexModule", "JellyfinModule", "TransmissionModule", "SlackModule", "missing", "filtermodule")),
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _application(python_repo: str, routers: dict[str, Any], overrides: dict[Any, Any]) -> Any:
    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from types import SimpleNamespace  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return SimpleNamespace(is_active=True, **base.PRINCIPALS[request.headers["x-contract-user"]])

    def resource(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], purpose="resource")

    principal.__annotations__ = resource.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    for prefix, router in routers.items():
        app.include_router(router, prefix="/api/v1" + prefix)
    # 超级管理员检查本身不替换。
    app.dependency_overrides.update({
        auth_deps.get_current_active_user_async: principal, auth_deps.get_current_active_user: principal,
        access.verify_resource_token: resource, access.verify_token: resource, **overrides})
    client = TestClient(app, raise_server_exceptions=False)
    shown = ("content-type", "cache-control", "content-disposition", "x-accel-buffering")

    def exchange(request: dict[str, Any]) -> dict[str, Any]:
        import io  # noqa: PLC0415
        import zipfile  # noqa: PLC0415

        response = client.request("GET", "/api/v1" + request["path"], params=request.get("query"),
                                  headers={"x-contract-user": request.get("user", ADMIN)})
        out: dict[str, Any] = {"status": response.status_code, "headers": {h: response.headers[h] for h in shown if h in response.headers}}
        kind = response.headers.get("content-type", "")
        if kind.startswith("application/json"):
            out["json"] = response.json()
        elif kind == "application/zip":
            with zipfile.ZipFile(io.BytesIO(response.content)) as archive:
                out["zip"] = [[item.filename, archive.read(item).decode(), item.compress_type] for item in archive.infolist()]
        else:
            out["text"] = response.content.decode()
        return out

    exchange.headers = lambda response: {h: response.headers[h] for h in shown if h in response.headers}  # type: ignore[attr-defined]
    return exchange


def _empty(root: Path) -> None:
    for item in root.iterdir():
        shutil.rmtree(item) if item.is_dir() and not item.is_symlink() else item.unlink()


def child_logs(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    activity._setup(payload["python_repo"])  # noqa: SLF001
    import asyncio  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app.api import context  # noqa: PLC0415
    from app.api.endpoints import system  # noqa: PLC0415
    from app.application.system import SystemService  # noqa: PLC0415
    from app.runtime.progress import AsyncProgressHelper  # noqa: PLC0415
    from app.startup.composition import system as composition  # noqa: PLC0415

    system.datetime = sys.modules["app.application.subscription.sitebudget"].datetime
    sandbox = Path(tempfile.mkdtemp(prefix="mp-ops-"))
    root = sandbox / "logs"
    settings = SimpleNamespace(get=lambda key: {"LOG_PATH": root, "PROJECT_NAME": "MoviePilot"}[key])
    system.get_runtime_settings = lambda: settings
    control: dict[str, Any] = {"can": False, "result": [False, ""], "calls": 0}

    class Control:
        """只计数，不重启。"""

        def can_restart(self) -> bool:
            return control["can"]

        def restart(self) -> tuple[bool, str]:
            control["calls"] += 1
            return tuple(control["result"])

    service = SystemService.__new__(SystemService)
    service.settings, service._logs, service._control = settings, composition._FileLogAdapter(settings), Control()  # noqa: SLF001
    host = SimpleNamespace(system=service)
    exchange = _application(payload["python_repo"], {"/system": system.router}, {context.get_host_runtime: lambda: host})

    async def drive(open_: Any, module_: Any, actions: list[Any], act: Any) -> dict[str, Any]:
        """每次轮询结束（轮询间隔开始）时交还控制，取走这一次轮询产生的全部输出。"""
        ticks, go = asyncio.Semaphore(0), asyncio.Semaphore(0)
        real = asyncio.sleep

        async def pause(delay: float) -> None:
            if delay == 0.5:
                ticks.release()
                await go.acquire()
            else:
                await real(delay)

        async def connected() -> bool:
            return False

        original = module_.asyncio
        module_.asyncio = SimpleNamespace(sleep=pause, to_thread=asyncio.to_thread, CancelledError=asyncio.CancelledError)
        response = await open_(SimpleNamespace(is_disconnected=connected, cookies={}))
        output: list[str] = []

        async def consume() -> None:
            async for part in response.body_iterator:
                output.append(part)

        reader = asyncio.ensure_future(consume())
        segments = []
        for index in range(len(actions) + 1):
            if index:
                if actions[index - 1]:
                    await act(actions[index - 1])
                go.release()
            await ticks.acquire()
            segments.append("".join(output))
            output.clear()
        reader.cancel()
        await asyncio.gather(reader, return_exceptions=True)
        module_.asyncio = original
        response.headers.setdefault("content-type", response.media_type)
        return {"headers": exchange.headers(response), "segments": segments}

    async def touch(action: dict[str, Any]) -> None:
        activity._touch(root, action)  # noqa: SLF001

    async def change(action: dict[str, Any]) -> None:
        helper = AsyncProgressHelper(action["key"])
        await getattr(helper, action["op"])(**{key: value for key, value in action.items() if key not in ("op", "key")})

    def perform(item: dict[str, Any]) -> dict[str, Any]:
        if "file" in item:
            activity._touch(root, expand(item))  # noqa: SLF001
            return item
        if "control" in item:
            control.update(item["control"], calls=0)
            return item
        if "stream" in item:
            stream = item["stream"]
            opened = lambda request: system._get_logging_impl(request, stream["length"], stream["logfile"], None, host)  # noqa: E731, SLF001
            return {**item, "response": asyncio.run(drive(opened, composition, item["actions"], touch))}
        if "progress" in item:
            opened = lambda request: system.get_progress(request, item["progress"], None)  # noqa: E731
            return {**item, "response": asyncio.run(drive(opened, system, item["actions"], change))}
        out = {"request": item, "response": exchange(item)}
        if item["path"] == "/system/restart":
            out["restarts"] = control["calls"]
        return out

    scenarios = []
    for scenario in log_scenarios():
        _empty(sandbox)
        root.mkdir()
        scenarios.append({"name": scenario["name"], "steps": [perform(item) for item in scenario["steps"]]})
    shutil.rmtree(sandbox)
    return {"start": START, "principals": base.PRINCIPALS, "scenarios": shorten(scenarios)}


def child_host(payload: dict[str, Any]) -> dict[str, Any]:
    activity._setup(payload["python_repo"])  # noqa: SLF001
    import time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    import psutil  # noqa: PLC0415

    from app.adapters.system import host  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.endpoints import dashboard  # noqa: PLC0415

    class Fixed(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return dt.datetime.fromisoformat(NOW).astimezone(tz).replace(tzinfo=tz)

    host.datetime = SimpleNamespace(datetime=Fixed)
    root = Path(tempfile.mkdtemp(prefix="mp-proc-"))
    psutil.PROCFS_PATH = str(root)
    exchange = _application(payload["python_repo"], {"/dashboard": dashboard.router}, {access.verify_apitoken: lambda: "token"})

    def write(path: str, content: str | None) -> None:
        target = root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        if content is None:
            target.unlink(missing_ok=True)
        else:
            target.write_text(content, encoding="utf-8")

    processes = []
    for case in PROCESSES:
        _empty(root)
        psutil.process_iter.cache_clear()
        for path, content in case["tree"]["files"].items():
            write(path, content)
        for path, target in case["tree"]["links"].items():
            (root / path).symlink_to(target)
        processes.append({**case, "response": exchange({"path": "/dashboard/processes"})})
    network = []
    real_sleep = time.sleep
    for case in NETWORK:
        _empty(root)
        psutil.net_io_counters.cache_clear()
        write("net/dev", case["before"])
        time.sleep = lambda seconds, case=case: write("net/dev", case["after"]) if seconds == 1 else real_sleep(seconds)
        network.append({**case, "response": exchange({"path": "/dashboard/network2", "query": case.get("query")})})
    time.sleep = real_sleep
    shutil.rmtree(root)
    return {"now": NOW, "clock_ticks": os.sysconf("SC_CLK_TCK"), "page_size": os.sysconf("SC_PAGE_SIZE"), "secret": SECRET,
            "processes": processes, "network": network}


def child_modules(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    activity._setup(payload["python_repo"])  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    import requests  # noqa: PLC0415

    from app.api.endpoints import module as endpoint  # noqa: PLC0415
    from app.application import storage  # noqa: PLC0415
    from app.modules import (  # noqa: PLC0415
        douban, emby, fanart, filter as filtering, indexer, postgresql, qbittorrent, telegram, themoviedb, wechat, wechatclawbot,
    )
    from app.modules.filemanager import module as filemanager  # noqa: PLC0415
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
    from app.modules.wechat.wechat import RetryException  # noqa: PLC0415
    from app.runtime.extensions.module import manager  # noqa: PLC0415
    from app.schemas.system import StorageConf, TransferDirectoryConf  # noqa: PLC0415

    root = Path(tempfile.mkdtemp(prefix="mp-modules-")).resolve()
    (root / "download").mkdir()
    (root / "library").mkdir()
    current: dict[str, Any] = {}
    sent: list[dict[str, Any]] = []

    class Requests:
        """记录外部请求，返回样例里的状态码。"""

        def __init__(self, ua: Any = None, proxies: Any = None) -> None:
            self.ua, self.proxies = ua, proxies

        def get_res(self, url: str) -> Any:
            sent.append({"url": url, "ua": self.ua, "proxies": self.proxies})
            if current["status"] is None:
                return None
            response = requests.Response()
            response.status_code = current["status"]
            return response

    values = {"TMDB_API_DOMAIN": "api.tmdb.example", "TMDB_API_KEY": "synthetic-key", "PROXY": None}
    real_setting = themoviedb.get_runtime_setting
    themoviedb.get_runtime_setting = lambda key, *args: values[key] if key in values else real_setting(key, *args)
    douban.RequestUtils = fanart.RequestUtils = themoviedb.RequestUtils = Requests
    indexer.SitesHelper = lambda: SimpleNamespace(get_indexers=lambda: [{}] * current["indexers"])
    postgresql.get_database_governance = lambda: SimpleNamespace(test=lambda: None)
    storages = [StorageConf(id="local", type="local", name="本地", config={}), StorageConf(id="st-local", type="local", name="本地二", config={})]
    storage.StorageHelper.get_storagies = staticmethod(lambda: storages)
    classes = {
        "DoubanModule": douban.DoubanModule, "FanartModule": fanart.FanartModule, "TheMovieDbModule": themoviedb.TheMovieDbModule,
        "FileManagerModule": filemanager.FileManagerModule, "FilterModule": filtering.FilterModule, "IndexerModule": indexer.IndexerModule,
        "PostgreSQLModule": postgresql.PostgreSQLModule, "EmbyModule": emby.EmbyModule, "QbittorrentModule": qbittorrent.QbittorrentModule,
        "TelegramModule": telegram.TelegramModule, "WechatModule": wechat.WechatModule, "WechatClawBotModule": wechatclawbot.WechatClawBotModule,
    }

    def client(state: str) -> Any:
        up = state == "up"

        def get_state() -> bool:
            if state == "raising":
                raise RetryException("获取微信access_token失败，重试中...")
            return up

        return SimpleNamespace(
            is_inactive=lambda: not up, reconnect=lambda: None, get_user=lambda: "1" if up else None, get_state=get_state,
            transfer_info=lambda: {"dl_info_speed": 0} if up else None,
            test_connection=lambda: (True, "连接正常") if up else (False, "未登录，请先扫码完成绑定"))

    def expand(value: Any) -> Any:
        return value.replace("{root}", str(root)) if isinstance(value, str) else value

    def running(module_id: str) -> Any:
        """运行中的模块；关闭、未知或全部实例初始化失败时为 ``None``。"""
        items = current.get("instances")
        if module_id not in classes or current.get("disabled") or items == []:
            return None
        module_ = classes[module_id].__new__(classes[module_id])
        if items is not None:
            ready = {item["name"]: client(item["state"]) for item in items if item["state"] != "broken"}
            if not ready:
                return None
            module_.get_instances = lambda: ready
            module_.get_init_errors = lambda: {item["name"]: "{error}" for item in items if item["state"] == "broken"}
        if "directories" in current:
            confs = [TransferDirectoryConf(**{k: expand(v) for k, v in conf.items()}) for conf in current["directories"]]
            module_.directoryhelper = SimpleNamespace(get_dirs=lambda: confs)
            module_._storage_schemas = [LocalStorage]  # noqa: SLF001
        return module_

    def snapshot(_: str) -> Any:
        states = manager.CapabilityLifecycleState
        failed = bool(current.get("instances"))
        return SimpleNamespace(lifecycle=states.FAILED if failed else next(s for s in states if s is not states.FAILED),
                               error="{error}" if failed else None)

    handler = manager.ModuleManager.__new__(manager.ModuleManager)
    handler._runtime = SimpleNamespace(get_spec=classes.get, get_running=running, snapshot=snapshot)  # noqa: SLF001
    handler.get_running_module = running
    endpoint.get_module_manager = lambda: handler
    exchange = _application(payload["python_repo"], {"/system": endpoint.router}, {})
    scenarios = []
    for scenario in module_scenarios():
        current.clear()
        current.update(scenario)
        sent.clear()
        response = exchange({"path": f"/system/moduletest/{scenario['module']}", "user": USER})
        response = json.loads(json.dumps(response).replace(str(root), "{root}"))
        scenarios.append({**scenario, "requests": list(sent), "response": response})
    shutil.rmtree(root)
    return {"settings": values, "scenarios": scenarios}


CHILDREN = {"logs": child_logs, "host": child_host, "modules": child_modules}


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
        ("logs", {"segments": "实时流每次轮询产生的全部文本，第一段为连接建立时，其后与 actions 一一对应",
                  "restarts": "重启端口替身自上次 control 起被调用的次数"}),
        ("host", {"tree": "合成的 procfs：文件内容与符号链接"}),
        ("modules", {"{root}": "临时目录", "{error}": "实例初始化失败的原因"}),
    ):
        document = transfer._run_child(name, python_repo)  # noqa: SLF001
        if name == "host":
            size = {"processes": len(document["processes"]), "network": len(document["network"])}
        else:
            size = {"scenarios": len(document["scenarios"])}
            if name == "logs":
                size["steps"] = sum(len(s["steps"]) for s in document["scenarios"])
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **size, "normalization": note})  # noqa: SLF001
        transfer._write(output / f"{name}.json", {"meta": meta, **document})  # noqa: SLF001
        counts.append(f"{name} {size}")
    print(f"{'，'.join(counts)}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
