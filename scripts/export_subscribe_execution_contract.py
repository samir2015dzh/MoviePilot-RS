#!/usr/bin/env python3
"""
从 Python 版导出订阅搜索队列、站点预算、检查点与批次接口契约（工单 #75）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_execution_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_execution \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``rules.json``：错误退避时长、等待汇总与文案、进程内执行准入、公开资源地址与候选白名单、检查点载荷的读写（格式 2、3）、
  执行状态与批次进度的投影。
- ``repository.json``：队列、检查点、站点租约与站点预算的多步场景。时钟可推进；逐步记录结果和有变化的表的全部列。
- ``api.json``：批次接口三个，以及订阅列表附带的执行状态；逐请求记录响应，场景结束时记录四张表。

结构取自 ``contracts/schema/baseline.sql``，场景间清空四张表并重置主键。
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib
import importlib.util
import json
import os
import sys
from dataclasses import asdict
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_execution_contract.py"
SCRIPTS = Path(__file__).resolve().parent
START = "2026-12-10T08:00:00.600000+00:00"
TABLES = ("subscriptionsearchbatch", "subscriptionsearchtask", "subscriptionsitebudget", "searchsession")


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


base = _load("export_subscribe_contract")
site, transfer, op = base.site, base.transfer, base.op


class Clock:
    """可推进的墙上时钟；保留小数秒以覆盖截断。"""

    now = dt.datetime.fromisoformat(START)

    @classmethod
    def reset(cls) -> None:
        cls.now = dt.datetime.fromisoformat(START)

    @classmethod
    def advance(cls, seconds: float) -> None:
        cls.now += dt.timedelta(seconds=seconds)


def at(seconds: int) -> str:
    """起始时刻之后若干秒的时间文本。"""
    return (dt.datetime.fromisoformat(START) + dt.timedelta(seconds=seconds)).isoformat(timespec="seconds")


# ---------------------------------------------------------------------------
# 样例：规则
# ---------------------------------------------------------------------------
OUTCOMES = ("success", "error", "rate_limited", "forbidden", "login_invalid", "timeout", "deferred", "skipped")
REASONS = (None, "busy", "cooldown", "rate_limit", "failing")


def _deferral(site_id: int, retry_at: str, reason: str | None = None) -> dict[str, Any]:
    return {"site_id": site_id, "retry_at": retry_at, "wait_reason": reason}


DEFERRALS = [
    {"deferrals": items, "started": started, "incremental": incremental}
    for items in (
        [], [_deferral(3, at(60), "busy")], [_deferral(3, at(60), "rate_limit"), _deferral(1, at(30), "cooldown")],
        [_deferral(3, at(60)), _deferral(1, at(60), "rate_limit"), _deferral(3, at(90), "busy"), _deferral(2, at(70), "failing")],
        [_deferral(5, at(600), "failing")], [_deferral(5, at(10), "rate_limit"), _deferral(6, at(10), "busy")],
    )
    for started, incremental in ((None, None), (False, False), (True, False), (True, True))
]
FAILURES = [[], ["站点甲：超时"], ["站点甲：超时", "站点乙：拒绝访问"]]
MESSAGES = [{"wait_reason": r, "message": m} for r in REASONS for m in (None, "", "站点甲 21:00 继续")]

ADMISSION = [
    ["acquire", "a", 1, "search", 60], ["acquire", "b", 1, "match", 60], ["acquire", "c", 2, "match", 0], ["expired", "a"],
    ["advance", 1], ["expired", "c"], ["advance", 59], ["expired", "a"], ["acquire", "d", 1, "search", 5], ["release", "a"],
    ["release", "a"], ["acquire", "e", 1, "match", 30], ["release", "a"], ["expired", "e"], ["release", "e"], ["release", "c"],
    ["acquire", "f", 2, "search", -5], ["advance", 0.5], ["expired", "f"],
]

SECRET = "0123456789abcdef0123456789abcdef"
URLS = [
    None, "", "https://a.example/details.php?id=12", "https://a.example/details.php?id=12&hit=1", "http://a.example/t/12?TID=3#c",
    "https://a.example/download.php?id=1&passkey=x", "https://a.example/download.php?id=1&passkey=", "ftp://a.example/x", "magnet:?xt=1",
    "https://user:pw@a.example/x", "https://user@a.example/x", "https://@a.example/x", "https://:@a.example/x",
    f"https://a.example/rss/{SECRET}/12", f"https://a.example/{SECRET}.torrent?id=1", "https://a.example/1234567890123456789012",
    "https://a.example/123456789012345678901234567890", "https://a.example/deadbeefdeadbee", "https://a.example/deadbeefdeadbeef",
    "https://a.example/ghijklmnopqrstuvwxyzabcdef", "https://a.example/ghijklmnopqrstuvwxyz1234", "https://a.example/ghijklmnopqrstuvwxy123",
    "https://a.example/some-long-slug-with-many-words-and-2024", "https://a.example/a?type=x&https=1&torrent_id=9", "https://a.example/a?",
    "https://a.example?id=1", "https:a/b?id=1", "https:///x?id=1", "HTTPS://A.example/X?ID=1", " https://a.example/a b?id=1 ",
    "https://a.example/a?id=%E4%B8%AD&tid=a+b", "https://a.example/a?id", "https://a.example/a?id=1&&tid=", "//a.example/x", "/relative?id=1",
    "https://a.example/a?id=1#passkey=abc", "https://a.example/deadbeefdeadbeef.x.torrent", "https://a.example/中文路径?torrentid=1",
]
TORRENTS = [
    {}, {"site": 1, "site_name": "站点甲", "title": "标题 2024", "description": None, "size": 1.5e9, "seeders": 5, "peers": 1, "grabs": 9,
         "site_cookie": "COOKIE", "site_ua": "UA", "site_order": 3, "pri_order": 100, "labels": ["中字"], "hit_and_run": True,
         "page_url": "https://a.example/details.php?id=12", "enclosure": "https://a.example/download.php?id=12"},
    {"title": "票据", "enclosure": "https://a.example/download.php?id=12&passkey=abc", "page_url": "https://a.example/t/1?passkey=1"},
    {"title": "路径票据", "enclosure": f"https://a.example/dl/{SECRET}", "page_url": "https://a.example/t/1"},
    {"title": "无编号", "enclosure": "https://a.example/dl/file.torrent"}, {"title": "类型", "enclosure": "https://a.example/dl?type=1"},
    {"title": "空编号", "enclosure": "https://a.example/dl?id=&type=1"}, {"title": "内嵌请求", "enclosure": "[eyJhIjoxfQ==]https://a.example/api"},
    {"media_source": "themoviedb", "media_id": "100", "category": "电影", "pubdate": "2026-12-01 10:00:00", "freedate": "2026-12-11 10:00:00",
     "uploadvolumefactor": 2.0, "downloadvolumefactor": 0.0},
]


def _cursor(**cols: Any) -> dict[str, Any]:
    return {"next_page": 0, "exhausted": False, "failed": False, "seen": [], "closed": [], "found": False, "last_request_at": 0,
            "refresh_pending": False, "head_refresh": False, "last_page_signature": None, "error": None, "failure_outcome": None,
            "page_limit": None, "matched_work": False, "unmatched_pages": 0, **cols}


def _checkpoint(**cols: Any) -> dict[str, Any]:
    return {"format": 3, "contract": "c" * 8, "media_identity": '{"id": "100"}',
            "collection": {"targets": ["1:3", "1:1", "1:10", "1:2"], "sources": {
                "2:剧甲": _cursor(next_page=2, seen=["1:2", "1:1"], closed=["1:1"], found=True, last_request_at=1796889600.25,
                                last_page_signature="s" * 8, matched_work=True),
                "1:剧甲": _cursor(next_page=1, failed=True, error="超时", failure_outcome="timeout", page_limit=3, unmatched_pages=2)},
                "settled": ["1:1"], "fallback": ["1:3"], "released": {"1": 10, "0": 2}, "deferred": ["1:2"]},
            "identity": {"b": {"targets": ["1:3"], "source": "2:剧甲"}, "a": {"targets": ["1:2"], "source": "2:剧甲"}},
            "candidates": {"b": {"torrent": {"title": "乙", "size": 1.0}}, "a": {"torrent": {"title": "甲"}}},
            "attempted": ["b", "a"], "queries": {"2:剧甲": {"site": 2, "keyword": "剧甲"}, "1:剧甲": {"site": 1, "keyword": "剧甲"}},
            "keywords": ["剧甲", "Show"], "keyword_index": 1, "retry": {"2:剧甲": at(60)}, "retry_reasons": {"2:剧甲": "busy"},
            "recovery_failures": {"a": 1}, "submitted": ["1:1"], "first_pass_done": True, "long_waits": {"1:剧甲": [at(900), "rate_limit"]},
            "cooldowns": {"1:2": [None, at(30)]}, "saved_at": 1796889000.5, **cols}


def checkpoints() -> list[dict[str, Any]]:
    legacy = _checkpoint(format=2)
    for key in ("keywords", "retry", "retry_reasons", "recovery_failures", "submitted", "first_pass_done", "long_waits", "cooldowns",
                "attempted"):
        legacy.pop(key)
    for cursor in legacy["collection"]["sources"].values():
        for key in ("matched_work", "unmatched_pages", "failure_outcome", "page_limit"):
            cursor.pop(key)
        cursor["budget_deferrals"] = 3
    legacy["collection"]["sources"]["3:剧甲"] = {"next_page": 0, "exhausted": False, "failed": False}
    del legacy["collection"]["released"], legacy["collection"]["deferred"]
    empty = _checkpoint(collection={"targets": ["movie"], "sources": {}, "settled": [], "fallback": [], "released": None, "deferred": None},
                        identity={}, candidates={}, attempted=[], queries={}, keywords=[], keyword_index=0, retry={}, retry_reasons={},
                        recovery_failures={}, submitted=[], first_pass_done=False, long_waits={}, cooldowns={})
    return [_checkpoint(), legacy, empty, _checkpoint(contract=None)]


# ---------------------------------------------------------------------------
# 样例：状态投影
# ---------------------------------------------------------------------------
def task_row(index: int, batch: str = "b1", state: str = "queued", **cols: Any) -> dict[str, Any]:
    running = state == "running"
    active = state in ("queued", "running")
    return {"id": index, "task_id": f"t{index}", "batch_id": batch, "subscription_id": index,
            "active_key": f"subscription:{index}" if active else None, "source": "automatic", "priority": 10, "position": index,
            "state": state, "phase": "searching" if running else state, "current_site_id": 7 if running else None, "pending_site_ids": None,
            "attempt_count": 0 if state == "queued" else 1, "cancel_requested": 0, "lease_owner": "o" if running else None,
            "lease_token": f"lease-{index}" if running else None, "lease_expires_at": at(900) if running else None, "available_at": at(0),
            "created_at": at(-60), "updated_at": at(-60 + index), "started_at": None if state == "queued" else at(-50),
            "finished_at": None if active else at(-10), "last_error": None, **cols}


def batch_row(index: int, name: str = "b1", state: str = "queued", total: int = 1, **cols: Any) -> dict[str, Any]:
    return {"id": index, "batch_id": name, "source": "automatic", "state": state, "priority": 10, "total_count": total, "finished_count": 0,
            "failed_count": 0, "cancelled_count": 0, "skipped_count": 0, "cancel_requested": 0, "created_at": at(-60), "updated_at": at(index),
            "started_at": None, "finished_at": None, "last_error": None, **cols}


STATES = ("queued", "running", "completed", "failed", "cancelled", "skipped")
PHASES = ("queued", "matching", "searching", "scheduled", "waiting_subscription", "waiting_site_budget", "preparing", "submitting",
          "cancelling", "unknown", "")
ERRORS = (None, "", " \n\t ", "第一行\n  第二行\t尾", "错" * 600, "\x1c控制 空白\u3000全角")

RESOURCES = [
    {"title": "下载一", "decision": "submitted", "site": 1}, {"title": "拒绝一", "decision": "rejected", "reason": "分辨率不符"},
    {"title": "拒绝二", "decision": "rejected"}, {"title": "拒绝三", "decision": "rejected", "reason": ""},
    {"title": "拒绝四", "decision": "rejected", "reason": "分辨率不符"}, {"title": "相关", "decision": "related"}, "坏数据", None,
    {"title": "下载二", "decision": "submitted", "task_id": "旧", "subscription_download": "upgrade"},
]
ACTIVITIES = [
    None, {"counts": {}, "details": {}},
    {"counts": {"submitted": 3, "initial_submitted": 1, "upgrade_submitted": 2, "full_upgrade_submitted": 1, "rejected": 9, "other": 5},
     "details": {"resources": RESOURCES}},
    {"counts": {"submitted": True, "initial_submitted": "2", "upgrade_submitted": 1.5, "rejected": -1}, "details": {"resources": RESOURCES}},
    {"counts": {"rejected": 0}, "details": {"rejection_reasons": {"乙": 2, "甲": 2, "丙": 5, "": 3, "零": 0, "负": -1, "字": "4", "真": True}}},
    {"counts": {"rejected": "3"}, "details": {"rejection_reasons": {"甲": 1}, "resources": "坏"}},
    {"counts": {"submitted": 130}, "details": {"resources": [{"title": f"下载{i}", "decision": "submitted"} for i in range(70)]}},
]


def status_cases() -> list[dict[str, Any]]:
    cases = [{"task": task_row(1, state=state, phase=phase, cancel_requested=cancel)}
             for state in STATES for phase in PHASES for cancel in (0, 1)]
    return cases + [{"task": task_row(1, state="failed", last_error=error)} for error in ERRORS]


def batch_cases() -> list[dict[str, Any]]:
    def tasks(*items: tuple[str, int]) -> list[dict[str, Any]]:
        return [{"task": task_row(i, state=state), "activity": ACTIVITIES[number]} for i, (state, number) in enumerate(items, 1)]

    return [
        {"batch": batch_row(1), "tasks": []}, {"batch": batch_row(1), "tasks": tasks(("queued", 0))},
        {"batch": batch_row(1, state="running", total=3, finished_count=1), "tasks": tasks(("completed", 2), ("queued", 0), ("running", 1))},
        {"batch": batch_row(1, state="running", total=3, finished_count=1), "tasks": tasks(("completed", 3), ("queued", 4), ("queued", 5))},
        {"batch": batch_row(1, state="failed", total=4, finished_count=1, failed_count=1, cancelled_count=1, skipped_count=1,
                            last_error=ERRORS[3]), "tasks": tasks(("completed", 4), ("failed", 2), ("cancelled", 3), ("skipped", 0))},
        {"batch": batch_row(1, state="completed", total=2, finished_count=2), "tasks": tasks(("completed", 6), ("completed", 6))},
        {"batch": batch_row(1, state="cancelling", cancel_requested=1), "tasks": tasks(("running", 1))},
        {"batch": batch_row(1, state="cancelling"), "tasks": tasks(("running", 1))},
        {"batch": batch_row(1, state="skipped", skipped_count=1), "tasks": tasks(("skipped", 1))},
    ]


# ---------------------------------------------------------------------------
# 样例：仓储
# ---------------------------------------------------------------------------
def enqueue(ids: list[int], source: str = "automatic", priority: int = 10, save: str = "e", **extra: Any) -> dict[str, Any]:
    return op("enqueue", ids=ids, source=source, priority=priority, save=save, **extra)


def claim(save: str = "t", owner: str = "w1", lease: int = 900) -> dict[str, Any]:
    return op("claim", owner=owner, lease=lease, save=save)


def held(name: str, task: str = "t", /, **args: Any) -> dict[str, Any]:
    """以 ``task`` 步骤认领到的租约执行一次操作。"""
    return op(name, **{"task_id": f"${task}.task_id", "lease": f"${task}.lease_token", **args})


def finish(task: str = "t", state: str = "completed", error: str | None = None) -> dict[str, Any]:
    return held("finish", task, state=state, error=error)


def defer(task: str = "t", seconds: int = 60, **args: Any) -> dict[str, Any]:
    return held("defer", task, available_at=at(seconds), **args)


def advance(seconds: float) -> dict[str, Any]:
    return op("advance", seconds=seconds)


def sql(statement: str) -> dict[str, Any]:
    return op("sql", statement=statement)


def cancel(batch: str = "$e.batch.batch_id") -> dict[str, Any]:
    return op("cancel", batch_id=batch)


def queue_scenarios() -> list[dict[str, Any]]:
    scenarios = [
        ("enqueue_coalesces_active_tasks", [
            enqueue([3, 1, 3, 2], "manual", 100, "a"), enqueue([], save="b"), advance(5), enqueue([2, 4], save="c"),
            enqueue([1, 2, 4], "schedule", 20, "d"), enqueue([4], "targeted", 90, "f"), op("batch", batch_id="$a.batch.batch_id"),
            op("batch", batch_id="$d.batch.batch_id"), op("batch", batch_id="missing"),
        ]),
        ("enqueue_schedules_new_subscriptions", [
            enqueue([1, 2, 3], "new", 50, "a", available_at={"1": at(300), "2": at(-5), "9": at(1)}),
            enqueue([1], "automatic", 10, "b"), enqueue([4], "automatic", 10, "c", available_at={"4": at(300)}),
            enqueue([4], "new", 50, "d", available_at={"4": at(600)}), enqueue([4], "new", 50, "f", available_at={"4": at(200)}),
            enqueue([5], "new", 50, "g", available_at={"5": at(300)}), enqueue([5], "manual", 100, "h"), claim("t"), claim("u"),
        ]),
        ("enqueue_merges_waiting_task", [
            enqueue([1]), claim(), defer(pending=[3, 5], message="等站点"), enqueue([1], "automatic", 10, "a"),
            enqueue([1], "automatic", 5, "b", refresh=True), claim("u"), defer("u", 600, pending=[5], message="再等"),
            enqueue([1], "manual", 10, "c"), claim("v"), defer("v", 900, pending=[7], message="又等"), enqueue([1], "schedule", 30, "d"),
            enqueue([1], "targeted", 90, "f"),
        ]),
        ("enqueue_merges_running_task", [
            enqueue([1]), claim(), defer(seconds=0, pending=[3]), claim("u"), held("phase", "u", phase="searching", site_id=3),
            enqueue([1], "manual", 100, "a"), enqueue([1], "automatic", 10, "b", refresh=True), held("finish", "u", state="completed"),
            enqueue([1], save="c"),
        ]),
        ("enqueue_fills_missing_available_at", [
            enqueue([1]), sql("UPDATE subscriptionsearchtask SET available_at = NULL"), enqueue([1], "automatic", 10, "a"),
            sql("UPDATE subscriptionsearchtask SET available_at = NULL"), claim(),
        ]),
        ("claim_follows_priority_and_age", [
            enqueue([1, 2], "automatic", 10, "a"), advance(1), enqueue([3], "schedule", 50, "b"), enqueue([4], "manual", 100, "c"),
            enqueue([5], "automatic", 10, "d", available_at={"5": at(3600)}), claim("t1"), claim("t2"), claim("t3"),
            enqueue([6], "schedule", 60, "f"), claim("t4"), claim("t5"), claim("t6"),
        ]),
        ("claim_prefers_starved_tasks", [
            enqueue([1], "automatic", 10, "a"), advance(899), enqueue([2], "schedule", 50, "b"), claim("t1"), enqueue([3], "schedule", 50, "c"),
            advance(1), enqueue([4], "manual", 100, "d"), claim("t2"), claim("t3"), claim("t4"), claim("t5"),
        ]),
        ("claim_orders_equal_tasks", [
            enqueue([4, 3], save="a", available_at={"4": at(-10), "3": at(-20)}), enqueue([2, 1], save="b"),
            claim("t1"), claim("t2"), claim("t3"), claim("t4"),
        ]),
        ("finish_aggregates_batch", [
            enqueue([1, 2, 3, 4], "manual", 100), claim("a"), claim("b"), held("phase", "a", phase="searching", site_id=9), advance(3),
            finish("a"), finish("a"), finish("b", "failed", "站点超时"), claim("c"), finish("c", "skipped", "无需搜索"),
            claim("d"), finish("d", "cancelled"), op("batch", batch_id="$e.batch.batch_id"),
        ]),
        ("finish_states", [
            enqueue([1], save="a"), claim("a1"), finish("a1", "skipped", "暂停"), enqueue([2, 3], save="b"), claim("b1"), claim("b2"),
            finish("b1", "cancelled", "订阅已删除"), finish("b2", "skipped", ""), enqueue([4], save="c"), claim("c1"),
            finish("c1", "bogus"), finish("c1", "running"), finish("c1", "completed", "提示"), enqueue([5], save="d"), claim("d1"),
            finish("d1", "completed"),
        ]),
        ("stale_lease_is_rejected", [
            enqueue([1]), claim("a", "w1", 60), op("claim", owner="w2", lease=60, save="none"), advance(59), claim("b", "w2", 60), advance(1),
            claim("c", "w2", 0), held("phase", "a", phase="searching", site_id=1), finish("a"), held("release", "a"),
            held("release", "a", cancelled=True), defer("a"), op("finish", task_id="missing", lease="$c.lease_token", state="completed"),
            op("phase", task_id="$c.task_id", lease="$c.lease_token", phase="preparing"), advance(1), claim("d", "w3", 60), finish("c"),
            finish("d"), claim("f"),
        ]),
        ("expired_lease_keeps_owner_until_reclaimed", [
            enqueue([1]), claim("a", "w1", 10), advance(600), held("phase", "a", phase="searching", site_id=2), finish("a"),
        ]),
        ("release_requeues_or_cancels", [
            enqueue([1, 2]), claim("a"), held("phase", "a", phase="searching", site_id=4), advance(2), held("release", "a"), claim("b"),
            held("release", "b", cancelled=True), claim("c"), defer("c", 0, pending=[8], message="等站点"), claim("d"), held("release", "d"),
        ]),
        ("defer_keeps_or_replaces_pending_sites", [
            enqueue([1]), claim("a"), defer("a", 30, phase="waiting_subscription", message="正在处理"), claim("x"), advance(30),
            claim("b"), defer("b", 60, pending=[3, 1], message="等站点"), advance(30), claim("c"), defer("c", 90), advance(30), claim("d"),
            defer("d", 91, pending=[]), advance(1), claim("f"), held("defer_sites", "f", retry_at=at(300), sites=[4, 2], reason="rate_limit"),
            advance(300), claim("g"), held("defer_sites", "g", retry_at=at(400), sites=[4], reason="busy", message="站点甲稍后继续"),
        ]),
        ("cancel_queued_and_running", [
            enqueue([1, 2, 3], "manual", 100), claim("a"), held("phase", "a", phase="searching", site_id=6), op("cancelled", task_id="$a.task_id"),
            cancel(), op("cancelled", task_id="$a.task_id"), op("cancelled", task_id="missing"), claim("b"),
            held("phase", "a", phase="submitting"), enqueue([1, 2], "automatic", 10, "f"), cancel(), held("release", "a"), cancel(),
            cancel("missing"),
        ]),
        ("cancel_wins_over_defer", [enqueue([1, 2]), claim("a"), cancel(), defer("a", 60, pending=[1], message="等"), cancel()]),
        ("cancel_does_not_override_finish", [
            enqueue([1, 2]), claim("a"), claim("b"), cancel(), finish("a"), finish("b"), enqueue([3], save="c"), claim("d"),
            op("cancel", batch_id="$c.batch.batch_id"), finish("d", "failed", "出错"),
        ]),
        ("cancel_skipped_batch", [enqueue([1]), claim("a"), finish("a", "skipped", "暂停"), cancel(), cancel()]),
        ("cancel_empty_batch", [enqueue([]), cancel()]),
        ("cancel_flag_on_batch_only", [
            enqueue([1, 2]), claim("a"), sql("UPDATE subscriptionsearchbatch SET cancel_requested = 1"), op("cancelled", task_id="$a.task_id"),
            held("release", "a"), claim("b"), defer("b", 5),
        ]),
        ("expired_cancellation_is_settled_on_claim", [
            enqueue([1, 2]), claim("a", "w1", 30), claim("b", "w1", 60), op("session_create", task_id="$a.task_id", payload="甲", lease="$a.lease_token"),
            cancel(), claim("c"), advance(30), claim("d"), finish("a"), advance(30), enqueue([1, 2], save="f"), claim("g"),
        ]),
    ]
    return [{"name": name, "steps": steps} for name, steps in scenarios]


def session_scenarios() -> list[dict[str, Any]]:
    def create(task: str, payload: str, save: str = "s", **args: Any) -> dict[str, Any]:
        return held("session_create", task, payload=payload, save=save, **args)

    def save(task: str, snapshot: str, payload: str, name: str = "s2", **args: Any) -> dict[str, Any]:
        return op("session_save", snapshot=f"${snapshot}", payload=payload, save=name, **{"lease": f"${task}.lease_token", **args})

    def delete(task: str, snapshot: str, **args: Any) -> dict[str, Any]:
        return op("session_delete", snapshot=f"${snapshot}", **{"lease": f"${task}.lease_token", **args})

    read = held("session_get", "a")
    return [{"name": name, "steps": steps} for name, steps in [
        ("checkpoint_versions", [
            enqueue([1]), claim("a"), read, create("a", "一", lease=None), create("a", "一", lease="other"), create("a", "一"), read,
            save("a", "s", '{"页": 2}'), save("a", "s", "迟到", "x"), save("a", "s2", "无租约", "x", lease=None), create("a", "接管", "s3"),
            save("a", "s2", "旧版本", "x"), delete("a", "s2"), delete("a", "s3", lease="other"), delete("a", "s3"), read,
            save("a", "s3", "已删", "x"), op("session_create", task_id="missing", payload="x", lease="$a.lease_token"),
        ]),
        ("checkpoint_handover", [
            enqueue([1]), claim("a", "w1", 60), create("a", "甲"), advance(60), save("a", "s", "过期", "x"), create("a", "过期", "x"), delete("a", "s"),
            claim("b", "w2", 60), read, save("b", "s", "乙", "sb"), save("a", "s", "迟到", "x"), create("b", "丙", "sc"),
        ]),
        ("checkpoint_survives_requeue", [
            enqueue([1]), claim("a"), create("a", "甲"), held("release", "a"), read, save("a", "s", "已交还", "x"), claim("b"), save("b", "s", "续", "sb"),
            defer("b", 0, pending=[1]), read, claim("c"), finish("c"), read,
        ]),
        ("checkpoint_follows_cancel", [
            enqueue([1, 2]), claim("a"), create("a", "甲"), claim("b"), create("b", "乙", "sb"), held("release", "b"), cancel(),
            save("a", "s", "取消后", "x"), create("a", "取消后", "x"), delete("a", "s"), read, held("release", "a"), read,
        ]),
        ("checkpoint_retention", [
            enqueue([1, 2, 3]), claim("a"), claim("b"), claim("c"), create("a", "甲"), create("b", "乙", "sb"),
            sql(f"UPDATE searchsession SET updated_at = '{at(-14 * 86400)}' WHERE payload = '甲'"),
            sql(f"UPDATE searchsession SET updated_at = '{at(-14 * 86400 - 1)}' WHERE payload = '乙'"),
            create("c", "丙", "sc"), sql(f"UPDATE searchsession SET updated_at = '{at(-15 * 86400)}', version = 4"), create("a", "新甲", "sa"),
            sql(f"UPDATE searchsession SET updated_at = '{at(-15 * 86400)}'"), create("a", "无效", "x", lease=None),
        ]),
    ]]


def site_scenarios() -> list[dict[str, Any]]:
    def site_claim(save: str, site_id: int = 1, interval: float = 0, owner: str = "w1", lease: int = 900) -> dict[str, Any]:
        return op("claim_site", site_id=site_id, owner=owner, lease=lease, interval=interval, save=save)

    def site_finish(name: str, outcome: str, seconds: int = 0, error: str | None = None, site_id: int = 1) -> dict[str, Any]:
        return op("finish_site", site_id=site_id, lease=f"${name}.lease_token", outcome=outcome, next=at(seconds), error=error)

    return [{"name": name, "steps": steps} for name, steps in [
        ("site_lease_is_exclusive", [
            site_claim("a"), site_claim("b", owner="w2"), site_claim("c", 2, owner="w2"), site_finish("a", "success", site_id=2),
            site_finish("a", "success"), site_finish("a", "success"), site_claim("d", owner="w2", lease=5), advance(4), site_claim("f"),
            advance(1), site_claim("g", lease=0), site_finish("d", "error"), site_finish("g", "skipped"),
        ]),
        ("site_failures_and_recovery", [
            site_claim("a"), site_finish("a", "timeout", 300, "超时"), site_claim("b"), advance(300), site_claim("c"),
            site_finish("c", "error", 660, "出错"), advance(360), site_claim("d"), site_finish("d", "success", 660), site_claim("f"),
            site_finish("f", "success", 660), site_claim("g"), site_finish("g", "success", 660), site_claim("h"), site_finish("h", "skipped", 9999),
            site_claim("i"), site_finish("i", "deferred", 9999, "流控"), site_claim("j"), site_claim("k", interval=10),
        ]),
        ("site_request_interval", [
            site_claim("a", interval=10), site_claim("b", interval=10), site_claim("b2"), site_finish("a", "success", 11), site_claim("c", interval=10),
            site_claim("d"), site_finish("d", "skipped", 11), site_claim("f", interval=0.5), advance(11), site_claim("g", interval=0.5),
            site_finish("g", "error", 2, "错"), site_claim("h", interval=3), advance(1.4), site_claim("i", interval=3.2),
        ]),
        ("site_odd_leases", [
            site_claim("a"), sql("UPDATE subscriptionsitebudget SET lease_expires_at = NULL"), site_claim("b"),
            sql("UPDATE subscriptionsitebudget SET lease_token = NULL"), site_claim("c", interval=1),
        ]),
    ]]


def budget_scenarios() -> list[dict[str, Any]]:
    def budget(name: str, task: str = "t", pending: list[int] | None = None, metrics: str = "m") -> dict[str, Any]:
        return op("budget", name=name, owner="w", task_id=f"${task}.task_id", lease=f"${task}.lease_token", pending=pending, metrics=metrics)

    def acquire(name: str, site_id: int, save: str, interval: float = 0) -> dict[str, Any]:
        return op("acquire", budget=name, site_id=site_id, interval=interval, save=save)

    def done(name: str, saved: str, outcome: str = "success", *, attempted: bool = True, error: str | None = None,
             deferral: float = 0) -> dict[str, Any]:
        return op("budget_finish", budget=name, claim=f"${saved}", outcome=outcome, attempted=attempted, error=error, deferral=deferral)

    metrics = op("metrics", metrics="m")
    failing = [step for i, outcome in enumerate(("timeout", "timeout", "rate_limited", "error", "forbidden", "login_invalid", "error"))
               for step in (acquire("a", 1, f"c{i}", 10), done("a", f"c{i}", outcome, error=f"错误{i}"), acquire("a", 1, "x", 10),
                            advance(21600))]
    return [{"name": name, "steps": steps} for name, steps in [
        ("budget_reports_phase_and_metrics", [
            enqueue([1, 2]), claim("t"), claim("u"), budget("a", "t", [3, 1]), budget("b", "u"), acquire("a", 1, "c1"), acquire("b", 1, "c2"),
            op("record_request", budget="a", site_id=1, candidates=12), op("record_request", budget="b", site_id=2, candidates=0),
            op("record_success", budget="a", site_id=1), op("has_success", budget="a"), op("has_success", budget="b"), done("a", "c1"),
            done("a", "c1"), op("release_failure", budget="a"), op("budget_finish", budget="a", claim={"site_id": 1, "retry_at": at(0),
               "consecutive_failures": 0, "lease_token": None}, outcome="success", attempted=True, error=None, deferral=0), metrics,
        ]),
        ("budget_interval", [
            enqueue([1]), claim(), budget("a"), acquire("a", 1, "c1", 10), done("a", "c1"), acquire("a", 1, "c2", 10), acquire("a", 1, "c3"),
            done("a", "c3", attempted=False), advance(11), acquire("a", 1, "c4", 10), done("a", "c4", "skipped", attempted=False),
            acquire("a", 1, "c5", 10), done("a", "c5", "success", attempted=False, error="未请求"), acquire("a", 1, "c6", 30),
            done("a", "c6", "error", error="出错"), acquire("a", 1, "c7", 30), metrics,
        ]),
        ("budget_deferral", [
            enqueue([1]), claim(), budget("a"), acquire("a", 1, "c1", 10), done("a", "c1", "deferred", attempted=False, error="流控", deferral=90.7),
            acquire("a", 1, "c2", 10), advance(91), acquire("a", 1, "c3", 10), done("a", "c3", "deferred", deferral=-5), acquire("a", 1, "c4", 10),
            advance(20), acquire("a", 1, "c5", 10), done("a", "c5", "deferred", deferral=2.25), metrics,
        ]),
        ("budget_backoff_grows", [enqueue([1]), claim(), budget("a"), *failing, metrics]),
        ("budget_stops_when_cancelled", [
            enqueue([1]), claim(), budget("a"), acquire("a", 1, "c1"), cancel(), acquire("a", 2, "c2"), done("a", "c1"), metrics,
            enqueue([2], save="f"), claim("u"), budget("b", "u"), acquire("b", 1, "c3"), op("stop", budget="b"), acquire("b", 2, "c4"), done("b", "c3"),
        ]),
    ]]


# ---------------------------------------------------------------------------
# 样例：接口
# ---------------------------------------------------------------------------
ADMIN, USER, OTHER = base.ADMIN, base.USER, base.OTHER


def api_seed(batches: list[dict[str, Any]], tasks: list[dict[str, Any]], activities: list[dict[str, Any]] = ()) -> list[str]:  # type: ignore[assignment]
    subscribes = [base.subscribe(i, f"剧{i}", base.TV, "themoviedb", str(100 + i), owner)
                  for i, owner in ((1, USER), (2, USER), (3, OTHER), (4, ADMIN))]
    return (site._rows_sql("subscribe", subscribes) + site._rows_sql("subscriptionsearchbatch", batches)  # noqa: SLF001
            + site._rows_sql("subscriptionsearchtask", tasks) + site._rows_sql("subscribeactivity", list(activities))  # noqa: SLF001
            + site._rows_sql("searchsession", [{"id": t["id"], "task_id": t["task_id"], "version": 0, "payload": "{}", "updated_at": at(0)}  # noqa: SLF001
                                               for t in tasks if t["state"] in ("queued", "running")]))


def activity(index: int, number: int) -> dict[str, Any]:
    return base.activity(index, f"key-{index}", status="running", event_id=f"t{index}", **ACTIVITIES[number])


def api_scenarios() -> list[dict[str, Any]]:
    def req(method: str, path: str, user: str = ADMIN, **extra: Any) -> dict[str, Any]:
        return base.req(method, path, user, **extra)

    def listing(user: str = ADMIN, **query: str) -> dict[str, Any]:
        return req("GET", "/execution/batches", user, **({"query": query} if query else {}))

    def one(name: str, user: str = ADMIN) -> dict[str, Any]:
        return req("GET", f"/execution/batches/{name}", user)

    def stop(name: str, user: str = ADMIN) -> dict[str, Any]:
        return req("PUT", f"/execution/batches/{name}/cancel", user)

    batches = [
        batch_row(1, "b1", "running", 2, source="manual", priority=100), batch_row(2, "b2", "queued", 2), batch_row(3, "b3", "completed", 0),
        batch_row(4, "b4", "failed", 1, failed_count=1, last_error="站点\n超时"), batch_row(5, "b5", "skipped", 1, skipped_count=1),
        batch_row(6, "b6", "queued", 1), batch_row(7, "b7", "completed", 1, finished_count=1, updated_at=at(4)),
    ]
    tasks = [
        task_row(1, "b1", "running"), task_row(2, "b1", position=2, phase="waiting_site_budget", available_at=at(60), last_error="站点忙"),
        task_row(3, "b2"), task_row(4, "b2", subscription_id=5, position=0),
        task_row(5, "b4", "failed", subscription_id=1, last_error="站点\n超时", updated_at=at(-200)), task_row(6, "b5", "skipped", subscription_id=2, updated_at=at(500)),
        task_row(7, "b7", "completed", subscription_id=4), task_row(8, "b7", "completed", subscription_id=3),
    ]
    full = api_seed(batches, tasks, [activity(1, 2), activity(5, 3), activity(6, 4), activity(7, 6)])
    many = api_seed([batch_row(i, f"n{i:02}", "completed", 1, finished_count=1) for i in range(1, 61)],
                    [task_row(i, f"n{i:02}", "completed", subscription_id=i % 4 + 1) for i in range(1, 61)])
    return [
        {"name": "list_batches", "seed": full, "requests": [
            listing(), listing(USER), listing(OTHER), listing(limit="1"), listing(USER, limit="1"), listing(limit="0"), listing(limit="-3"),
            listing(limit="abc"), listing(limit=""), listing(limit="2.0"), listing(page="2", count="1"),
        ]},
        {"name": "list_batches_window", "seed": many, "requests": [
            listing(), listing(limit="3"), listing(limit="50"), listing(limit="99"), listing(USER, limit="6"), listing(OTHER)]},
        {"name": "read_batch", "seed": full, "requests": [
            *(one(name, user) for name in ("b1", "b2", "b3", "b4", "b6", "b7", "missing") for user in (ADMIN, USER, OTHER))]},
        {"name": "cancel_batch", "seed": full, "requests": [
            stop("b1", OTHER), stop("missing"), stop("b3"), stop("b4", USER), stop("b1", USER), one("b1", USER), stop("b1", USER),
            stop("b2", USER), stop("b2"), stop("b2"), one("b2"), stop("b5", USER), one("b5"), stop("b6"), stop("b7", ADMIN), listing(),
        ]},
        {"name": "subscription_list_status", "seed": full, "requests": [
            req("GET", "/", ADMIN), req("GET", "/", USER), req("GET", "/", OTHER), req("GET", "/", ADMIN, query={"page": "2", "count": "2"}),
            req("GET", "/list"), req("GET", f"/user/{USER}"), req("GET", "/1")]},
    ]


# ---------------------------------------------------------------------------
# 子进程：公共部分
# ---------------------------------------------------------------------------
def _setup(python_repo: str) -> None:
    """导入运行时，把队列相关模块读取的墙上时钟换成 ``Clock``。"""
    base._setup(python_repo)  # noqa: SLF001
    modules = [importlib.import_module(f"app.{name}") for name in (
        "application.search.session", "application.subscription.execution", "application.subscription.sitebudget",
        "application.subscription.status", "db.adapters.searchsession", "db.adapters.subscriptionsearch", "db.adapters.subscriptionstatus",
        "db.oper.searchsession", "db.oper.subscriptionsearch", "chain.search.scan")]

    class MovingDateTime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return Clock.now.astimezone(tz)

    for module in modules:
        if hasattr(module, "datetime"):
            module.datetime = MovingDateTime


def _tables(engine: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with engine.connect() as conn:
        for table in TABLES:
            cols = [r[0] for r in conn.execute(text(
                "SELECT column_name FROM information_schema.columns WHERE table_name = :t ORDER BY ordinal_position"), {"t": table})]
            rows = conn.execute(text(f"SELECT {', '.join(f'{c}::text' for c in cols)} FROM {table} ORDER BY id")).all()
            out[table] = {"columns": cols, "rows": [list(row) for row in rows]}
    return out


def _reset(engine: Any, statements: list[str]) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in (*TABLES, "subscribe", "subscribeactivity"):
            conn.execute(text(f"TRUNCATE {table} RESTART IDENTITY"))
        for statement in statements:
            conn.execute(text(statement.replace(":", "\\:")))


class Mask:
    """随机标识按在各表中首次出现的次序编号，整个场景共用编号。"""

    def __init__(self) -> None:
        self.order: dict[str, str] = {}

    def __call__(self, value: Any, tables: dict[str, Any]) -> tuple[Any, dict[str, Any]]:
        for table in TABLES:
            for row in tables[table]["rows"]:
                for cell in row:
                    for found in base.HEX.findall(cell or ""):
                        self.order.setdefault(found, f"<hex:{len(self.order) + 1}>")
        return self.walk(value), self.walk(tables)

    def walk(self, item: Any) -> Any:
        if isinstance(item, str):
            return base.HEX.sub(lambda m: self.order.get(m.group(), "<hex>"), item)
        if isinstance(item, dict):
            return {k: self.walk(v) for k, v in item.items()}
        if isinstance(item, (list, tuple)):
            return [self.walk(v) for v in item]
        return item


# ---------------------------------------------------------------------------
# 子进程：规则
# ---------------------------------------------------------------------------
def _restore_checkpoint(document: dict[str, Any]) -> dict[str, Any]:
    """用真实的 ``SearchScan._restore`` 与 ``state`` 读取并重新写出检查点；搜索条件视为没有变化。"""
    from types import SimpleNamespace  # noqa: PLC0415

    from app.application.search.session import encode_search_state  # noqa: PLC0415
    from app.chain.search import scan as module  # noqa: PLC0415

    payload = encode_search_state(document)
    data = json.loads(payload)
    clock = SimpleNamespace(time=lambda: document["saved_at"])
    module.time = clock
    module.search_targets = lambda _plan: set(document["collection"]["targets"])
    scan = module.SearchScan.__new__(module.SearchScan)
    scan.plan = None
    scan._contract, scan._media_identity = data["contract"], data["media_identity"]  # noqa: SLF001
    scan._contract_signature = lambda **_: ""  # noqa: SLF001
    scan.sources = SimpleNamespace(queries={}, keywords=None, keyword_index=0)
    scan._restore(data)  # noqa: SLF001
    assert not scan.restart
    clock.time = lambda: 1796889600.75
    return {"payload": payload, "saved_at": 1796889600.75, "encoded": encode_search_state(scan.state())}


def child_rules(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from app.application.search.session import public_resource_url, torrent_snapshot  # noqa: PLC0415
    from app.application.subscription import execution, sitebudget  # noqa: PLC0415
    from app.application.subscription.status import SubscriptionExecutionStatusService as Service  # noqa: PLC0415
    from app.db.adapters import subscriptionstatus as adapter  # noqa: PLC0415
    from app.domain.context import TorrentInfo  # noqa: PLC0415
    from app.schemas.subscribe import SubscriptionBatchStatus, SubscriptionExecutionStatus  # noqa: PLC0415

    budget = sitebudget.SubscriptionSiteBudget.__new__(sitebudget.SubscriptionSiteBudget)
    delays = [{"outcome": o, "failures": f, "seconds": budget._next_delay(o, f)} for o in OUTCOMES for f in range(-1, 8)]  # noqa: SLF001

    def deferred(error: Any) -> dict[str, Any]:
        return {"retry_at": error.retry_at, "site_ids": list(error.site_ids), "wait_reason": error.wait_reason, "message": str(error)}

    deferrals = []
    for case in DEFERRALS:
        items = tuple(sitebudget.SubscriptionSiteBudgetDeferral(**item) for item in case["deferrals"])
        context = None if case["started"] is None else SimpleNamespace(
            download_started=case["started"], incremental_search=case["incremental"])
        try:
            execution.raise_subscription_site_budget_deferral(items, context)
            result = None
        except sitebudget.SubscriptionSearchDeferred as error:
            result = deferred(error)
        deferrals.append({**case, "result": result})
    failures = []
    for case in FAILURES:
        try:
            execution.raise_subscription_site_budget_failures(tuple(case))
            result = None
        except execution.SubscriptionSiteSearchFailed as error:
            result = str(error)
        failures.append({"failures": case, "result": result})
    messages = [{**case, "result": str(sitebudget.SubscriptionSearchDeferred(retry_at="", site_ids=(), **case))} for case in MESSAGES]

    now = [0.0]
    admission, leases, steps = execution.SubscriptionExecutionAdmission(clock=lambda: now[0]), {}, []
    for step in ADMISSION:
        kind, *args = step
        if kind == "advance":
            now[0] += args[0]
            result = None
        elif kind == "acquire":
            name, subscription_id, operation, ttl = args
            leases[name] = admission.try_acquire(subscription_id=subscription_id, operation=operation, ttl_seconds=ttl)
            result = None if leases[name] is None else leases[name].expires_at
        else:
            result = getattr(admission, "release" if kind == "release" else "is_expired")(leases[args[0]])
        steps.append({"step": step, "result": result})

    def torrent(values: dict[str, Any]) -> Any:
        item = TorrentInfo()
        item.from_dict(dict(values))
        return item

    def snapshot(row: dict[str, Any], related: dict[str, Any] | None = None) -> Any:
        activity_ = None if related is None else SimpleNamespace(**base._sorted(related))  # noqa: SLF001
        return adapter._task(SimpleNamespace(**row), activity_)  # noqa: SLF001

    status = [{**case, "result": SubscriptionExecutionStatus.model_validate(Service._from_task(snapshot(case["task"]))).model_dump()}  # noqa: SLF001
              for case in status_cases()]
    batches = [{**case, "result": SubscriptionBatchStatus.model_validate(Service._from_batch(  # noqa: SLF001
        adapter._batch(SimpleNamespace(**case["batch"])),  # noqa: SLF001
        [snapshot(item["task"], item["activity"]) for item in case["tasks"]])).model_dump()} for case in batch_cases()]
    for case in batches:  # 写出时键会排序，原因的先后另记一份
        case["reason_order"] = list(case["result"]["rejection_reasons"])
    return {
        "delays": delays, "deferrals": deferrals, "failures": failures, "messages": messages, "admission": steps,
        "urls": [{"url": url, "result": public_resource_url(url)} for url in URLS],
        "torrents": [{"torrent": values, "result": torrent_snapshot(torrent(values))} for values in TORRENTS],
        "checkpoints": [_restore_checkpoint(document) for document in checkpoints()],
        "task_status": status, "batch_status": batches,
    }


# ---------------------------------------------------------------------------
# 子进程：仓储
# ---------------------------------------------------------------------------
TASK_FIELDS = ("task_id", "batch_id", "subscription_id", "source", "priority", "position", "state", "phase", "attempt_count",
               "cancel_requested", "lease_token", "created_at", "updated_at", "available_at", "started_at", "finished_at", "last_error",
               "current_site_id", "pending_site_ids")


class Budgets:
    """一个场景内的站点预算与统计。"""

    def __init__(self) -> None:
        self.items: dict[str, Any] = {}
        self.metrics: dict[str, Any] = {}
        self.stops: dict[str, Any] = {}


def _resolve(value: Any, saved: dict[str, Any]) -> Any:
    """``$名称.字段`` 取之前某步的结果。"""
    if isinstance(value, str) and value.startswith("$"):
        name, *path = value[1:].split(".")
        found = saved[name]
        for part in path:
            found = found[part]
        return found
    return value


def _run_step(rt: Any, repository: Any, budgets: Budgets, name: str, args: dict[str, Any]) -> Any:  # noqa: C901, PLR0911, PLR0912
    from types import SimpleNamespace  # noqa: PLC0415

    from sqlalchemy import text  # noqa: PLC0415

    from app.application.search.session import SearchSessionSnapshot  # noqa: PLC0415
    from app.application.site.observation import SiteSearchObservation  # noqa: PLC0415
    from app.application.subscription import execution, sitebudget  # noqa: PLC0415

    held_ = {"task_id": args.get("task_id"), "lease_token": args.get("lease")}
    if name == "advance":
        Clock.advance(args["seconds"])
        return None
    if name == "sql":
        with rt.engine.begin() as conn:
            conn.execute(text(args["statement"].replace(":", "\\:")))
        return None
    if name == "enqueue":
        extra = {}
        if "available_at" in args:
            extra["available_at_by_subscription"] = {int(k): v for k, v in args["available_at"].items()}
        result = repository.enqueue(subscription_ids=tuple(args["ids"]), source=args["source"], priority=args["priority"],
                                    refresh_pending=args.get("refresh", False), **extra)
        return {"batch": asdict(result.batch), "created_count": result.created_count, "coalesced_count": result.coalesced_count,
                "active_batch_ids": list(result.active_batch_ids)}
    if name == "claim":
        task = repository.claim_next(owner=args["owner"], lease_seconds=args["lease"])
        return None if task is None else {key: getattr(task, key) for key in TASK_FIELDS}
    if name == "phase":
        return repository.update_task_phase(**held_, phase=args["phase"], current_site_id=args.get("site_id"))
    if name == "finish":
        return repository.finish_task(**held_, state=args["state"], error=args.get("error"))
    if name == "release":
        return repository.release_task(**held_, cancelled=args.get("cancelled", False))
    if name == "defer":
        pending = args.get("pending")
        return repository.defer_task(**held_, available_at=args["available_at"], message=args.get("message"),
                                     pending_site_ids=None if pending is None else tuple(pending),
                                     **({"phase": args["phase"]} if "phase" in args else {}))
    if name == "defer_sites":
        records: list[Any] = []
        execution.handle_subscription_search_deferred(
            repository, args["task_id"], args["lease"], sitebudget.SubscriptionSearchDeferred(
                retry_at=args["retry_at"], site_ids=tuple(args["sites"]), wait_reason=args["reason"], message=args.get("message")),
            lambda *items: records.append(items))
        return bool(records)
    if name == "cancelled":
        return repository.is_cancel_requested(args["task_id"])
    if name == "cancel":
        return repository.request_cancel(args["batch_id"])
    if name == "batch":
        batch = repository.get_batch(args["batch_id"])
        return None if batch is None else asdict(batch)
    if name.startswith("session_"):
        sessions = repository.sessions
        found = SearchSessionSnapshot(**args["snapshot"]) if "snapshot" in args else None
        lease = args.get("lease")
        if name == "session_get":
            result = sessions.get(task_id=args["task_id"])
        elif name == "session_create":
            result = sessions.create(task_id=args["task_id"], payload=args["payload"], task_lease=lease)
        elif name == "session_save":
            result = sessions.save(snapshot=found, payload=args["payload"], task_lease=lease)
        else:
            result = sessions.delete(snapshot=found, task_lease=lease)
        return None if result is None else asdict(result)
    if name == "claim_site":
        return asdict(repository.claim_site(site_id=args["site_id"], owner=args["owner"], lease_seconds=args["lease"],
                                            minimum_interval=args["interval"]))
    if name == "finish_site":
        return repository.finish_site(site_id=args["site_id"], lease_token=args["lease"], outcome=args["outcome"],
                                      next_allowed_at=args["next"], error=args["error"])
    if name == "budget":
        stop = budgets.stops[args["name"]] = SimpleNamespace(is_system_stopped=False)
        task_id, lease_token, pending = args["task_id"], args["lease"], args["pending"]
        budgets.items[args["name"]] = sitebudget.SubscriptionSiteBudget(
            repository=repository, owner=f"{args['owner']}:{task_id}", cancelled=lambda: repository.is_cancel_requested(task_id),
            stop_state=stop, phase_changed=lambda phase, site_id=None: repository.update_task_phase(
                task_id=task_id, lease_token=lease_token, phase=phase, current_site_id=site_id),
            metrics=budgets.metrics.setdefault(args["metrics"], sitebudget.SubscriptionSiteBudgetMetrics()),
            pending_site_ids=None if pending is None else tuple(pending))
        found = budgets.items[args["name"]].pending_site_ids
        return None if found is None else list(found)
    if name == "stop":
        budgets.stops[args["budget"]].is_system_stopped = True
        return None
    if name == "metrics":
        return asdict(budgets.metrics[args["metrics"]].snapshot())
    budget = budgets.items[args["budget"]]
    if name == "acquire":
        try:
            claim_ = budget.acquire(args["site_id"], minimum_interval=args["interval"])
        except sitebudget.SubscriptionSiteBudgetUnavailable as error:
            return {"unavailable": {key: getattr(error, key) for key in ("site_id", "retry_at", "wait_reason", "consecutive_failures",
                                                                        "last_error")}, "message": str(error)}
        except sitebudget.SubscriptionSearchCancelled:
            return {"cancelled": True}
        return {key: getattr(claim_, key) for key in ("site_id", "retry_at", "consecutive_failures", "lease_token")}
    if name == "budget_finish":
        return budget.finish(sitebudget.SiteBudgetClaim(acquired=True, **args["claim"]),
                             SiteSearchObservation(attempted=args["attempted"], outcome=args["outcome"], error=args["error"]),
                             deferral_seconds=args["deferral"])
    if name == "record_request":
        budget.record_request(args["site_id"], args["candidates"])
    elif name == "record_success":
        budget.record_success(args["site_id"])
    elif name == "release_failure":
        budget.record_release_failure()
    else:
        assert name == "has_success", name
        return budget.has_successful_site()
    return None


def child_repository(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository  # noqa: PLC0415

    rt = base.Runtime(payload_["db_url"])
    repository = TransactionalSubscriptionSearchRepository(rt.factory)
    scenarios = []
    for scenario in (*queue_scenarios(), *session_scenarios(), *site_scenarios(), *budget_scenarios()):
        Clock.reset()
        _reset(rt.engine, [])
        budgets, mask, saved, steps = Budgets(), Mask(), {}, []
        previous = _tables(rt.engine)
        for raw in scenario["steps"]:
            args = {key: _resolve(value, saved) for key, value in raw["args"].items() if key != "save"}
            try:
                result = _run_step(rt, repository, budgets, raw["op"], args)
            except Exception as err:  # noqa: BLE001
                result = base._error(err)  # noqa: SLF001
            if "save" in raw["args"]:
                saved[raw["args"]["save"]] = result
            current = _tables(rt.engine)
            shown, tables = mask(result, current)
            steps.append({**raw, "result": shown,
                          "changed": {t: tables[t]["rows"] for t in TABLES if current[t] != previous[t]}})
            previous = current
        scenarios.append({"name": scenario["name"], "steps": steps})
    columns = {table: value["columns"] for table, value in _tables(rt.engine).items()}
    rt.close()
    return {"start": START, "columns": columns, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 子进程：接口
# ---------------------------------------------------------------------------
def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import subscription as deps  # noqa: PLC0415
    from app.api.endpoints import subexecution, subscribe  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.subscription.status import SubscriptionExecutionStatusService  # noqa: PLC0415
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository  # noqa: PLC0415
    from app.db.adapters.subscriptionstatus import SessionSubscriptionExecutionStatusRepository  # noqa: PLC0415

    rt = base.Runtime(payload_["db_url"])
    queue = TransactionalSubscriptionSearchRepository(rt.factory)

    async def request_cancel(batch_id: str) -> bool:
        return queue.request_cancel(batch_id)

    def per_request(factory: Any) -> Any:
        async def dependency():  # type: ignore[no-untyped-def]  # noqa: ANN202
            async with rt.afactory() as session:
                yield factory(session)
        return dependency

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(subscribe.router, prefix="/api/v1/subscribe")
    app.include_router(subexecution.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user: principal, auth_deps.get_current_active_user_async: principal,
        access.verify_apitoken: lambda: "contract", deps.get_subscription_query_service: per_request(rt.queries),
        deps.get_subscription_execution_status_service: per_request(lambda session: SubscriptionExecutionStatusService(
            SessionSubscriptionExecutionStatusRepository(session), request_cancel))})
    client = TestClient(app, raise_server_exceptions=False)

    headers_of_interest = ("x-total-count", "x-result-count", "x-page", "x-page-size")
    scenarios = []
    for scenario in api_scenarios():
        Clock.reset()
        _reset(rt.engine, scenario["seed"])
        exchanges = []
        for request in scenario["requests"]:
            response = client.request(request["method"], "/api/v1" + request["path"], params=request.get("query"),
                                      headers={"x-contract-user": request["user"]})
            exchanges.append({"request": request, "response": {
                "status": response.status_code,
                "headers": {h: response.headers[h] for h in headers_of_interest if h in response.headers}, "json": response.json()}})
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "exchanges": exchanges, "tables": _tables(rt.engine)})
    rt.close()
    return {"start": START, "principals": base.PRINCIPALS, "scenarios": scenarios}


CHILDREN = {"rules": child_rules, "repository": child_repository, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t75")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, "fixed_utc": START, **extra})  # noqa: SLF001

    def run(mode: str) -> Any:
        return site._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))

    rules = transfer._run_child("rules", python_repo)  # noqa: SLF001
    cases = sum(len(section) for section in rules.values())
    transfer._write(output / "rules.json", {"meta": meta({"cases": cases}), **rules})  # noqa: SLF001
    repository = run("repository")
    steps = sum(len(s["steps"]) for s in repository["scenarios"])
    transfer._write(output / "repository.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(repository["scenarios"]), "steps": steps,
        "normalization": {"hex": "随机标识按在场景内各表中首次出现的次序写成 <hex:n>",
                          "changed": "只列出本步有变化的表，值为全部行，列名见 columns"}}), **repository})
    api = run("api")
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({"scenarios": len(api["scenarios"]), "exchanges": exchanges}), **api})  # noqa: SLF001
    print(f"rules {cases} 条，repository {len(repository['scenarios'])} 个场景 {steps} 步，api {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
