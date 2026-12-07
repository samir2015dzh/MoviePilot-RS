#!/usr/bin/env python3
"""
从 Python 版导出运行时基础契约（工单 #29：调度器、Outbox、事件骨架、fsworker）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_runtime_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres --pg-prefix pgr29

输出：

- ``events/events.json``：``EventType``/``ChainEventType`` 成员、中文名称、全部事件契约、持久事件主题、
  载荷模型的顶层字段与必填字段与快照元数据样例。
- ``scheduler/triggers.json``：``APScheduler`` cron/interval/date 触发器的下一次触发时间序列与 ``str()``，
  ``TimerUtils`` 的规范化、下一次执行时间与时间差，``timedelta`` 文本，仪表盘模型默认值。
- ``outbox/units.json``：webhook 签名与请求、出站意图、逐处理器展开意图、重试退避、``json.dumps`` 样例。
- ``outbox/store.json``：在一次性 PostgreSQL 库上用真实的 SQLAlchemy 适配器执行操作序列，记录每步结果
  与表行原文（库用完即删，不触碰其他库）。
- ``fsworker/protocol.json``：在临时目录树上运行真实的 ``fsworker.py``，记录原始输入与规范化后的输出行。

每个导入 Python 应用代码的子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），时钟全部注入固定值，
临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_runtime_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"

# Outbox 操作序列的时间原点（UTC），各操作的 now 是相对原点的微秒数。
OUTBOX_T0 = "2026-01-02T03:04:05.678901+00:00"

# ---------------------------------------------------------------------------
# 调度器样例
# ---------------------------------------------------------------------------
# cron：表达式、时区、起点、连续计算次数。起点挑了夏令时切换前后（纽约 3 月空档、11 月重叠，伦敦）。
CRON_CASES: list[dict[str, Any]] = [
    {"expr": "*/5 * * * *", "tz": "Asia/Shanghai", "start": "2026-01-01T23:52:00+08:00", "count": 4},
    {"expr": "30 3 * * *", "tz": "Asia/Shanghai", "start": "2026-02-27T12:00:00+08:00", "count": 4},
    {"expr": "0 0 1 * *", "tz": "Asia/Shanghai", "start": "2026-01-15T00:00:00+08:00", "count": 3},
    {"expr": "0 9 * * 0-4", "tz": "Asia/Shanghai", "start": "2026-03-05T10:00:00+08:00", "count": 5},
    {"expr": "0 0 29 2 *", "tz": "UTC", "start": "2026-01-01T00:00:00+00:00", "count": 2},
    {"expr": "15,45 */6 * jan-mar mon", "tz": "UTC", "start": "2026-01-01T00:00:00+00:00", "count": 4},
    {"expr": "0 2 * * *", "tz": "America/New_York", "start": "2026-03-06T12:00:00-05:00", "count": 4},
    {"expr": "30 2 * * *", "tz": "America/New_York", "start": "2026-03-07T12:00:00-05:00", "count": 3},
    {"expr": "30 1 * * *", "tz": "America/New_York", "start": "2026-10-31T12:00:00-04:00", "count": 3},
    {"expr": "*/20 1 * * *", "tz": "America/New_York", "start": "2026-11-01T00:30:00-04:00", "count": 6},
    {"expr": "0 * * * *", "tz": "Europe/London", "start": "2026-03-29T00:10:00+00:00", "count": 3},
    {"expr": "0 * * * *", "tz": "Europe/London", "start": "2026-10-25T00:10:00+01:00", "count": 3},
    {"expr": "59 23 31 12 *", "tz": "Asia/Shanghai", "start": "2026-06-01T00:00:00+08:00", "count": 2},
]

# 以关键字参数构造的 cron（调度目录的 "cron" 任务用法）。
CRON_FIELD_CASES: list[dict[str, Any]] = [
    {"fields": {"hour": "3", "minute": "30"}, "tz": "Asia/Shanghai", "start": "2026-01-01T04:00:00+08:00", "count": 3},
    {"fields": {"hour": "*/6", "minute": "0"}, "tz": "Asia/Shanghai", "start": "2026-01-01T05:59:59.500000+08:00", "count": 3},
    {"fields": {"day": "last", "hour": "23"}, "tz": "UTC", "start": "2026-02-01T00:00:00+00:00", "count": 3},
    {"fields": {"day": "2nd sat", "hour": "8"}, "tz": "UTC", "start": "2026-01-01T00:00:00+00:00", "count": 3},
    {"fields": {"day": "last fri", "minute": "0", "hour": "12"}, "tz": "UTC", "start": "2026-01-01T00:00:00+00:00", "count": 3},
    {"fields": {"day_of_week": "sat,sun", "hour": "10", "minute": "5"}, "tz": "America/New_York",
     "start": "2026-03-06T00:00:00-05:00", "count": 3},
]

CRON_INVALID = ["60 * * * *", "* 24 * * *", "* * 0 * *", "* * * 13 *", "* * * * 7", "*/0 * * * *",
                "5-1 * * * *", "abc * * * *", "* * * * mon-xyz", "1,2,x * * * *"]

# interval：间隔秒数、时区、当前时间；随后按 (previous, now) 询问。
INTERVAL_CASES: list[dict[str, Any]] = [
    {"seconds": 300, "tz": "Asia/Shanghai", "now": "2026-01-01T00:00:00.250000+08:00",
     "queries": [[None, 0], [0, 0], [1, 1], [None, 7200], [3, 7200.5]]},
    {"seconds": 86400, "tz": "America/New_York", "now": "2026-03-07T12:00:00-05:00",
     "queries": [[None, 0], [0, 0], [1, 1], [None, 400000]]},
    {"seconds": 1800, "tz": "UTC", "now": "2026-01-01T00:00:00+00:00", "queries": [[None, 0], [0, 1000000]]},
]

NORMALIZE_CASES: list[dict[str, Any]] = [
    {"type": "cron", "value": "  */5   *  * * *  ", "tz": "Asia/Shanghai"},
    {"type": " CRON ", "value": "0 3 * * *", "tz": "Asia/Shanghai"},
    {"type": "cron", "value": "0 3 * *", "tz": "Asia/Shanghai"},
    {"type": "cron", "value": "61 3 * * *", "tz": "Asia/Shanghai"},
    {"type": "interval", "value": "5", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "   ", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19 20:30:00", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19T20:30", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19T20:30:15.123456", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19T12:30:00Z", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19T12:30:00+05:30", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "20260719T203000", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-07-19", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2026-03-08 02:30:00", "tz": "America/New_York"},
    {"type": "date", "value": "2026-11-01 01:30:00", "tz": "America/New_York"},
    {"type": "date", "value": "2026-13-01 00:00:00", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "yesterday", "tz": "Asia/Shanghai"},
    {"type": "date", "value": "2000-01-01 00:00:00", "tz": "Asia/Shanghai", "require_future": True},
    {"type": "date", "value": "2999-01-01 00:00:00", "tz": "Asia/Shanghai", "require_future": True},
]

NEXT_RUN_CASES: list[dict[str, Any]] = [
    {"type": "cron", "value": "30 3 * * *", "tz": "Asia/Shanghai", "now": "2026-01-01T04:00:00+08:00"},
    {"type": "cron", "value": "0 2 * * *", "tz": "America/New_York", "now": "2026-03-08T00:00:00-05:00"},
    {"type": "date", "value": "2026-07-19 20:30:00", "tz": "Asia/Shanghai", "now": "2026-07-19T20:00:00+08:00"},
    {"type": "date", "value": "2026-07-19 20:30:00", "tz": "Asia/Shanghai", "now": "2026-07-19T21:00:00+08:00"},
]

# time_difference：相对固定当前时间的秒数（可带小数）；None 表示不传时间。
TIME_DIFFERENCE_NOW = "2026-05-01T12:00:00.500000+00:00"
TIME_DIFFERENCE_OFFSETS: list[float | None] = [
    None, -1, -0.000001, 0, 0.4, 1, 59, 59.9, 60, 61, 3599, 3600, 3661, 86399, 86400, 90061, 864000.5,
]

TIMEDELTA_MICROS = [0, 1, 999_999, 1_000_000, 59_000_000, 3_600_000_000, 86_400_000_000, 90_061_000_001,
                    -1, -86_400_000_000, -90_061_500_000, 864_000_000_000_000]

# ---------------------------------------------------------------------------
# Outbox 样例
# ---------------------------------------------------------------------------
RICH_PAYLOAD: dict[str, Any] = {
    "subscribe_id": 7,
    "name": "测试 Show 🎬",
    "z": None,
    "a": [1, 2.5, -0.0, 1e16, 1e-07, 0.1, 123456789.125, 9007199254740993],
    "nested": {"中文键": "值", "ctrl": "\u0001\u001f\t\n\"\\/", "flag": True, "empty": {}, "list": []},
    "big": 18446744073709551615,
    "neg": -9223372036854775808,
}

OUTBOX_OPS: list[dict[str, Any]] = [
    {"op": "claim", "now": 0},
    {"op": "stage", "now": 0, "intent": {"event_key": "subscribe.added:7", "topic": "subscribe.added",
                                          "payload": RICH_PAYLOAD}},
    {"op": "stage", "now": 0, "intent": {"event_key": "webhook:transfer.failed:1", "topic": "webhook.delivery",
                                          "payload": {"event": "transfer.failed", "delivery_id": "transfer.failed:1",
                                                      "occurred_at": "2026-01-02T03:04:05.678901+00:00",
                                                      "data": {"title": "电影"}}, "payload_version": 2}},
    {"op": "stage", "now": 1_000_000, "intent": {"event_key": "transfer.failed:9", "topic": "transfer.failed",
                                                  "payload": {"path": "/mnt/电影/a.mkv", "reason": "失败"}}},
    {"op": "stage_duplicate", "now": 2_000_000, "intent": {"event_key": "subscribe.added:7", "topic": "subscribe.added",
                                                            "payload": {}}},
    {"op": "claim", "now": 0, "as": "m1"},
    {"op": "claim", "now": 0, "as": "m2"},
    {"op": "claim", "now": 0},
    {"op": "snapshot"},
    {"op": "renew", "ref": "m1", "now": 30_000_000},
    {"op": "complete", "ref": "m1", "now": 31_000_000},
    {"op": "complete", "ref": "m1", "now": 32_000_000},
    {"op": "renew", "ref": "m1", "now": 33_000_000},
    {"op": "retry_claimed", "ref": "m2", "now": 40_000_000, "error": "boom 失败"},
    {"op": "claim", "now": 40_500_000, "exclude": ["transfer.failed"]},
    {"op": "claim", "now": 41_000_000, "topic": "webhook.delivery", "as": "m2b"},
    {"op": "complete", "ref": "m2", "now": 41_000_000},
    {"op": "retry_claimed", "ref": "m2b", "now": 41_000_000, "error": "x" * 4100},
    {"op": "snapshot"},
    {"op": "claim", "now": 41_500_000, "topic": "transfer.failed", "as": "m3"},
    {"op": "stage_fanout", "ref": "m3", "now": 42_000_000, "event_type": "transfer.failed",
     "handler_ids": ["plugin.Foo.on_transfer_failed", "插件.处理器"]},
    {"op": "stage_fanout", "ref": "m3", "now": 43_000_000, "event_type": "transfer.failed",
     "handler_ids": ["plugin.Bar.later"]},
    {"op": "complete", "ref": "m3", "now": 44_000_000},
    {"op": "stage_fanout", "ref": "m3", "now": 45_000_000, "event_type": "transfer.failed",
     "handler_ids": ["plugin.Bar.later"]},
    {"op": "snapshot"},
    {"op": "claim", "now": 200_000_000, "topic": "webhook.delivery", "as": "w3"},
    {"op": "retry_claimed", "ref": "w3", "now": 200_000_000, "error": "HTTP 500"},
    {"op": "claim", "now": 210_000_000, "topic": "webhook.delivery", "as": "w4"},
    {"op": "retry_claimed", "ref": "w4", "now": 210_000_000, "error": "HTTP 502"},
    {"op": "claim", "now": 220_000_000, "topic": "webhook.delivery", "as": "w5"},
    {"op": "retry_claimed", "ref": "w5", "now": 220_000_000, "error": "最终失败"},
    {"op": "claim", "now": 900_000_000, "topic": "webhook.delivery"},
    {"op": "stage", "now": 300_000_000, "intent": {"event_key": "effect:1", "topic": "download.added.notification",
                                                    "payload": {"n": 1}}},
    {"op": "deliver_effect", "event_key": "effect:1", "now": 300_000_000, "effect": False},
    {"op": "deliver_effect", "event_key": "effect:1", "now": 300_000_000, "effect": "error:通知失败"},
    {"op": "deliver_effect", "event_key": "effect:1", "now": 300_000_000, "effect": True},
    {"op": "deliver_effect", "event_key": "effect:1", "now": 300_000_000, "effect": True},
    {"op": "deliver_effect", "event_key": "missing", "now": 300_000_000, "effect": True},
    {"op": "claim_by_event_key", "event_key": "event.handler:missing", "now": 900_000_000},
    {"op": "snapshot"},
]

WEBHOOK_SIGN_CASES = [
    {"secret": "s3cr3t", "timestamp": "1765000000", "body": "{}"},
    {"secret": "密钥", "timestamp": "0", "body": "{\"a\":\"中文\"}"},
    {"secret": "", "timestamp": "1", "body": ""},
]

WEBHOOK_REQUEST_CASES: list[dict[str, Any]] = [
    {"payload": {"event": "transfer.failed", "delivery_id": "transfer.failed:1",
                 "occurred_at": "2026-01-02T03:04:05.678901+00:00",
                 "data": {"title": "电影 🎬", "z": 1, "a": [1.5, None, True], "B": {"y": 1, "x": 2}}},
     "secret": "s3cr3t", "now": 1765000000.9},
    {"payload": {"event": "transfer.ai_queue.enqueued", "delivery_id": "k", "data": None}, "secret": None, "now": 1},
    {"payload": {"event": None, "delivery_id": 12, "occurred_at": 1.5, "data": []}, "secret": "", "now": 2},
    {"payload": {"event": True, "delivery_id": 0, "data": 0}, "secret": "k", "now": 3},
    {"payload": {"data": {"é": 1, "e": 2, "ｅ": 3, "\u0000": 4}}, "secret": "k", "now": 4},
    {"payload": {"event": "e", "delivery_id": "d", "data": {"v": [1e16, 0.1, -0.0, 1e-07]}}, "secret": "k", "now": 5},
]

UTC_NOW_TEXT_CASES = ["2026-01-02T03:04:05+00:00", "2026-01-02T11:04:05.000001+08:00",
                      "2025-12-31T20:00:00-05:00", "2026-06-30T23:59:59.999999+00:00"]

FANOUT_CASES: list[dict[str, Any]] = [
    {"event_type": "transfer.complete", "event_key": "transfer.complete:1",
     "payload": {"path": "/a", "idempotency_key": "transfer.complete:1"},
     "handler_ids": ["app.plugins.foo.Foo.on_event", "插件.处理", ""]},
    {"event_type": "subscribe.added", "event_key": "subscribe.added:中", "payload": {"x": [1, {"y": None}]},
     "handler_ids": ["a\u0000b"]},
]

JSON_DUMPS_CASES = [
    "{}", "[]", "null", "true", "0", "1.0", "-0.0", "1e16", "1e15", "123456789012345680000.0", "1e-05", "0.0001",
    "1.5e300", "5e-324", "0.1", "1.7976931348623157e308", "2.5", "100.0", "9007199254740993", "-9223372036854775808",
    "18446744073709551615", "\"\"", "\"中文 🎬 \\u0000 \\u001f \\u007f \\u2028\"", "\"\\\"\\\\/\\b\\f\\n\\r\\t\"",
    "{\"b\": 1, \"a\": [1, 2, {\"d\": null, \"c\": false}], \"中\": \"文\", \"A\": 1, \"\\u00e9\": 2}",
]

# ---------------------------------------------------------------------------
# fsworker 样例
# ---------------------------------------------------------------------------
FILE_MTIME_NS = 1_700_000_000_123_456_789

# 目录树：type（dir/file/symlink）、path_hex（相对根目录的字节路径）、content（文件内容）、target（链接目标）。
def _entry(kind: str, path: bytes, **extra: Any) -> dict[str, Any]:
    return {"type": kind, "path": path.decode("utf-8", "surrogateescape").encode("utf-8", "backslashreplace").decode(),
            "path_hex": path.hex(), **extra}


FS_TREE: list[dict[str, Any]] = [
    _entry("dir", b"media"),
    _entry("file", b"media/movie.mkv", content="hello world\n", mtime_ns=FILE_MTIME_NS),
    _entry("file", b"media/Sub.SRT", content="1\n", mtime_ns=FILE_MTIME_NS + 1),
    _entry("file", b"media/.hidden", content="", mtime_ns=FILE_MTIME_NS + 2),
    _entry("file", "media/中文 名.mp4".encode(), content="中文", mtime_ns=FILE_MTIME_NS + 3),
    _entry("file", b"media/\xff\xfe.nfo", content="nfo", mtime_ns=FILE_MTIME_NS + 4),
    _entry("file", b"media/archive.tar.GZ", content="gz", mtime_ns=FILE_MTIME_NS + 5),
    _entry("dir", b"media/sub"),
    _entry("dir", b"media/sub/deep"),
    _entry("file", b"media/sub/deep/a.txt", content="a" * 10, mtime_ns=FILE_MTIME_NS + 6),
    _entry("file", b"media/sub/b.ass", content="b", mtime_ns=FILE_MTIME_NS + 7),
    _entry("symlink", b"media/link.mkv", target="movie.mkv"),
    _entry("symlink", b"media/broken", target="nonexistent"),
    _entry("symlink", b"loop1", target="loop2"),
    _entry("symlink", b"loop2", target="loop1"),
    _entry("symlink", b"dirlink", target="media/sub"),
    _entry("dir", b"empty"),
    _entry("dir", b"trash"),
    _entry("dir", b"trash/x"),
    _entry("file", b"trash/x/y.txt", content="y", mtime_ns=FILE_MTIME_NS + 8),
    _entry("symlink", b"trash/outlink", target="../media/sub"),
]


def _req(op: str, **fields: Any) -> str:
    return json.dumps({"op": op, **fields}) + "\n"


R = "<root>"
FS_INPUT: list[str] = [
    _req("ping"),
    "\n",
    "   \t \n",
    _req("stat", path=f"{R}/media/movie.mkv"),
    _req("stat", path="media/movie.mkv"),
    _req("stat", path=f"{R}/media/missing"),
    _req("stat", path=f"{R}/media/movie.mkv/x"),
    _req("stat", path=None),
    _req("stat", path=[1]),
    _req("stat", path="a\u0000b"),
    _req("stat", path="bad\ud800"),
    _req("stat", path="bad\udcff\ud800x"),
    _req("stat", path="media/\udcff\udcfe.nfo"),
    _req("stat", path="media/link.mkv"),
    _req("stat", path="media/broken"),
    _req("stat", path="loop1"),
    _req("stat", path="media"),
    _req("lstat", path="media/link.mkv"),
    _req("lstat", path="media/broken"),
    _req("lstat", path="media/Sub.SRT"),
    _req("lstat", path="missing"),
    _req("lstat", path=None),
    _req("exists", path="media/movie.mkv"),
    _req("exists", path="media/missing"),
    _req("exists", path="media/broken"),
    _req("realpath", path="media/../media/link.mkv"),
    _req("realpath", path=f"{R}/dirlink/deep/a.txt"),
    _req("realpath", path="media/nonexistent/x/.."),
    _req("realpath", path="loop1"),
    _req("realpath", path="media"),
    _req("realpath", path="/"),
    _req("realpath", path=""),
    _req("realpath", path="."),
    _req("realpath", path="//x/./y/"),
    _req("realpath", path="dirlink/../media"),
    _req("realpath", path=None),
    _req("realpath", path=5),
    _req("listdir", path="media"),
    _req("listdir", path=f"{R}/media/sub"),
    _req("listdir", path="missing"),
    _req("listdir", path="media/movie.mkv"),
    _req("listdir", path=None),
    _req("listdir", path=1.5),
    _req("count_entries", path="media"),
    _req("count_entries", path=".", max_check=1),
    _req("count_entries", path=".", max_check=0),
    _req("count_entries", path="missing"),
    _req("has_file_suffix", path="media", extensions=[".srt"]),
    _req("has_file_suffix", path="media", extensions=[".nfo"]),
    _req("has_file_suffix", path="media", extensions=[".gz"]),
    _req("has_file_suffix", path="media", extensions=[".xyz", ".ass"]),
    _req("has_file_suffix", path="media", extensions=[".tar.gz"]),
    _req("has_file_suffix", path="empty", extensions=[".srt"]),
    _req("has_file_suffix", path="missing", extensions=[".srt"]),
    _req("has_file_suffix", path="media", extensions="t"),
    _req("has_file_suffix", path="media", extensions=None),
    _req("has_file_suffix", path="media"),
    _req("copy", src="media/movie.mkv", dst="copied.mkv", progress_interval=100000),
    _req("stat", path="copied.mkv"),
    _req("copy", src="media/sub/deep/a.txt", dst=f"{R}/copied.txt", chunk_size=3, progress_interval=100000),
    _req("copy", src="media/missing", dst="copied2.mkv", progress_interval=100000),
    _req("copy", src="media/movie.mkv", dst="nodir/copied.mkv", progress_interval=100000),
    _req("copy", src="media/movie.mkv", progress_interval=100000),
    _req("rename", src="copied.mkv", dst="media/renamed.mkv"),
    _req("rename", src="copied.txt", dst="renamed.txt"),
    _req("rename", src="missing", dst="x"),
    _req("rename", src="renamed.txt", dst="nodir/x"),
    _req("rename", src="renamed.txt"),
    _req("unlink", path="media/renamed.mkv"),
    _req("unlink", path="media/renamed.mkv"),
    _req("unlink", path="empty"),
    _req("rmtree", path="trash"),
    _req("rmtree", path="dirlink"),
    _req("rmtree", path="media/Sub.SRT"),
    _req("rmtree", path="missing"),
    _req("rmtree", path=None),
    _req("listdir", path="."),
    _req("listdir", path="media/sub"),
    "not json\n",
    "[1, 2]\n",
    "\"\\ud800\"\n",
    "{\"op\": [\"x\"]}\n",
    "{\"op\": {}}\n",
    "{\"op\": \"nope\"}\n",
    "{\"op\": 1.0}\n",
    "{}\n",
    "{\"op\": \"stat\"}\n",
    "{\"op\": \"ping\"} trailing\n",
    "{\"op\": \"ping\",}\n",
    "{\"op\": NaN}\n",
    "{\"op\": \"ping\", \"op\": \"stat\", \"path\": \"media\"}\n",
    "{\"op\": \"pi\\u006eg\"}\n",
    "{\"op\": \"ping\"\n",
    "{\"op\": \"\\x\"}\n",
    "{\"op\": \"a\tb\"}\n",
    "{\"op\": 1" + "0" * 4300 + "}\n",
    "[" * 1200 + "]" * 1200 + "\n",
    "\u3000{\"op\": \"ping\"}\u3000\x1c\n",
    "{\"op\": \"ping\"}\r{\"op\": \"ping\"}\r\n",
    "\ufeff{\"op\": \"ping\"}\n",
    _req("ping"),
]


# ---------------------------------------------------------------------------
# 子进程：事件
# ---------------------------------------------------------------------------
def child_events(_payload: dict[str, Any]) -> dict[str, Any]:
    from app.application.outbox import (  # noqa: PLC0415
        DURABLE_EVENT_TOPICS,
        REQUIRED_OUTBOX_TOPICS,
    )
    from app.runtime.event.contracts import EVENT_CONTRACTS, normalize_event_type  # noqa: PLC0415
    from app.runtime.event.snapshot import snapshot_event_data  # noqa: PLC0415
    from app.schemas.types import EVENT_TYPE_NAMES, ChainEventType, EventType  # noqa: PLC0415

    def model_name(model: Any) -> Any:
        return None if model is None else model.__name__

    contracts = []
    models: dict[str, Any] = {}
    for event_type, contract in EVENT_CONTRACTS.items():
        contracts.append({
            "event_type": event_type.value,
            "event_name": contract.event_name,
            "payload_model": model_name(contract.payload_model),
            "payload_contract": contract.payload_contract,
            "mode": contract.mode,
            "visibility": contract.visibility.value,
            "delivery": contract.delivery.value,
            "error_behavior": contract.error_behavior.value,
            "ordering": contract.ordering,
            "input_model": model_name(contract.input_model),
            "output_model": model_name(contract.output_model),
            "schema_version": contract.schema_version,
            "payload_mode": contract.payload_mode.value,
            "validation_mode": contract.validation_mode.value,
            "sensitive_fields": list(contract.sensitive_fields),
            "legacy_reason": contract.legacy_reason,
        })
        for model in (contract.payload_model, contract.input_model, contract.output_model):
            if model is None or model.__name__ in models:
                continue
            # 只记录顶层字段与必填字段：完整 JSON Schema 会展开整棵媒体模型，体积过大。
            fields = model.model_fields
            models[model.__name__] = {
                "fields": list(fields),
                "required": [name for name, field in fields.items() if field.is_required()],
                "extra": model.model_config.get("extra"),
            }

    normalize_inputs = ["transfer.complete", "plugin.data.reset", "custom.plugin.event", "", "TransferComplete"]
    normalized = []
    for value in normalize_inputs:
        result = normalize_event_type(value)
        normalized.append({"input": value, "kind": type(result).__name__,
                           "value": getattr(result, "value", result)})

    snapshot_inputs = [("custom.plugin.event", {"a": 1}), ("module.reload", {}), ("transfer.rename", None)]
    snapshots = []
    for event_type, data in snapshot_inputs:
        snap = snapshot_event_data(event_type, data)
        snapshots.append({"event_type": event_type, "known": snap.known, "schema_version": snap.schema_version,
                          "payload_mode": snap.payload_mode, "validation_mode": snap.validation_mode})

    def members(enum_type: Any) -> list[dict[str, Any]]:
        return [{"name": item.name, "value": item.value, "title": EVENT_TYPE_NAMES.get(item)} for item in enum_type]

    return {
        "event_types": members(EventType),
        "chain_event_types": members(ChainEventType),
        "contracts": contracts,
        "durable_event_topics": {event.value: topic for event, topic in DURABLE_EVENT_TOPICS.items()},
        "required_outbox_topics": sorted(REQUIRED_OUTBOX_TOPICS),
        "normalize": normalized,
        "snapshots": snapshots,
        "models": dict(sorted(models.items())),
    }


# ---------------------------------------------------------------------------
# 子进程：调度器
# ---------------------------------------------------------------------------
def child_scheduler(_payload: dict[str, Any]) -> dict[str, Any]:
    import datetime as dt  # noqa: PLC0415
    import types  # noqa: PLC0415

    import pytz  # noqa: PLC0415
    from apscheduler.triggers.cron import CronTrigger  # noqa: PLC0415
    from apscheduler.triggers.date import DateTrigger  # noqa: PLC0415
    from apscheduler.triggers.interval import IntervalTrigger  # noqa: PLC0415

    import app.runtime.scheduling as scheduling  # noqa: PLC0415
    from app.runtime.scheduling import TimerUtils  # noqa: PLC0415
    from app.schemas.dashboard import ScheduleInfo, ScheduleProgress  # noqa: PLC0415

    def iso(value: Any) -> Any:
        return None if value is None else value.isoformat()

    def sequence(trigger: Any, start: dt.datetime, count: int) -> list[Any]:
        out: list[Any] = []
        previous = None
        now = start
        for _ in range(count):
            fire = trigger.get_next_fire_time(previous, now)
            out.append(iso(fire))
            if fire is None:
                break
            previous = now = fire
        return out

    cron = []
    for case in CRON_CASES:
        start = dt.datetime.fromisoformat(case["start"])
        zone_trigger = CronTrigger.from_crontab(case["expr"], timezone=case["tz"])
        pytz_trigger = TimerUtils.build_schedule_trigger("cron", case["expr"], case["tz"])
        cron.append({**case, "str": str(zone_trigger),
                     "zoneinfo": sequence(zone_trigger, start, case["count"]),
                     "pytz": sequence(pytz_trigger, start, case["count"])})
    cron_fields = []
    for case in CRON_FIELD_CASES:
        start = dt.datetime.fromisoformat(case["start"])
        trigger = CronTrigger(timezone=case["tz"], **case["fields"])
        cron_fields.append({**case, "str": str(trigger), "zoneinfo": sequence(trigger, start, case["count"])})
    cron_invalid = []
    for expr in CRON_INVALID:
        try:
            CronTrigger.from_crontab(expr, timezone="UTC")
            cron_invalid.append({"expr": expr, "error": None})
        except ValueError as error:
            cron_invalid.append({"expr": expr, "error": str(error)})

    interval = []
    for case in INTERVAL_CASES:
        now = dt.datetime.fromisoformat(case["now"])
        delta = dt.timedelta(seconds=case["seconds"])
        trigger = IntervalTrigger(seconds=case["seconds"], timezone=case["tz"], start_date=now + delta)
        answers = []
        for previous, offset in case["queries"]:
            prev = None if previous is None else now + delta * (previous + 1)
            answers.append(iso(trigger.get_next_fire_time(prev, now + dt.timedelta(seconds=offset))))
        interval.append({**case, "str": str(trigger), "answers": answers})

    date = []
    for value, tz in (("2026-07-19 20:30:00", "Asia/Shanghai"), ("2026-07-19T12:30:00+00:00", "America/New_York")):
        trigger = TimerUtils.build_schedule_trigger("date", value, tz)
        now = dt.datetime.fromisoformat("2026-07-19T00:00:00+00:00")
        date.append({"value": value, "tz": tz, "str": str(trigger),
                     "first": iso(trigger.get_next_fire_time(None, now)),
                     "second": iso(trigger.get_next_fire_time(trigger.run_date, trigger.run_date))})
    zone_date = DateTrigger(run_date=dt.datetime(2026, 7, 19, 20, 30, 0, 123456), timezone="Asia/Shanghai")
    date.append({"value": "2026-07-19T20:30:00.123456", "tz": "Asia/Shanghai", "zoneinfo": True,
                 "str": str(zone_date), "first": iso(zone_date.get_next_fire_time(None, zone_date.run_date)),
                 "second": None})

    normalize = []
    for case in NORMALIZE_CASES:
        try:
            result = TimerUtils.normalize_schedule_trigger(case["type"], case["value"], case["tz"],
                                                           require_future=case.get("require_future", False))
            normalize.append({**case, "result": list(result), "error": None})
        except ValueError as error:
            normalize.append({**case, "result": None, "error": str(error)})

    next_run = []
    for case in NEXT_RUN_CASES:
        now = dt.datetime.fromisoformat(case["now"])
        result = TimerUtils.get_schedule_next_run_time(case["type"], case["value"], case["tz"], now=now)
        next_run.append({**case, "result": iso(result)})

    fixed_now = dt.datetime.fromisoformat(TIME_DIFFERENCE_NOW)

    class _FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: D102
            return fixed_now.astimezone(tz) if tz is not None else fixed_now.replace(tzinfo=None)

        def astimezone(self, tz: Any = None) -> Any:  # noqa: D102
            return dt.datetime.astimezone(self, tz or dt.timezone.utc)

    original = scheduling.datetime
    scheduling.datetime = types.SimpleNamespace(datetime=_FixedDatetime, timezone=dt.timezone,
                                                timedelta=dt.timedelta)
    try:
        differences = []
        for offset in TIME_DIFFERENCE_OFFSETS:
            target = None if offset is None else fixed_now + dt.timedelta(seconds=offset)
            differences.append({"offset_seconds": offset, "result": TimerUtils.time_difference(target)})
    finally:
        scheduling.datetime = original

    return {
        "cron": cron,
        "cron_fields": cron_fields,
        "cron_invalid": cron_invalid,
        "interval": interval,
        "date": date,
        "normalize": normalize,
        "next_run": next_run,
        "time_difference": {"now": TIME_DIFFERENCE_NOW, "cases": differences},
        "timedelta": [{"micros": m, "str": str(dt.timedelta(microseconds=m))} for m in TIMEDELTA_MICROS],
        "pytz_localize": [
            {"tz": tz, "civil": civil, "result": pytz.timezone(tz).localize(dt.datetime.fromisoformat(civil)).isoformat()}
            for tz, civil in (("America/New_York", "2026-03-08T02:30:00"), ("America/New_York", "2026-11-01T01:30:00"),
                              ("Europe/London", "2026-03-29T01:30:00"), ("Asia/Shanghai", "1991-04-14T00:30:00"))
        ],
        "dashboard": {"ScheduleInfo": ScheduleInfo().model_dump(), "ScheduleProgress": ScheduleProgress().model_dump()},
    }


def _import_composition() -> Any:
    """
    导入 ``app.startup.composition.outbox``。

    该模块顶层导入 ``app.command``，会把整条下载链（含开源仓库里缺失的站点模块）拉进来；
    这里只用到 ``_stage_event_handlers``，因此用占位模块代替 ``app.command``。
    """
    import importlib  # noqa: PLC0415
    import types  # noqa: PLC0415

    if "app.command" not in sys.modules:
        placeholder = types.ModuleType("app.command")
        placeholder.CommandChain = object  # type: ignore[attr-defined]
        sys.modules["app.command"] = placeholder
    return importlib.import_module("app.startup.composition.outbox")


# ---------------------------------------------------------------------------
# 子进程：Outbox 单元（不需要数据库）
# ---------------------------------------------------------------------------
def child_outbox_units(_payload: dict[str, Any]) -> dict[str, Any]:
    import datetime as dt  # noqa: PLC0415

    import app.application.transfer.aiqueue as aiqueue  # noqa: PLC0415
    composition = _import_composition()
    from app.application import outbox as outbox_module  # noqa: PLC0415
    from app.application.outbox import ClaimedOutboxMessage, OutboxDispatcher  # noqa: PLC0415
    from app.application.webhook import build_webhook_request, sign_webhook_body  # noqa: PLC0415
    from app.schemas.types import EventType  # noqa: PLC0415

    sign = [{**case, "signature": sign_webhook_body(case["secret"], case["timestamp"], case["body"].encode())}
            for case in WEBHOOK_SIGN_CASES]
    requests = []
    for case in WEBHOOK_REQUEST_CASES:
        body, headers = build_webhook_request(case["payload"], secret=case["secret"], now=case["now"])
        requests.append({**case, "body": body.decode("utf-8"), "headers": [[k, v] for k, v in headers.items()]})

    now_text = [{"input": value, "text": aiqueue.utc_now_text(dt.datetime.fromisoformat(value))}
                for value in UTC_NOW_TEXT_CASES]
    original_now_text = aiqueue.utc_now_text
    aiqueue.utc_now_text = lambda now=None: "2026-01-02T03:04:05.000000+00:00"
    try:
        intent = aiqueue.build_webhook_intent("transfer.failed", "transfer.failed:1", {"title": "电影"})
    finally:
        aiqueue.utc_now_text = original_now_text
    webhook_intent = {"event_key": intent.event_key, "topic": intent.topic, "payload": intent.payload,
                      "payload_version": intent.payload_version}

    class _CaptureStore:
        def __init__(self) -> None:
            self.intents: tuple[Any, ...] = ()

        def stage_fanout(self, _message: Any, intents: tuple[Any, ...], _now: Any) -> None:
            self.intents = intents

    class _Events:
        def __init__(self, handler_ids: list[str]) -> None:
            self._ids = handler_ids

        def broadcast_handler_ids(self, _event_type: Any) -> list[str]:
            return list(self._ids)

    fanout = []
    saved = (composition.EventManager, composition.SqlAlchemyOutboxDispatchStore, composition.webhook_configured)
    try:
        for case in FANOUT_CASES:
            store = _CaptureStore()
            composition.EventManager = lambda case=case: _Events(case["handler_ids"])
            composition.SqlAlchemyOutboxDispatchStore = lambda _factory, store=store: store
            composition.webhook_configured = lambda: False
            message = ClaimedOutboxMessage(message_id=1, event_key=case["event_key"], topic="x",
                                           payload=case["payload"], payload_version=1, attempt=1)
            composition._stage_event_handlers(EventType(case["event_type"]), message)
            fanout.append({**case, "intents": [
                {"event_key": i.event_key, "topic": i.topic, "payload": i.payload, "payload_version": i.payload_version}
                for i in store.intents]})
    finally:
        composition.EventManager, composition.SqlAlchemyOutboxDispatchStore, composition.webhook_configured = saved

    class _RetryStore:
        def __init__(self) -> None:
            self.calls: list[dict[str, Any]] = []

        def retry(self, message_id: int, attempt: int, *, next_retry_at: Any, last_error: str, dead: bool) -> bool:
            self.calls.append({"next_retry_at": next_retry_at, "last_error": last_error, "dead": dead})
            return True

    base = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
    retry_store = _RetryStore()
    dispatcher = OutboxDispatcher(retry_store, {}, clock=lambda: base)
    retries = []
    for attempt in range(0, 20):
        message = ClaimedOutboxMessage(message_id=1, event_key="k", topic="t", payload={}, payload_version=1,
                                       attempt=attempt)
        dispatcher.retry_claimed(message, RuntimeError("e"))
        call = retry_store.calls[-1]
        retries.append({"attempt": attempt, "delay_seconds": int((call["next_retry_at"] - base).total_seconds()),
                        "dead": call["dead"]})
    long_error = "错" * 3999 + "🎬" + "x" * 10
    dispatcher.retry_claimed(ClaimedOutboxMessage(1, "k", "t", {}, 1, 1), RuntimeError(long_error))
    truncation = {"input": long_error, "last_error": retry_store.calls[-1]["last_error"]}

    dumps = []
    for text in JSON_DUMPS_CASES:
        value = json.loads(text)
        dumps.append({"input": text, "default": json.dumps(value),
                      "sorted_compact_unicode": json.dumps(value, ensure_ascii=False, separators=(",", ":"),
                                                           sort_keys=True)})

    return {
        "constants": {
            "lease_seconds": outbox_module.OUTBOX_LEASE_SECONDS,
            "max_inflight_topics": outbox_module.OUTBOX_MAX_INFLIGHT_TOPICS,
            "event_handler_topic_prefix": outbox_module.EVENT_HANDLER_TOPIC_PREFIX,
            "event_fanout_complete_field": outbox_module.EVENT_FANOUT_COMPLETE_FIELD,
            "webhook_delivery_topic": aiqueue.WEBHOOK_DELIVERY_TOPIC,
        },
        "webhook_sign": sign,
        "webhook_requests": requests,
        "utc_now_text": now_text,
        "webhook_intent": webhook_intent,
        "fanout": fanout,
        "retry": retries,
        "last_error_truncation": truncation,
        "json_dumps": dumps,
    }


# ---------------------------------------------------------------------------
# 子进程：Outbox 存储（一次性数据库）
# ---------------------------------------------------------------------------
def child_outbox_store(payload: dict[str, Any]) -> dict[str, Any]:
    import datetime as dt  # noqa: PLC0415

    from sqlalchemy import create_engine, text  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    composition = _import_composition()
    from app.application.outbox import (  # noqa: PLC0415
        OutboxDispatcher,
        OutboxIntent,
        OutboxLeaseLostError,
        deliver_outbox_effect,
    )
    from app.db.adapters.outbox import SqlAlchemyOutboxDispatchStore, SqlAlchemyOutboxStager  # noqa: PLC0415
    from app.db.models.outbox import OutboxMessage  # noqa: PLC0415
    from app.schemas.types import EventType  # noqa: PLC0415

    engine = create_engine(payload["db_url"], poolclass=None)
    try:
        OutboxMessage.__table__.create(engine)
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        store = SqlAlchemyOutboxDispatchStore(factory)
        t0 = dt.datetime.fromisoformat(OUTBOX_T0)
        state: dict[str, Any] = {"now": t0}
        dispatcher = OutboxDispatcher(store, {}, clock=lambda: state["now"])
        claimed: dict[str, Any] = {}

        def message_dict(message: Any) -> Any:
            if message is None:
                return None
            return {"message_id": message.message_id, "event_key": message.event_key, "topic": message.topic,
                    "payload": message.payload, "payload_version": message.payload_version,
                    "attempt": message.attempt}

        def rows() -> list[dict[str, Any]]:
            with engine.connect() as conn:
                result = conn.execute(text(
                    "SELECT id, event_key, topic, payload_version, payload::text AS payload, status, attempt, "
                    "next_retry_at, lease_until, last_error, created_at, completed_at FROM outboxmessage ORDER BY id"))
                return [dict(row._mapping) for row in result]

        class _Events:
            def __init__(self, handler_ids: list[str]) -> None:
                self._ids = handler_ids

            def broadcast_handler_ids(self, _event_type: Any) -> list[str]:
                return list(self._ids)

        class _FixedDatetime(dt.datetime):
            @classmethod
            def now(cls, tz: Any = None) -> Any:  # noqa: D102
                return state["now"].astimezone(tz)

        results = []
        for op in OUTBOX_OPS:
            if "now" in op:
                state["now"] = t0 + dt.timedelta(microseconds=op["now"])
            now = state["now"]
            lease = now + dt.timedelta(seconds=60)
            kind = op["op"]
            result: Any = None
            if kind in ("stage", "stage_duplicate"):
                intent = OutboxIntent(**op["intent"])
                session = factory()
                try:
                    SqlAlchemyOutboxStager(session).stage(intent, now)
                    session.commit()
                    result = "ok"
                except Exception as error:  # noqa: BLE001 - 唯一约束冲突
                    session.rollback()
                    result = {"error": type(error).__name__}
                finally:
                    session.close()
            elif kind == "claim":
                message = store.claim(now, lease, topic=op.get("topic"), exclude_topics=tuple(op.get("exclude", ())))
                if op.get("as") and message is not None:
                    claimed[op["as"]] = message
                result = message_dict(message)
            elif kind == "claim_by_event_key":
                result = message_dict(store.claim_by_event_key(op["event_key"], now, lease))
            elif kind == "renew":
                message = claimed[op["ref"]]
                result = store.renew(message.message_id, message.attempt, lease)
            elif kind == "complete":
                message = claimed[op["ref"]]
                result = store.complete(message.message_id, message.attempt, now)
            elif kind == "retry_claimed":
                dispatcher.retry_claimed(claimed[op["ref"]], RuntimeError(op["error"]))
                result = None
            elif kind == "stage_fanout":
                saved = (composition.EventManager, composition.SessionFactory, composition.datetime,
                         composition.webhook_configured)
                composition.EventManager = lambda op=op: _Events(op["handler_ids"])
                composition.SessionFactory = factory
                composition.datetime = _FixedDatetime
                composition.webhook_configured = lambda: False
                try:
                    composition._stage_event_handlers(EventType(op["event_type"]), claimed[op["ref"]])
                    result = "ok"
                except OutboxLeaseLostError as error:
                    result = {"lease_lost": str(error)}
                finally:
                    (composition.EventManager, composition.SessionFactory, composition.datetime,
                     composition.webhook_configured) = saved
            elif kind == "deliver_effect":
                effect = op["effect"]

                def run_effect(effect: Any = effect) -> Any:
                    if isinstance(effect, str):
                        raise RuntimeError(effect.removeprefix("error:"))
                    return effect

                try:
                    result = deliver_outbox_effect(store, op["event_key"], run_effect, clock=lambda: state["now"])
                except RuntimeError as error:
                    result = {"raised": str(error)}
            elif kind == "snapshot":
                result = rows()
            else:
                raise SystemExit(f"未知操作 {kind}")
            results.append(result)
        return {"results": results, "rows": rows()}
    finally:
        engine.dispose()


CHILDREN = {
    "events": child_events,
    "scheduler": child_scheduler,
    "outbox_units": child_outbox_units,
    "outbox_store": child_outbox_store,
}


def _run_child(mode: str, python_repo: str, payload: dict[str, Any]) -> Any:
    tmp = tempfile.mkdtemp(prefix="mprt-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps(payload), env=env, cwd=tmp, capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


# ---------------------------------------------------------------------------
# 一次性数据库
# ---------------------------------------------------------------------------
def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    import psycopg2  # noqa: PLC0415
    from sqlalchemy.engine import make_url  # noqa: PLC0415

    name = f"{prefix}_export_{secrets.token_hex(4)}"
    admin = psycopg2.connect(pg_url)
    admin.autocommit = True
    try:
        with admin.cursor() as cursor:
            cursor.execute(f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
        try:
            url = make_url(pg_url).set(drivername="postgresql+psycopg2", database=name)
            return func(url.render_as_string(hide_password=False))
        finally:
            with admin.cursor() as cursor:
                cursor.execute(f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')
    finally:
        admin.close()


# ---------------------------------------------------------------------------
# fsworker
# ---------------------------------------------------------------------------
def _build_tree(root: Path) -> None:
    for entry in FS_TREE:
        path = os.path.join(os.fsencode(root), bytes.fromhex(entry["path_hex"]))
        if entry["type"] == "dir":
            os.mkdir(path)
        elif entry["type"] == "file":
            with open(path, "wb") as handle:
                handle.write(entry["content"].encode("utf-8"))
            os.utime(path, ns=(entry["mtime_ns"], entry["mtime_ns"]))
        else:
            os.symlink(entry["target"], path)


def normalize_fs_line(line: str, root: str) -> str:
    """
    规范化一行 worker 输出：根目录换成 ``<root>``，抹掉设备号、inode、ctime，目录与符号链接的时间和大小。
    """
    value = json.loads(line.replace(root, R))
    result = value.get("result") if isinstance(value, dict) else None
    if isinstance(result, dict) and "dev" in result and "ino" in result:
        result["dev"] = 0
        result["ino"] = 0
        result["ctime_ns"] = 0
        if result.get("is_dir") or result.get("is_symlink"):
            result["mtime"] = 0
            result["mtime_ns"] = 0
            result["size"] = 0
    return json.dumps(value)


def export_fsworker(python_repo: str) -> dict[str, Any]:
    worker = os.path.join(python_repo, "app", "adapters", "system", "fsworker.py")
    root = tempfile.mkdtemp(prefix="mpfs-")
    try:
        _build_tree(Path(root))
        stdin = "".join(FS_INPUT).replace(R, root)
        process = subprocess.run(
            [sys.executable, "-I", "-B", worker], input=stdin.encode("utf-8"), cwd=root,
            env={"PATH": BASE_PATH, "LC_ALL": "C.UTF-8"}, capture_output=True, check=False, timeout=60,
        )
        if process.returncode != 0:
            raise SystemExit(f"fsworker 失败：\n{process.stderr.decode(errors='replace')}")
        lines = process.stdout.decode("ascii").split("\n")
        if lines[-1] != "":
            raise SystemExit("fsworker 输出没有以换行结束")
        output = [normalize_fs_line(line, root) for line in lines[:-1]]
        survivors = sorted(os.fsdecode(p) for p in os.listdir(os.fsencode(root)))
    finally:
        shutil.rmtree(root)
    return {"tree": FS_TREE, "input": FS_INPUT, "output": output, "root_after": survivors}


# ---------------------------------------------------------------------------
# 元数据与入口
# ---------------------------------------------------------------------------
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
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 管理连接，只用来建删一次性库")
    parser.add_argument("--pg-prefix", default="pgr29")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        sys.path.insert(0, python_repo)
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, default=str))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)

    events = _run_child("events", python_repo, {})
    scheduler = _run_child("scheduler", python_repo, {})
    units = _run_child("outbox_units", python_repo, {})
    store = _with_database(args.pg_url, args.pg_prefix,
                           lambda url: _run_child("outbox_store", python_repo, {"db_url": url}))
    fsworker = export_fsworker(python_repo)

    _write(output / "events" / "events.json",
           {"meta": _meta(python_repo, ("pydantic",), {"count": len(events["contracts"])}), **events})
    _write(output / "scheduler" / "triggers.json",
           {"meta": _meta(python_repo, ("APScheduler", "pytz"), {}), **scheduler})
    _write(output / "outbox" / "units.json", {"meta": _meta(python_repo, (), {}), **units})
    _write(output / "outbox" / "store.json",
           {"meta": _meta(python_repo, ("SQLAlchemy", "psycopg2-binary"), {"t0": OUTBOX_T0}),
            "ops": OUTBOX_OPS, **store})
    _write(output / "fsworker" / "protocol.json",
           {"meta": _meta(python_repo, (), {"count": len(fsworker["output"])}), **fsworker})
    print(f"事件契约 {len(events['contracts'])} 个，Outbox 操作 {len(OUTBOX_OPS)} 步，"
          f"fsworker 输出 {len(fsworker['output'])} 行，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
