#!/usr/bin/env python3
"""
从 Python 版导出日志与 HTTP 客户端契约（工单 #26）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_log_http_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts

输出：

- ``log/cases.json``：用真实的 ``LoggerManager`` 与 ``NonBlockingFileHandler`` 写日志，记录文件与控制台的
  原始字节。调用来源（``_get_caller``）按场景注入，``datetime.now()`` 与 ``time.time_ns()`` 换成固定时钟，
  时区固定为 ``Asia/Shanghai``，关联 ID 由场景提供。
- ``log/rotation.json``：用 ``_get_rotating_handler`` 同款的 ``RotatingFileHandler`` + 文件格式（只把
  ``maxBytes``/``backupCount`` 换成小数值）写入，记录目录里每个文件的内容。
- ``http/units.json``：``cookie_parse``、代理转换、默认请求头、XML 声明编码与 HTML/XML 解码。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_log_http_contract.py"
TIMEZONE = "Asia/Shanghai"
UTC_OFFSET_SECONDS = 8 * 3600
BASE_PATH = "/usr/bin:/bin"

# 2025-12-06 13:46:40 +08:00 起的若干时刻（纳秒）。微秒部分挑了会触发浮点误差的值：
# 文件日志的毫秒由 datetime.timestamp() 的浮点小数部分乘 1000 后截断得到。
T0 = 1_765_000_000 * 10**9
TIMES = [
    T0 + 123_456_789,
    T0 + 1 * 10**9 + 1_000,
    T0 + 2 * 10**9 + 7_000_000,
    T0 + 3 * 10**9 + 999_999_999,
    T0 + 4 * 10**9 + 500_000,
    T0 + 5 * 10**9 + 289_000_000,
    T0 + 6 * 10**9 + 573_000_000,
    T0 + 7 * 10**9 + 1_000_000,
    T0 + 8 * 10**9 + 4_000_000,
    T0 + 9 * 10**9 + 999_000_000,
]

# ---------------------------------------------------------------------------
# 日志场景
# ---------------------------------------------------------------------------
# settings：写入 log_settings 的字段；events：依次执行的日志调用。
# 事件字段：method（日志方法）、caller（注入的调用文件名）、plugin（注入的插件名）、message、
# time（TIMES 下标）、cid（关联 ID，None 表示无请求上下文）、instance（绑定的插件实例）、
# scope（绑定的资源日志作用域，[category, id, operation, source]，嵌套用列表的列表）。
# overrides：场景开始前设置的插件实例等级覆盖 [instance, level, expires_at(ISO, 可空)]。

LOG_CASES: list[dict[str, Any]] = [
    {
        "id": "default_levels",
        "settings": {},
        "events": [
            {"method": "debug", "caller": "chain.py", "message": "调试信息不输出", "time": 0},
            {"method": "info", "caller": "chain.py", "message": "开始处理", "time": 0, "cid": "req-1"},
            {"method": "warning", "caller": "subscribe.py", "message": "订阅 A 无结果", "time": 1},
            {"method": "warn", "caller": "subscribe.py", "message": "warn 别名", "time": 2},
            {"method": "error", "caller": "downloader", "message": "下载失败：timeout", "time": 3, "cid": "abc.DEF:1-2"},
            {"method": "critical", "caller": "main.py", "message": "严重错误", "time": 4},
        ],
    },
    {
        "id": "debug_flag",
        "settings": {"DEBUG": True, "LOG_LEVEL": "ERROR"},
        "events": [
            {"method": "debug", "caller": "a.py", "message": "DEBUG=true 时全部输出", "time": 5},
            {"method": "info", "caller": "a.py", "message": "info", "time": 6},
        ],
    },
    {
        "id": "log_level_warning",
        "settings": {"LOG_LEVEL": "warning"},
        "events": [
            {"method": "info", "caller": "a.py", "message": "被过滤", "time": 5},
            {"method": "warning", "caller": "a.py", "message": "保留", "time": 6},
            {"method": "error", "caller": "a.py", "message": "保留", "time": 7},
        ],
    },
    {
        "id": "message_shapes",
        "settings": {},
        "events": [
            {"method": "info", "caller": "x.py", "message": "多行\n第二行\n  第三行", "time": 7},
            {"method": "info", "caller": "x.py", "message": "百分号 %s %(name)s 100%", "time": 8},
            {"method": "info", "caller": "x.py", "message": "", "time": 9},
            {"method": "info", "caller": "x.py", "message": "  前后空白  ", "time": 9},
            {"method": "info", "caller": "x.py", "message": "绑定账号 abcdefghijABCDEFGHIJ0123_- 与 绑定账号  short 及 绑定账号\tABCDEFGHIJKLMNOPQRSTU", "time": 9},
        ],
    },
    {
        "id": "plugin_routing",
        "settings": {},
        "events": [
            {"method": "info", "caller": "__init__.py", "plugin": "DemoPlugin", "message": "插件日志", "time": 1},
            {"method": "warning", "caller": "helper.py", "plugin": "DemoPlugin", "message": "插件警告", "time": 2, "cid": "p-1"},
            {"method": "info", "caller": "main.py", "message": "主程序日志", "time": 3},
            {"method": "error", "caller": "x.py", "plugin": "Other_Plugin", "message": "另一个插件", "time": 4},
        ],
    },
    {
        "id": "plugin_instance_override",
        "settings": {"LOG_LEVEL": "INFO"},
        "overrides": [
            ["Demo#1", " debug ", None],
            ["Demo#2", "ERROR", None],
            ["Demo#3", "DEBUG", "2000-01-01T00:00:00+00:00"],
        ],
        "events": [
            {"method": "debug", "caller": "d.py", "plugin": "Demo", "instance": "Demo#1", "message": "实例 1 放宽到 DEBUG", "time": 0},
            {"method": "warning", "caller": "d.py", "plugin": "Demo", "instance": "Demo#2", "message": "实例 2 收紧到 ERROR", "time": 1},
            {"method": "error", "caller": "d.py", "plugin": "Demo", "instance": "Demo#2", "message": "实例 2 ERROR 保留", "time": 2},
            {"method": "debug", "caller": "d.py", "plugin": "Demo", "instance": "Demo#3", "message": "实例 3 覆盖已过期", "time": 3},
            {"method": "debug", "caller": "d.py", "plugin": "Demo", "message": "未绑定实例按全局", "time": 4},
            {"method": "debug", "caller": "d.py", "instance": "Demo#1", "message": "宿主代码在实例上下文内也放宽", "time": 5},
        ],
    },
    {
        "id": "scoped_subscription",
        "settings": {},
        "events": [
            {"method": "debug", "caller": "sub.py", "message": "详情 A", "time": 0, "scope": [["subscriptions", 7, "op-1", "manual"]]},
            {"method": "debug", "caller": "sub.py", "message": "详情 A", "time": 1, "scope": [["subscriptions", 7, "op-1", "manual"]]},
            {"method": "debug", "caller": "sub.py", "message": "详情 A", "time": 2, "scope": [["subscriptions", 7, "op-1", "manual"]]},
            {"method": "debug", "caller": "sub.py", "message": "详情 A", "time": 3, "scope": [["subscriptions", 7, "op-1", "manual"]]},
            {"method": "info", "caller": "sub.py", "message": "运行结果", "time": 4, "scope": [["subscriptions", 7, "op-1", "manual"]], "cid": "s-1"},
            {"method": "scoped_info", "caller": "sub.py", "message": "仅资源摘要", "time": 5, "scope": [["subscriptions", 7, "op-1", "manual"]]},
            {"method": "info", "caller": "sub.py", "message": "嵌套同资源沿用外层轮次", "time": 6,
             "scope": [["subscriptions", 7, "op-1", "manual"], ["subscriptions", 7, "op-2", "timer"]]},
            {"method": "info", "caller": "sub.py", "message": "嵌套另一资源", "time": 7,
             "scope": [["subscriptions", 7, "op-1", "manual"], ["subscriptions", 8, "op-3", "timer"]]},
            {"method": "error", "caller": "sub.py", "plugin": "P", "message": "插件内资源日志", "time": 8, "scope": [["subscriptions", 9, "op-4", "api"]]},
            {"method": "scoped_info", "caller": "sub.py", "message": "无作用域时 scoped_info 不输出", "time": 9},
        ],
    },
    {
        "id": "scoped_detail_limit",
        "settings": {},
        "detail_burst": {"scope": ["subscriptions", 3, "op-9", "timer"], "count": 305, "time": 1},
        "events": [
            {"method": "debug", "caller": "sub.py", "message": "限额后 DEBUG 被抑制", "time": 2, "scope": [["subscriptions", 3, "op-9", "timer"]]},
            {"method": "info", "caller": "sub.py", "message": "限额后 INFO 仍输出", "time": 2, "scope": [["subscriptions", 3, "op-9", "timer"]]},
        ],
    },
    {
        "id": "custom_formats",
        "settings": {
            "LOG_FILE_FORMAT": "%(asctime)s|%(levelname)-8s|%(levelno)d|%(msecs)03d|%(msecs)d|%(name)s|%(correlation_id)5s|%(message).6s|100%%",
            "LOG_CONSOLE_FORMAT": "%(name)-12s%(leveltext)s %(levelno)+d %(created)f %(msecs)s %(asctime)s %(message)-10s|",
        },
        "events": [
            {"method": "info", "caller": "c.py", "message": "自定义格式消息", "time": 0, "cid": "x"},
            {"method": "error", "caller": "c.py", "plugin": "Fmt", "message": "插件", "time": 5},
            {"method": "debug", "caller": "c.py", "message": "过滤", "time": 6},
        ],
    },
]

LOG_LEVEL_INPUTS = [
    (False, "INFO"), (False, "info"), (False, "DEBUG"), (False, "Warning"), (False, "WARN"),
    (False, "error"), (False, "CRITICAL"), (False, "fatal"), (False, "NOTSET"), (False, "verbose"),
    (False, ""), (False, " info"), (True, "ERROR"), (True, "unknown"),
]

PLUGIN_LEVEL_INPUTS = ["DEBUG", " info ", "warning", "Error", "critical", "WARN", "FATAL", "", "notset", "trace"]

# 滚动场景：max_bytes/backup_count 为 RotatingFileHandler 参数；existing 为预置文件；
# messages 为 [level, message, time 下标]。
ROTATION_CASES: list[dict[str, Any]] = [
    {
        "id": "ascii_rollover",
        "max_bytes": 200,
        "backup_count": 3,
        "messages": [["INFO", f"module.py - message {i:02d} " + "x" * (i * 7 % 40), i % 10] for i in range(14)],
    },
    {
        "id": "non_ascii_counts_characters",
        "max_bytes": 160,
        "backup_count": 2,
        "messages": [["WARNING", "中文.py - " + "汉字" * (5 + i % 4), i % 10] for i in range(9)],
    },
    {
        "id": "backup_zero_never_rotates",
        "max_bytes": 120,
        "backup_count": 0,
        "messages": [["INFO", f"a.py - line {i}", i % 10] for i in range(6)],
    },
    {
        "id": "max_bytes_zero_disables",
        "max_bytes": 0,
        "backup_count": 2,
        "messages": [["INFO", f"a.py - line {i}", i % 10] for i in range(4)],
    },
    {
        "id": "existing_file_counts",
        "max_bytes": 150,
        "backup_count": 2,
        "existing": {"test.log": "旧内容" * 20 + "\n", "test.log.1": "old one\n", "test.log.3": "stale\n"},
        "messages": [["ERROR", "a.py - after existing", 0], ["INFO", "a.py - second", 1]],
    },
    {
        "id": "empty_file_never_rolls",
        "max_bytes": 50,
        "backup_count": 1,
        "existing": {"test.log": ""},
        "messages": [["INFO", "a.py - " + "y" * 80, 0], ["INFO", "a.py - z", 1], ["INFO", "a.py - w", 2]],
    },
    {
        "id": "exact_boundary",
        "max_bytes": 64,
        "backup_count": 2,
        # 头部 "【INFO】2025-12-06 13:46:40,123 [-] - " 共 37 个字符；正文控制总长度落在边界两侧。
        "messages": [["INFO", "a" * 26, 0], ["INFO", "b", 0], ["INFO", "c" * 25, 0], ["INFO", "d", 0]],
    },
]

# ---------------------------------------------------------------------------
# HTTP 场景
# ---------------------------------------------------------------------------

COOKIE_INPUTS = [
    "", "a=1", "a=1; b=2", " a = 1 ;b=x=y; c", "a=1;a=2;b=3", "k=%E4%B8%AD%2B; sig=ab==",
    "=v; n=", ";;; x=1 ;", "SESSDATA=abc,def; bili_jct=0f", "a=1; b",
]

PROXY_INPUTS: list[Any] = [
    None, "", "  ", "http://127.0.0.1:7890", " socks5://u:p@h:1080 ",
    {"http": "http://h:1", "https": "http://s:2"}, {"http": "http://h:1"}, {"https": "  ", "http": " http://h:1 "},
    {"https": None, "http": None}, {}, {"http": 1},
]

HEADER_INPUTS: list[dict[str, Any]] = [
    {},
    {"ua": "MoviePilot/3.0"},
    {"ua": "  UA with spaces  ", "accept_type": "application/json", "referer": "https://r.example/"},
    {"ua": "", "content_type": "text/plain"},
    {"headers": {"X-A": "1", "X-None": None}, "ua": "ignored", "referer": "ignored"},
    {"headers": {}, "ua": "empty headers dict uses ua"},
]

XML_DECL_INPUTS = [
    b"", b"<?xml version='1.0' encoding='GBK'?><rss/>", b'  \n<?xml version="1.0" encoding="utf-8" ?>',
    b"\xef\xbb\xbf<?xml version=\"1.0\" encoding=\"Big5\"?>", b"<rss><?xml encoding='x'?>",
    b"<?XML ENCODING = \"ISO-8859-1\"?>", b"<?xml version=\"1.0\"?>", b"<?xml encoding=' gb2312 '?>",
]

GBK_HTML = (
    "<html><head><title>测试站点</title></head><body><p>这是一个使用国标编码的中文页面，"
    "包含种子列表、做种人数、下载链接以及用户信息等常见内容。</p></body></html>"
)
UTF8_HTML = "<html><head><meta charset=\"utf-8\"><title>标题</title></head><body>中文内容，日本語のテキスト</body></html>"

DECODE_CASES: list[dict[str, Any]] = [
    {"id": "utf8_header", "content": UTF8_HTML.encode(), "content_type": "text/html; charset=UTF-8"},
    {"id": "utf8_meta_only", "content": UTF8_HTML.encode(), "content_type": "text/html"},
    {"id": "utf8_bom", "content": b"\xef\xbb\xbf" + "<p>带 BOM 的页面</p>".encode(), "content_type": "text/html"},
    {"id": "gbk_no_declaration", "content": GBK_HTML.encode("gbk"), "content_type": "text/html"},
    {"id": "gbk_declared_gbk", "content": GBK_HTML.replace("<head>", "<head><meta charset=\"gbk\">").encode("gbk"),
     "content_type": "text/html; charset=gbk"},
    {"id": "gbk_mislabelled_utf8_header", "content": GBK_HTML.encode("gbk"), "content_type": "text/html; charset=utf-8"},
    {"id": "ascii_only", "content": b"<html><body>plain ascii page 123</body></html>", "content_type": None},
    {"id": "empty", "content": b"", "content_type": "text/html"},
]

XML_DECODE_CASES: list[dict[str, Any]] = [
    {"id": "declared_gbk", "content": ("<?xml version=\"1.0\" encoding=\"GBK\"?><rss><title>" + "种子标题测试内容" * 4 + "</title></rss>").encode("gbk"),
     "content_type": "application/xml"},
    {"id": "declared_utf8_bom", "content": "﻿<?xml version=\"1.0\" encoding=\"utf-8\"?><rss><title>标题</title></rss>".encode(),
     "content_type": "text/xml"},
    {"id": "undeclared_utf8", "content": "<rss><title>无声明的中文标题与内容测试</title></rss>".encode(), "content_type": "text/xml"},
    {"id": "declared_unknown_falls_back", "content": "<?xml version=\"1.0\" encoding=\"x-unknown\"?><rss><title>中文</title></rss>".encode(),
     "content_type": "application/rss+xml"},
    {"id": "wrong_declaration", "content": ("<?xml version=\"1.0\" encoding=\"utf-8\"?><rss><title>" + "错误声明的国标内容" * 4 + "</title></rss>").encode("gbk"),
     "content_type": "application/xml; charset=gbk"},
]


# ---------------------------------------------------------------------------
# 子进程：日志
# ---------------------------------------------------------------------------


def _child_log_case(case: dict[str, Any], tmp: str) -> dict[str, Any]:
    import io
    import logging
    import time
    from datetime import datetime

    import app.runtime.log as log  # noqa: PLC0415

    state: dict[str, Any] = {"ns": TIMES[0], "cid": None, "caller": ("log.py", None)}

    class _FixedDatetime(datetime):
        """把日志条目的时间固定为当前事件时刻（本地时间、微秒向下取整）。"""

        @classmethod
        def now(cls, tz: Any = None) -> "_FixedDatetime":  # noqa: D102
            ns = state["ns"]
            base = datetime.fromtimestamp(ns // 10**9, tz)
            return cls.combine(base.date(), base.time().replace(microsecond=(ns // 1000) % 10**6), base.tzinfo)

    log.datetime = _FixedDatetime  # type: ignore[misc]
    time.time_ns = lambda: state["ns"]  # type: ignore[assignment]
    log.LoggerManager._get_caller = staticmethod(lambda: state["caller"])  # type: ignore[method-assign]
    log.configure_correlation_id_provider(lambda: state["cid"])

    for name, value in case.get("settings", {}).items():
        setattr(log.log_settings, name, value)
    for instance, level, expires in case.get("overrides", []):
        log.set_plugin_instance_log_level(instance, level, datetime.fromisoformat(expires) if expires else None)

    console = io.StringIO()
    sys.stderr = console
    log.LoggerManager._loggers.clear()
    log_path = Path(tmp) / "logs"
    writer = log.start_log_writer(log_path)

    def emit(event: dict[str, Any]) -> None:
        from contextlib import ExitStack

        state["ns"] = TIMES[event["time"]]
        state["cid"] = event.get("cid")
        state["caller"] = (event["caller"], event.get("plugin"))
        with ExitStack() as stack:
            for scope in event.get("scope", []):
                stack.enter_context(log.bind_log_scope(*scope))
            if event.get("instance"):
                stack.enter_context(log.bind_plugin_instance(event["instance"]))
            getattr(log.logger, event["method"])(event["message"])

    burst = case.get("detail_burst")
    if burst:
        # 限额按一次绑定计数：整段在同一作用域内执行，后续事件的同资源作用域沿用它。
        with log.bind_log_scope(*burst["scope"]):
            for i in range(burst["count"]):
                emit({"method": "debug", "caller": "sub.py", "message": f"详情 {i % 120}", "time": burst["time"]})
            for event in case["events"]:
                emit(event)
    else:
        for event in case["events"]:
            emit(event)

    if log.shutdown_log_writer(writer) is False:
        raise RuntimeError("日志 writer 未收敛")
    sys.stderr = sys.__stderr__
    files = {}
    for path in sorted(log_path.rglob("*")):
        if path.is_file():
            files[str(path.relative_to(log_path))] = path.read_bytes().decode("utf-8")
    return {"files": files, "console": console.getvalue()}


def child_log(payload: dict[str, Any]) -> dict[str, Any]:
    tmp = payload["tmp"]
    return _child_log_case(payload["case"], tmp)


def child_log_units(_payload: dict[str, Any]) -> dict[str, Any]:
    import logging

    import app.runtime.log as log  # noqa: PLC0415

    global_levels = []
    for debug, level in LOG_LEVEL_INPUTS:
        log.log_settings.DEBUG = debug
        log.log_settings.LOG_LEVEL = level
        global_levels.append({
            "DEBUG": debug,
            "LOG_LEVEL": level,
            "level": log._current_global_log_level(),
            "effective_name": log.get_effective_plugin_instance_log_level("nobody"),
        })
    log.log_settings.DEBUG = False
    log.log_settings.LOG_LEVEL = "INFO"
    plugin_levels = []
    for level in PLUGIN_LEVEL_INPUTS:
        try:
            log.set_plugin_instance_log_level("probe", level)
            stored = log.get_plugin_instance_log_level_override("probe")
            plugin_levels.append({"input": level, "ok": True, "stored": stored[0] if stored else None,
                                  "level": log._effective_instance_level_int("probe")})
        except ValueError as error:
            plugin_levels.append({"input": level, "ok": False, "error": str(error)})
        log.clear_plugin_instance_log_level("probe")
    constants = {
        name: getattr(log, name)
        for name in (
            "_SCOPED_LOG_MAX_BYTES", "_SCOPED_LOG_BACKUPS", "_SCOPED_LOG_MAX_HANDLERS", "_SCOPED_LOG_IDLE_SECONDS",
            "_SCOPED_LOG_TOTAL_BYTES", "_SCOPED_LOG_DETAIL_LIMIT", "_LOG_STOP_TIMEOUT_SECONDS",
        )
    }
    defaults = log.LogSettings()
    return {
        "global_levels": global_levels,
        "plugin_levels": plugin_levels,
        "level_names": {str(n): logging.getLevelName(n) for n in (10, 20, 30, 40, 50)},
        "constants": constants,
        "defaults": {
            "LOG_CONSOLE_FORMAT": defaults.LOG_CONSOLE_FORMAT,
            "LOG_FILE_FORMAT": defaults.LOG_FILE_FORMAT,
            "LOG_MAX_FILE_SIZE_BYTES": defaults.LOG_MAX_FILE_SIZE_BYTES,
            "LOG_BACKUP_COUNT": defaults.LOG_BACKUP_COUNT,
            "ASYNC_FILE_QUEUE_SIZE": defaults.ASYNC_FILE_QUEUE_SIZE,
            "pending_maxlen": log.LoggerManager._pending_file_logs.maxlen,
            "main_log_file": str(log.LoggerManager._default_log_file),
        },
    }


def child_rotation(payload: dict[str, Any]) -> dict[str, Any]:
    import logging
    from datetime import datetime
    from logging.handlers import RotatingFileHandler

    import app.runtime.log as log  # noqa: PLC0415

    case = payload["case"]
    directory = Path(payload["tmp"]) / "logs"
    directory.mkdir(parents=True)
    for name, content in case.get("existing", {}).items():
        (directory / name).write_bytes(content.encode("utf-8"))
    base = directory / "test.log"
    # 与 NonBlockingFileHandler._get_rotating_handler 相同的构造，只换小的滚动阈值。
    handler = RotatingFileHandler(filename=str(base), maxBytes=case["max_bytes"],
                                  backupCount=case["backup_count"], encoding="utf-8")
    handler.setFormatter(logging.Formatter(log.log_settings.LOG_FILE_FORMAT))
    for level, message, index in case["messages"]:
        ns = TIMES[index]
        stamp = datetime.fromtimestamp(ns // 10**9).replace(microsecond=(ns // 1000) % 10**6)
        entry = log.LogEntry(level, message, base, timestamp=stamp)
        handler.handle(log.NonBlockingFileHandler._to_record(entry))
    handler.close()
    return {name.name: name.read_bytes().decode("utf-8") for name in sorted(directory.iterdir())}


# ---------------------------------------------------------------------------
# 子进程：HTTP
# ---------------------------------------------------------------------------


def _response(content: bytes, content_type: str | None) -> Any:
    """构造只含正文与 Content-Type 的 requests.Response，编码按 requests 的头部规则推导。"""
    import requests

    response = requests.Response()
    response._content = content
    response.status_code = 200
    if content_type is not None:
        response.headers["Content-Type"] = content_type
    response.encoding = requests.utils.get_encoding_from_headers(response.headers)
    return response


def child_http(_payload: dict[str, Any]) -> dict[str, Any]:
    import chardet

    from app.adapters.network import http  # noqa: PLC0415

    cookies = [{"input": text, "dict": list(http.cookie_parse(text).items()), "array": http.cookie_parse(text, array=True)}
               for text in COOKIE_INPUTS]
    proxies = [{"input": value, "proxy": http.AsyncRequestUtils._convert_proxies_for_httpx(value)} for value in PROXY_INPUTS]
    headers = []
    for kwargs in HEADER_INPUTS:
        utils = http.AsyncRequestUtils(**kwargs)
        headers.append({"input": kwargs, "headers": list(utils._headers.items()), "timeout": utils._timeout,
                        "verify": utils._verify, "follow_redirects": utils._follow_redirects, "http2": utils._http2,
                        "trust_env": utils._trust_env})
    sync_defaults = http.RequestUtils(ua="UA")
    xml_decl = [{"input": raw.decode("latin-1"), "encoding": http.RequestUtils.detect_xml_declared_encoding(raw)}
                for raw in XML_DECL_INPUTS]
    html = []
    for case in DECODE_CASES:
        for performance_mode in (True, False):
            response = _response(case["content"], case["content_type"])
            detection = chardet.detect(case["content"])
            html.append({
                "id": case["id"],
                "performance_mode": performance_mode,
                "content_hex": case["content"].hex(),
                "content_type": case["content_type"],
                "detected": http.RequestUtils.detect_encoding_from_html_response(response, performance_mode),
                "chardet": {"encoding": detection["encoding"], "confidence": round(detection["confidence"], 4)},
                "decoded": http.RequestUtils.get_decoded_html_content(response, performance_mode),
            })
    xml = []
    for case in XML_DECODE_CASES:
        for performance_mode in (True, False):
            response = _response(case["content"], case["content_type"])
            xml.append({
                "id": case["id"],
                "performance_mode": performance_mode,
                "content_hex": case["content"].hex(),
                "content_type": case["content_type"],
                "response_encoding": response.encoding,
                "decoded": http.RequestUtils.get_decoded_xml_content(response, performance_mode),
            })
    return {
        "cookie_parse": cookies,
        "proxy_conversion": proxies,
        "default_headers": headers,
        "sync_defaults": {"timeout": sync_defaults._timeout, "verify": sync_defaults._verify,
                          "headers": list(sync_defaults._headers.items())},
        "retry_idempotent_methods": list(http._REQUESTS_RETRY_IDEMPOTENT_METHODS),
        "h2_proxy_breaker_cooldown": http._H2_PROXY_BREAKER_COOLDOWN,
        "pool": {"max_keepalive_connections": http._DEFAULT_MAX_KEEPALIVE_CONNECTIONS,
                 "max_connections": http._DEFAULT_MAX_CONNECTIONS,
                 "keepalive_expiry": http._DEFAULT_KEEPALIVE_EXPIRY,
                 "max_shared_transports_per_loop": http._MAX_SHARED_TRANSPORTS_PER_LOOP},
        "correlation_header": __import__("app.runtime.correlation", fromlist=["x"]).CORRELATION_ID_HEADER,
        "xml_declared_encoding": xml_decl,
        "html_decode": html,
        "xml_decode": xml,
    }


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------

CHILDREN = {"log": child_log, "log_units": child_log_units, "rotation": child_rotation, "http": child_http}


def _run_child(mode: str, python_repo: str, payload: dict[str, Any]) -> Any:
    tmp = tempfile.mkdtemp(prefix="mplog-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "PYTHONPATH": python_repo, "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode, "--python-repo", python_repo],
            input=json.dumps({**payload, "tmp": tmp}), env=env, cwd=tmp, capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, packages: tuple[str, ...], extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in packages},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        sys.path.insert(0, python_repo)
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        # 只用 ASCII 输出，避免 \x85、  等字符被当作换行。
        sys.stdout = sys.__stdout__
        print(json.dumps(result))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)

    time_meta = {"timezone": TIMEZONE, "utc_offset_seconds": UTC_OFFSET_SECONDS, "times_ns": TIMES}
    cases = [{"id": case["id"], "input": {k: v for k, v in case.items() if k != "id"},
              "output": _run_child("log", python_repo, {"case": case})} for case in LOG_CASES]
    units = _run_child("log_units", python_repo, {})
    rotation = [{"id": case["id"], "input": {k: v for k, v in case.items() if k != "id"},
                 "files": _run_child("rotation", python_repo, {"case": case})} for case in ROTATION_CASES]
    http_units = _run_child("http", python_repo, {})

    log_packages = ("pydantic", "click")
    _write(output / "log" / "cases.json",
           {"meta": _meta(python_repo, log_packages, {**time_meta, "count": len(cases)}), "cases": cases, **units})
    _write(output / "log" / "rotation.json",
           {"meta": _meta(python_repo, log_packages, {**time_meta, "count": len(rotation)}), "cases": rotation})
    _write(output / "http" / "units.json",
           {"meta": _meta(python_repo, ("requests", "httpx2", "chardet"), {}), **http_units})
    print(f"日志场景 {len(cases)} 个，滚动场景 {len(rotation)} 个，HTTP 单元样例已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
