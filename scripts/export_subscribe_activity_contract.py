#!/usr/bin/env python3
"""
从 Python 版导出订阅活动、治理日志文案与单订阅日志接口契约（工单 #78）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_activity_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_activity \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``rules.json``：活动收口、批次进度与两类轮次汇总的文案、``datetime`` 查询参数的宽松解析。
- ``repository.json``：在真实库上逐步执行队列操作与活动轮次，记录结果和 ``subscribeactivity`` 的变化。
  队列场景沿用 ``export_subscribe_execution_contract.py``，这里先建好订阅；轮次内每个动作后的计数也逐一记录。
- ``api.json``：四个接口。普通请求逐个记录响应；日志实时流直接驱动端点的响应体，按轮询分段记录。

结构取自 ``contracts/schema/baseline.sql``，场景间清空相关表并重置主键。
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib
import importlib.util
import json
import os
import sys
import tempfile
from dataclasses import asdict
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_activity_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


execution = _load("export_subscribe_execution_contract")
base, site, transfer = execution.base, execution.site, execution.transfer
Clock, op, at = execution.Clock, execution.op, execution.at
enqueue, claim, finish, held = execution.enqueue, execution.claim, execution.finish, execution.held
defer, advance, sql, cancel = execution.defer, execution.advance, execution.sql, execution.cancel
ADMIN, USER, OTHER = base.ADMIN, base.USER, base.OTHER

#: 比较的表
ACTIVITY = "subscribeactivity"


def dumps(value: Any) -> str:
    """保留键顺序的文本；写契约文件时键会排序，顺序有意义的内容都以文本保存。"""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


# ---------------------------------------------------------------------------
# 样例：规则
# ---------------------------------------------------------------------------
EVENT = {"activity_key": "k", "event_id": "e", "kind": "search", "source": "manual", "status": "waiting", "started_at": "s"}
DETAILS = [
    {}, {"phase": "queued", "reason": "旧原因", "retry_at": "r"}, {"retry_at": "r", "rules": {"include": "x"}, "sites": [1]},
]
SETTLED = [
    {"event": {**EVENT, "status": status, "details": details}, "state": state, "finished_at": finished}
    for status in ("running", "waiting", "completed", "failed", "cancelled", "empty")
    for state in ("completed", "failed", "cancelled", "skipped", "queued", "running")
    for details, finished in ((DETAILS[0], None), (DETAILS[1], "f"), (DETAILS[2], ""))
]


def _batch(state: str, *counts: int) -> dict[str, Any]:
    names = ("finished_count", "failed_count", "cancelled_count", "skipped_count")
    return {"state": state, **dict(zip(names, counts or (0, 0, 0, 0), strict=True))}


BATCHES = [None, *(_batch(state, *counts) for state in (*execution.STATES, "cancelling", "bogus")
                   for counts in ((), (4, 3, 2, 1)))]
INLINE = [(0, 0), (3, 3), (3, 2), (3, 4)]
OUTCOMES = ("completed", "skipped", "failed", "cancelled", "requeued")
MATCHES = [
    {"total": 0, "sites": [], "records": []}, {"total": 3, "sites": [2, 0, 5], "records": [["completed", None]]},
    {"total": 2, "sites": [1], "records": [["completed", None], ["skipped", "admission_conflict"]]},
    {"total": 5, "sites": [1, 1], "records": [["completed", None], ["skipped", None], ["failed", "ttl_timeout"], ["cancelled", "cancelled"],
                                              [None, "other"]], "release_failures": 2},
    {"total": 1, "sites": [9], "records": [["completed", "ttl_timeout"]], "release_failures": 1},
]
SEARCHES = [
    {"source": source, "requested": 2, "records": []}
    for source in ("manual", "targeted", "new", "fallback", "resume", "inline", "bogus")
] + [
    {"source": "manual", "requested": 3, "coalesced": 2, "records": [[outcome, None]]} for outcome in OUTCOMES
] + [
    {"source": "manual", "requested": 9, "records": [[outcome, reason] for outcome in OUTCOMES for reason in ("admission_conflict", "ttl_timeout")]},
    {"source": "resume", "requested": 1, "records": [], "consumer_conflicts": 1},
    {"source": "resume", "requested": 1, "records": [["failed", None]], "stopped": True},
    {"source": "resume", "requested": 1, "records": [["completed", None]], "round_failed": True, "batch": _batch("completed")},
    {"source": "manual", "requested": 1, "records": [["completed", None]], "release_failures": 2,
     "sites": [[3, 10], [4, 0], [3, 7]], "budget_release_failures": 1},
    *({"source": "manual", "requested": 1, "records": [["failed", None]], "batch": _batch(state)}
      for state in (*execution.STATES, "cancelling", "bogus")),
]
DATETIMES = [
    "", "x", "2026", "2026-12-01", "2026-12-01 ", "2026-13-01", "2026-00-01", "2026-02-29", "2024-02-29", "2026-12-32", "2026-12-00",
    "2026/12/01", "2026-12/01", "202a-12-01", "2026-1a-01", "2026-12-0a", "0000-01-01", "0001-01-01", "9999-12-31", "2026-12-01T",
    "2026-12-01T08", "2026-12-01T08:00", "2026-12-01T08:00Z", "2026-12-01t08:00z", "2026-12-01_08:00:00", "2026-12-01 08:00:00",
    "2026-12-01x08:00:00", "2026-12-01T08:00:00+08:00", "2026-12-01T08:00:00 08:00", "2026-12-01T08:00:00+0800", "2026-12-01T08:00:00+08",
    "2026-12-01T08:00:00-08:00", "2026-12-01T08:00:00\u221208:00", "2026-12-01T08:00:00+24:00", "2026-12-01T08:00:00+23:59",
    "2026-12-01T08:00:00-23:59", "2026-12-01T08:00:00+08:60", "2026-12-01T24:00:00", "2026-12-01T08:60", "2026-12-01T08:00:60",
    "2026-12-01T08:00:00.", "2026-12-01T08:00:00.5", "2026-12-01T08:00:00,5Z", "2026-12-01T08:00:00.1234567",
    "2026-12-01T08:00:00.1239999Z", "2026-12-01T08:00:00.123456789012Z", "2026-12-01T08:00:00ZZ", "2026-12-01T08:00:00Zx",
    "2026-12-01T8:00:00", "2026-12-01T080000", "20261201T080000Z", "20261201", "0", "-1", "+1", "1700000000", "1700000000.5",
    "1700000000.123456", "1700000000.1234567", "1700000000123", "1700000000123.5", "20000000000", "20000000001", "-20000000000",
    "-20000000001", "1e9", "1.5e9", " 1700000000", "1700000000 ", "NaN", "inf", "Infinity", "-inf", "1_700_000_000", "99999999999999",
    "253402300799", "253402300800", "253402300799999", "253402300800000", "99999999999999999", "9223372036854775807",
    "9223372036854775808", "99999999999999999999999", "-62135596800000", "-62135596800001", "-62167219200000", "-62167219200001",
    "-99999999999999999", "1.", "-.5", ".5", "--5", "+-5", "-0", "1700000000.", "0x10", "2026-12-01T08:00:00+08:00\n", "\uff12026-12-01",
    "2026-12-01T00:00:00+08:00Z", "today", "null", "None", "true",
]


# ---------------------------------------------------------------------------
# 样例：活动轮次
# ---------------------------------------------------------------------------
SUBSCRIBES = [
    base.subscribe(1, "剧甲", base.TV, "themoviedb", "101", USER, include="2160p", exclude="", quality="WEB-DL", resolution="4K",
                   effect="HDR", filter_groups=["组一", "组二"], custom_words="甲 => 乙", start_episode=3, keyword="甲"),
    base.subscribe(2, "影乙", base.MOVIE, "themoviedb", "102", USER, best_version=1, best_version_full=1, sites=None),
    *(base.subscribe(i, f"剧{i}", base.TV, "themoviedb", str(100 + i), USER) for i in (3, 4, 5, 6)),
    base.subscribe(7, "无归属键", base.TV, "themoviedb", "107", USER, activity_key=None),
    base.subscribe(8, "空归属键", base.TV, "themoviedb", "108", USER, activity_key=""),
]


def res(title: Any, decision: str, reason: str | None = None, site_id: int | None = 1, **extra: Any) -> dict[str, Any]:
    return {"do": "resource", "title": title, "decision": decision, "reason": reason, "site": site_id, "site_name": f"站点{site_id}", **extra}


def visit(site_id: int, candidates: int = 0, status: str = "completed", **extra: Any) -> dict[str, Any]:
    return {"do": "site", "site": site_id, "candidates": candidates, "status": status, **extra}


def plan(*site_ids: int) -> dict[str, Any]:
    return {"do": "plan", "sites": list(site_ids)}


def many(start: int, count: int, decision: str, reason: str | None = None) -> dict[str, Any]:
    """连续记录多条资源，标题为 ``资源<序号>``。"""
    return {"do": "many", "start": start, "count": count, "decision": decision, "reason": reason}


def discover(candidates: int) -> dict[str, Any]:
    return {"do": "discover", "candidates": candidates}


def detail(name: str, value: Any) -> dict[str, Any]:
    return {"do": "detail", "name": name, "value": value}


def round_(subscription_id: int, actions: list[dict[str, Any]], end: Any = None, run_id: str | None = "run", kind: str = "search",
           source: str = "manual") -> dict[str, Any]:
    """一轮活动；``end`` 为空正常结束，否则以推迟、取消或错误结束。"""
    return op("round", subscription_id=subscription_id, kind=kind, source=source, run_id=run_id, actions=actions, end=end)


def deferred(seconds: int, *site_ids: int) -> dict[str, Any]:
    return {"retry_at": at(seconds), "site_ids": list(site_ids)}


INITIAL = {"submission_type": "initial", "episodes": [1, 2]}
UPGRADE = {"submission_type": "upgrade", "best_version_full": True}


def returned(task: str = "t", **args: Any) -> dict[str, Any]:
    """搜索正常返回后的收口。"""
    flags = {"started": False, "incremental": False, "scan_finished": False, "expired": False, "stopped": False, "cancel": False,
             "message": None}
    return held("returned", task, **{**flags, **args})


def round_scenarios() -> list[dict[str, Any]]:
    rejected = [res("甲", "rejected", "分辨率不符"), res("乙", "rejected", "分辨率不符"), res("丙", "rejected", "包含排除词"),
                res("丁", "rejected"), res("戊", "rejected", ""), res("己", "rejected", "做种不足")]
    scenarios = [
        ("empty_round", [round_(1, []), round_(2, [], run_id="run2", kind="refresh", source="rss")]),
        ("without_activity_key", [round_(7, [visit(1, 2)]), round_(8, [visit(1, 2)], run_id=None)]),
        ("generated_run_id", [round_(1, [], run_id=None), round_(1, [], run_id="")]),
        ("rejected_only", [round_(1, [plan(1, 2), visit(1, 6, name="站点甲"), *rejected, visit(2, 0)])]),
        ("rejection_then_qualified", [round_(1, [
            visit(1, 3), *rejected[:2], res("甲", "rejected", "分辨率不符"), res("甲", "rejected", "体积过大"), res("甲", "qualified"),
            res("甲", "rejected", "事后拒绝"), res("乙", "related"), res("乙", "qualified"), res("庚", "related"), res("庚", "related")])]),
        ("submitted_kinds", [round_(1, [
            visit(1, 5), res("甲", "qualified"), res("甲", "submitted", "忽略的原因", download=INITIAL), res("甲", "submitted"),
            res("乙", "submitted", download=UPGRADE), res("丙", "submitted", download={"submission_type": "upgrade", "best_version_full": False}),
            res("丁", "submitted", download={"submission_type": "bogus"}), res("戊", "submitted"), res("甲", "failed", "迟到的失败"),
            res("甲", "rejected", "迟到的拒绝"), res("己", "qualified", download=INITIAL)])]),
        ("download_failures", [
            round_(1, [visit(1, 2), res("甲", "qualified"), res("甲", "failed", "下载器拒绝"), res("乙", "failed"), res("乙", "rejected", "无关")]),
            round_(1, [res("甲", "submitted", download=INITIAL)], run_id="run2"),
            round_(1, [res("甲", "failed", "超时"), res("甲", "submitted", download=INITIAL)], run_id="run3")]),
        ("sites", [
            round_(1, [plan(3, 1, 2), visit(1, 4, name="站点甲"), visit(2, 0, "failed", name="站点乙"), visit(3, 0, "waiting"), visit(1, 6),
                       visit(1, 1, "received"), visit(4, 2, "error"), visit(3, 0, "deferred"), discover(7), visit(5, 0, "waiting", attempted=True),
                       visit(6, 0, "timeout", attempted=False)]),
            round_(1, [visit(1, 0, "failed"), visit(2, 0, "error")], run_id="run2"),
            round_(1, [visit(1, 0, "failed"), visit(2, 3), res("甲", "rejected", "分辨率不符")], run_id="run3"),
            round_(1, [visit(1, 0, "failed"), res("甲", "submitted")], run_id="run4"),
            round_(1, [visit(1, 0, "failed"), detail("reason", "自定原因")], run_id="run5")]),
        ("explicit_status", [
            round_(1, [visit(1, 3), {"do": "status", "value": "waiting"}, detail("reason", "等待订阅执行权"), detail("retry_at", at(30))]),
            round_(1, [visit(2, 3)]),
            round_(1, [{"do": "status", "value": "cancelled"}, {"do": "started_at", "value": at(-600)}], run_id="run2")]),
        ("ends", [
            round_(1, [visit(1, 3), res("甲", "qualified")], end=deferred(60, 3, 2), run_id="a"), round_(1, [visit(1, 3)], end="cancelled", run_id="b"),
            round_(1, [visit(1, 3), detail("reason", "先前原因")], end="error", run_id="c"), round_(1, [], end=deferred(0), run_id="d")]),
        ("titles_and_sites", [round_(1, [
            res("长" * 600, "related"), res("长" * 501, "related"), res(None, "related"), res("", "related"), res("同名", "related", site_id=None),
            res("同名", "related", site_id=2), res("同名", "rejected", site_id=2, site_name=None), res("emoji 😀 \"引号\"\n换行", "qualified")])]),
        ("detail_limit", [round_(1, [
            many(0, 60, "related"), many(60, 60, "rejected", "分辨率不符"), many(130, 3, "qualified"), many(10, 2, "submitted"), many(200, 110, "submitted"),
            many(400, 1, "rejected", "包含排除词"), many(500, 1, "failed", "超时")])]),
        ("resume_after_deferral", [
            round_(1, [plan(1, 2, 3), visit(1, 4, name="站点甲"), visit(2, 0, "waiting"), *rejected[:3], res("庚", "qualified")], end=deferred(60, 2)),
            advance(60), sql("UPDATE subscribe SET include = '1080p' WHERE id = 1"),
            round_(1, [plan(2), visit(1, 2), visit(2, 5, name="站点乙"), res("甲", "rejected", "分辨率不符"), res("乙", "qualified"),
                       res("庚", "submitted", download=INITIAL), res("辛", "failed", "超时")], end=deferred(120, 3)),
            advance(60), round_(1, [visit(3, 1), res("辛", "submitted", download=UPGRADE)]), round_(1, [])]),
        ("resume_ignores_other_owner", [round_(1, [visit(1, 4)], end=deferred(60, 2)), round_(3, [visit(1, 1)]), round_(1, [])]),
        ("resume_old_records", [
            round_(1, []),
            sql("UPDATE subscribeactivity SET counts = '{\"rejected\": 9, \"custom\": 4}', tracking = '{\"rejected\": [\"k1:原因:含冒号\", \"k2\", "
                "\"\", \"k3:\", \":x\"], \"planned_sites\": [\"4\", \"9\"]}', details = '{\"phase\": \"other\", \"reason\": \"旧\", "
                "\"pending_site_ids\": [1], \"rules\": {\"include\": \"旧条件\"}, \"resources\": [{\"resource_id\": \"k9\", \"decision\": \"rejected\"}, "
                "\"坏\", {\"resource_id\": \"k8\", \"decision\": \"submitted\", \"title\": \"旧\"}], \"sites\": [{\"id\": 4, \"name\": \"旧站\", "
                "\"candidates\": 2, \"status\": \"completed\"}, {\"id\": 5, \"name\": \"等待\", \"candidates\": 0, \"status\": \"waiting\"}], "
                "\"attempts\": [{\"status\": \"旧\"}, 3]}'"),
            round_(1, [visit(4, 1), visit(5, 1), res("甲", "rejected", "分辨率不符")])]),
        ("attempts_are_bounded", [
            round_(1, []),
            sql("UPDATE subscribeactivity SET details = regexp_replace(details::text, '\"attempts\": .*$', '\"attempts\": [' || (SELECT "
                "string_agg('{\"n\": ' || n || '}', ', ' ORDER BY n) FROM generate_series(1, 105) n) || ']}')::json"),
            round_(1, [])]),
    ]
    return [{"name": name, "steps": steps} for name, steps in scenarios]


def settle_scenarios() -> list[dict[str, Any]]:
    def work(*actions: dict[str, Any], end: Any = None, task: str = "t") -> dict[str, Any]:
        return round_(1, list(actions), end=end, run_id=f"${task}.task_id")

    flags = [{}, {"started": True}, {"started": True, "incremental": True}, {"started": True, "incremental": True, "scan_finished": True}]
    causes = [{}, {"expired": True}, {"stopped": True}, {"cancel": True}, {"expired": True, "stopped": True},
              {"expired": True, "cancel": True}, {"stopped": True, "cancel": True}]
    scenarios = [
        ("full_cycle", [enqueue([1], "manual", 100), advance(2), claim(), advance(1), work(visit(1, 3), res("甲", "submitted", download=INITIAL)),
                        advance(1), finish()]),
        ("deferred_cycle", [enqueue([1], "manual", 100), claim(), work(visit(1, 0, "waiting"), end=deferred(60, 1)), defer(pending=[1], message="等站点"),
                            enqueue([1], "targeted", 90, "b"), advance(60), claim("u"), work(visit(1, 2), task="u"), finish("u")]),
        ("cancel_while_queued", [enqueue([1, 2, 3], "manual", 100), claim(), work(end=deferred(60, 1)), cancel(), finish("t", "cancelled"),
                                 enqueue([1], "manual", 100, "b")]),
        ("cancel_while_deferred", [enqueue([1]), claim(), work(end=deferred(60, 1)), defer(pending=[1]), advance(5), cancel()]),
        ("skip_before_start", [enqueue([1, 2]), claim(), finish("t", "skipped", "已暂停"), claim("u"), finish("u", "failed", "错误")]),
        ("release_keeps_waiting", [enqueue([1, 2]), claim(), held("release"), claim("u"), held("release", "u", cancelled=True)]),
        ("reschedule_pending", [
            enqueue([1], "new", 50, available_at={"1": at(300)}), advance(1), enqueue([1], "manual", 100, "b"), advance(1),
            enqueue([1], "automatic", 10, "c")]),
        ("reschedule_changed_owner", [
            enqueue([1, 2], "new", 50, available_at={"1": at(300), "2": at(300)}), sql("UPDATE subscribe SET activity_key = 'key-new' WHERE id = 1"),
            sql("DELETE FROM subscribe WHERE id = 2"), enqueue([1, 2], "manual", 100, "b")]),
        ("without_key_or_subscription", [enqueue([7, 8, 9, 1]), claim(), claim("u"), finish(), finish("u")]),
        ("stale_lease_writes_nothing", [enqueue([1]), claim("t", "w1", 60), advance(61), claim("u", "w2", 60), finish("t", "failed"),
                                        held("release", "t", cancelled=True), finish("u")]),
        *((f"returned_{index}_{number}", [enqueue([1], "manual", 100), claim(), advance(1), returned(**{**flag, **cause, "message": "说明"})])
          for index, cause in enumerate(causes) for number, flag in enumerate(flags)),
        ("returned_without_message", [enqueue([1]), claim(), returned()]),
    ]
    return [{"name": name, "steps": steps} for name, steps in scenarios]


# ---------------------------------------------------------------------------
# 样例：接口
# ---------------------------------------------------------------------------
def put(path: str, content: str, mtime: int = 1_796_889_600) -> dict[str, Any]:
    """在日志目录写入文件。"""
    return {"file": "write", "path": path, "content": content, "mtime": mtime}


def append(path: str, content: str) -> dict[str, Any]:
    return {"file": "append", "path": path, "content": content}


def rename(path: str, target: str) -> dict[str, Any]:
    return {"file": "rename", "path": path, "target": target}


def link(path: str, target: str) -> dict[str, Any]:
    return {"file": "symlink", "path": path, "target": target}


LOG_LINE = "【INFO】{} - search.py - [manual run-1] {}\n"


def lines(count: int, start: int = 0) -> str:
    return "".join(LOG_LINE.format("2026-12-10 08:00:00", f"第 {i} 行") for i in range(start, start + count))


ACTIVITY_SEED = [
    base.activity(i, "key-1", kind, f"2026-12-{day:02}T01:00:00.{ms:03}+00:00", status=status,
                  finished_at=None if status == "running" else f"2026-12-{day:02}T02:00:00.000+00:00",
                  counts={"sites": i, "submitted": 0},
                  details={"reason": f"原因{i}", "phase": "queued", "retry_at": at(i), "changes": [{"field": "state", "before": "R", "after": "S"}],
                           "resources": [{"title": "资源", "decision": "submitted"}], "rules": {"include": None}},
                  tracking={"related": ["内部标识"]})
    for i, (kind, day, ms, status) in enumerate([
        ("created", 1, 0, "completed"), ("search", 5, 500, "running"), ("search", 5, 500, "empty"), ("updated", 5, 501, "completed"),
        ("refresh", 9, 0, "failed"), ("search", 9, 0, "waiting"), ("status", 10, 0, "completed")], 1)
] + [base.activity(8, "key-3", "search"), base.activity(9, "key-4", "search", details={}, counts={}),
     base.activity(10, "hist-1", "completed"), base.activity(11, "hist-2", "completed")]


def api_seed() -> list[str]:
    subscribes = [base.subscribe(i, f"剧{i}", base.TV, "themoviedb", str(100 + i), owner, **extra)
                  for i, owner, extra in ((1, USER, {}), (2, USER, {}), (3, OTHER, {}), (4, ADMIN, {}), (5, None, {}), (6, USER, {"activity_key": None}))]
    histories = [base.history(1, "完成剧", base.TV, "themoviedb", "100", USER, "2026-11-01 10:00:00"),
                 base.history(2, "完成影", base.MOVIE, "themoviedb", "50", ADMIN, "2026-11-02 10:00:00")]
    return (site._rows_sql("subscribe", subscribes) + site._rows_sql("subscribehistory", histories)  # noqa: SLF001
            + site._rows_sql(ACTIVITY, ACTIVITY_SEED))  # noqa: SLF001


def api_scenarios() -> list[dict[str, Any]]:
    def get(path: str, user: str = USER, **query: str) -> dict[str, Any]:
        return base.req("GET", path, user, **({"query": query} if query else {}))

    def acts(sid: Any = 1, user: str = USER, **query: str) -> dict[str, Any]:
        return get(f"/{sid}/activity", user, **query)

    def one(event: str, sid: Any = 1, user: str = USER, **query: str) -> dict[str, Any]:
        return get(f"/{sid}/activity/{event}", user, **query)

    def text(sid: Any = 1, user: str = USER, **query: str) -> dict[str, Any]:
        return get(f"/{sid}/logs", user, **(query or {"length": "-1"}))

    def zipped(sid: Any = 1, user: str = USER, **query: str) -> dict[str, Any]:
        return get(f"/{sid}/logs/download", user, **query)

    since, until = "2026-12-05T01:00:00.500Z", "2026-12-09T01:00:00+00:00"
    users = (ADMIN, USER, OTHER)
    log = "subscriptions/1.log"
    secret = LOG_LINE.format("2026-12-10 08:00:00", "GET https://a.example/dl?id=1&passkey=abc cookie=uid=1")
    return [
        {"name": "activity_list", "steps": [
            *(acts(sid, user) for sid in (1, 2, 3, 4, 5, 6, 99) for user in users),
            *(acts(sid, user, history="true") for sid in (1, 2, 99) for user in users),
            *(acts(kind=kind) for kind in ("created", "updated", "status", "completed", "refresh", "search")),
        ]},
        {"name": "activity_pages", "steps": [
            acts(limit="3"), acts(limit="3", before="evt-5"), acts(limit="3", before="evt-2"), acts(limit="100"), acts(limit="1", kind="search"),
            acts(limit="1", kind="search", before="evt-6"), acts(limit="2", kind="search", before="evt-3"), acts(before="evt-8"),
            acts(before="missing"), acts(3, OTHER, before="evt-8"), acts(before="evt-1"),
        ]},
        {"name": "activity_period", "steps": [
            *(acts(days=days) for days in ("1", "2", "5", "6", "9", "365")), acts(since=since, until=until),
            acts(since="2026-12-05T09:00:00.500+08:00", until="2026-12-05T09:00:00.501+08:00"),
            acts(since="2026-12-05T01:00:00.500999Z", until="2026-12-09T01:00:00.000999Z"), acts(since=since, until=until, kind="search", limit="1"),
            acts(since=since), acts(until=until), acts(days="1", since=since), acts(days="1", since=since, until=until), acts(days="1", until=until),
            acts(since=until, until=since), acts(since=since, until=since), acts(since="2026-12-05", until=until),
            acts(since="2026-12-05T00:00:00", until="2026-12-06T00:00:00"), acts(since="1796428800", until="1796774400000"),
            acts(since="", until=until), acts(since="x", until="2026-13-01"), acts(since="2026-12-05T01:00:00+25:00"),
            acts(99, since=until, until=since),
        ]},
        {"name": "activity_validation", "steps": [
            *(acts(sid) for sid in ("0", "-1", "abc", "1.0", "1.5", " 1", "%201", "+1", "1_0", "99999999999999999999")),
            *(acts(kind=kind) for kind in ("", "bogus", "search\n", "SEARCH")), *(acts(days=days) for days in ("0", "366", "x", "", "1.0")),
            *(acts(limit=limit) for limit in ("0", "101", "x", "")), *(acts(before=before) for before in ("", "a b", "x" * 64, "x" * 65, "中", "a\n")),
            acts(history="maybe"), acts(history="1"), acts("0", kind="bogus", days="0", since="x", until="", before="*", limit="0", history="z"),
        ]},
        {"name": "activity_detail", "steps": [
            *(one(event, sid, user) for event, sid in (("evt-2", 1), ("evt-2", 2), ("evt-8", 3), ("evt-9", 4), ("evt-10", 1), ("missing", 1), ("evt-1", 99))
              for user in users),
            *(one("evt-10", 1, user, history="true") for user in users), one("evt-11", 1, ADMIN, history="true"), one("evt-1", 6),
            one("x" * 64), one("x" * 65), one("a.b"), one("a%20b"), one("%E4%B8%AD"), one("evt-1", "0"), one("*", "x", history="z"),
        ]},
        {"name": "log_text", "steps": [
            *(text(sid, user) for sid in (1, 3, 4, 5, 99) for user in users),
            put(log, secret + lines(3) + "没有换行的结尾"), put("subscriptions/3.log", "别人的日志\n"), put("moviepilot.log", "主日志\n"),
            *(text(sid, user) for sid in (1, 3) for user in users),
            put(log, "回车\r\n单独\r结尾\n\n空行之后\n"), text(), put(log, ""), text(),
            *(text(length=length) for length in ("-2", "601", "x", "", "1.5")), text("0"), text("-1"), text("abc", length="x"),
            text("..%2F..%2Fmoviepilot"), text("1.log"),
        ]},
        {"name": "log_symlinks", "steps": [
            put("moviepilot.log", "主日志\n"), link(log, "../moviepilot.log"), text(), zipped(),
            put("subscriptions/2.log", "正常\n"), link("subscriptions/2.log.1", "../moviepilot.log"), text(2), zipped(2),
        ]},
        {"name": "log_directory_symlink", "steps": [
            put("plugins/1.log", "插件日志\n"), link("subscriptions", "plugins"), text(), zipped(),
        ]},
        {"name": "log_download", "steps": [
            *(zipped(sid, user) for sid in (1, 3, 99) for user in users),
            put(log, secret + lines(2)), put(f"{log}.1", "较新备份\n", 1_796_889_000), put(f"{log}.2", "较旧备份\n", 1_796_888_000),
            put("subscriptions/11.log", "其他订阅\n"), put("subscriptions/11.log.1", "其他备份\n"), put("moviepilot.log", "主日志\n"),
            *(zipped(user=user) for user in users), rename(log, "subscriptions/moved"), zipped(),
            *(put(f"{log}.{i}", f"备份{i}\n", 1_796_880_000 + i) for i in range(1, 14)), zipped(), zipped("0"), zipped("x"), zipped(name="../moviepilot"),
        ]},
        {"name": "stream_first_write", "steps": [
            {"stream": {"id": 1, "user": USER, "length": 100}, "actions": [
                None, put(log, "第一行\n没写完"), append(log, "，写完了\n"), None, append(log, "\n空行之后\n带\r回车\x0b和制表\x1c分隔\u2028结束\n"),
                append(log, "一\n二\n三\n")]},
        ]},
        {"name": "stream_tail", "steps": [
            put(log, lines(10)), {"stream": {"id": 1, "user": USER, "length": 3}, "actions": [append(log, lines(5, 10))]},
            {"stream": {"id": 1, "user": ADMIN, "length": 0}, "actions": []}, {"stream": {"id": 1, "user": ADMIN, "length": 1}, "actions": []},
            {"stream": {"id": 1, "user": USER, "length": 600}, "actions": []},
            put(log, lines(3000)), {"stream": {"id": 1, "user": USER, "length": 600}, "actions": [append(log, secret)]},
            put(log, "头" * 60_000 + "\n尾\n"), {"stream": {"id": 1, "user": USER, "length": 600}, "actions": []},
            put(log, "整" * 60_000), {"stream": {"id": 1, "user": USER, "length": 600}, "actions": [append(log, "\n下一行\n")]},
        ]},
        {"name": "stream_rotation", "steps": [
            put(log, lines(2)), {"stream": {"id": 1, "user": USER, "length": 1}, "actions": [
                rename(log, f"{log}.1"), put(log, "新文件\n"), append(log, "继续\n"), rename(log, f"{log}.2"), put(log, lines(4))]},
        ]},
    ]


# ---------------------------------------------------------------------------
# 子进程：公共部分
# ---------------------------------------------------------------------------
def _setup(python_repo: str) -> None:
    """导入运行时，活动相关模块也使用可推进的时钟；快照与编号的范围扩大到活动表。"""
    execution._setup(python_repo)  # noqa: SLF001
    moving = sys.modules["app.application.subscription.sitebudget"].datetime
    for name in ("application.subscription.activity", "db.adapters.subscriptionactivity", "db.oper.subscribeactivity"):
        module = importlib.import_module(f"app.{name}")
        if hasattr(module, "datetime"):
            module.datetime = moving
    execution.TABLES = (*execution.TABLES, ACTIVITY)


# ---------------------------------------------------------------------------
# 子进程：规则
# ---------------------------------------------------------------------------
def child_rules(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from pydantic import TypeAdapter, ValidationError  # noqa: PLC0415

    from app.application.subscription import observability  # noqa: PLC0415
    from app.application.subscription.activity import SubscriptionActivity, settled_activity  # noqa: PLC0415

    def batch(raw: dict[str, Any] | None) -> Any:
        return None if raw is None else SimpleNamespace(**raw)

    ticks = [0.0]
    observability.time = SimpleNamespace(perf_counter=lambda: ticks[0])
    settled = []
    for case in SETTLED:
        event = SubscriptionActivity(**base._sorted(case["event"]))  # noqa: SLF001
        result = settled_activity(event, case["state"], case["finished_at"])
        settled.append({**case, "result": None if result is None else dumps(asdict(result))})

    matches = []
    for number, case in enumerate(MATCHES):
        summary = observability.MatchExecutionSummary.from_candidates({str(i): range(n) for i, n in enumerate(case["sites"])})
        summary.total, summary.started_at = case["total"], 0.0
        summary.release_failures = case.get("release_failures", 0)
        start = summary.start_log()
        for outcome, reason in case["records"]:
            summary.record(outcome, reason)
        ticks[0] = elapsed = 0.25 + number * 61.333
        matches.append({**case, "elapsed": elapsed, "start": start, "finish": summary.finish_log(), "state": summary.state,
                        "data": dumps(summary.as_data()), "data_current": dumps(summary.as_data(7))})

    searches = []
    for number, case in enumerate(SEARCHES):
        summary = observability.SearchExecutionSummary(source=case["source"], requested=case["requested"],
                                                       coalesced=case.get("coalesced", 0), started_at=0.0)
        for name in ("release_failures", "consumer_conflicts", "stopped", "round_failed"):
            if name in case:
                setattr(summary, name, case[name])
        for site_id, candidates in case.get("sites", ()):
            summary.site_metrics.record_request(site_id, candidates)
        for _ in range(case.get("budget_release_failures", 0)):
            summary.site_metrics.record_release_failure()
        for outcome, reason in case["records"]:
            summary.record(outcome, reason)
        ticks[0] = elapsed = number * 7.03125
        searches.append({**case, "elapsed": elapsed, "start": summary.start_log(), "finish": summary.finish_log(batch(case.get("batch"))),
                         "processed": summary.processed, "conflicts": [summary.admission_conflicts, summary.ttl_timeouts]})

    adapter = TypeAdapter(dt.datetime)
    datetimes = []
    for raw in DATETIMES:
        try:
            value = adapter.validate_python(raw)
        except ValidationError as error:
            found = error.errors()[0]
            datetimes.append({"raw": raw, "error": {"type": found["type"], "msg": found["msg"]}})
            continue
        offset = value.utcoffset()
        try:
            utc = None if offset is None else value.astimezone(dt.timezone.utc).replace(tzinfo=None).isoformat(timespec="microseconds")
        except OverflowError:
            utc = "OverflowError"
        datetimes.append({"raw": raw, "local": value.replace(tzinfo=None).isoformat(timespec="microseconds"),
                          "offset": None if offset is None else int(offset.total_seconds()), "utc": utc})
    return {
        "settled": settled, "matches": matches, "searches": searches, "datetimes": datetimes,
        "progress": [{"batch": raw, "text": observability.batch_progress_text(batch(raw)),
                      "finished": observability.batch_finished_count(batch(raw), 5)} for raw in BATCHES],
        "inline": [{"total": total, "finished": finished, "text": observability.inline_search_result(total, finished)[0]}
                   for total, finished in INLINE],
    }


# ---------------------------------------------------------------------------
# 子进程：仓储
# ---------------------------------------------------------------------------
def _act(run: Any, action: dict[str, Any]) -> None:
    """在轮次里执行一个动作。"""
    from types import SimpleNamespace  # noqa: PLC0415

    kind = action["do"]
    if kind == "resource":
        torrent = SimpleNamespace(site=action["site"], title=action["title"], site_name=action["site_name"])
        run.resource(SimpleNamespace(torrent_info=torrent, subscription_download=action.get("download")), action["decision"], action["reason"])
    elif kind == "many":
        for i in range(action["start"], action["start"] + action["count"]):
            _act(run, res(f"资源{i}", action["decision"], action["reason"]))
    elif kind == "site":
        run.site(action["site"], name=action.get("name", ""), candidates=action["candidates"], status=action["status"],
                 attempted=action.get("attempted"))
    elif kind == "plan":
        run.plan_sites(action["sites"])
    elif kind == "discover":
        run.discover(action["candidates"])
    elif kind == "detail":
        run.details[action["name"]] = action["value"]
    else:
        setattr(run, {"status": "status", "started_at": "started_at"}[kind], action["value"])


def child_repository(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from sqlalchemy import text  # noqa: PLC0415

    from app.application.subscription import activity, observability, sitebudget  # noqa: PLC0415
    from app.db.adapters.subscription import TransactionalSubscriptionRepository  # noqa: PLC0415
    from app.db.adapters.subscriptionactivity import TransactionalSubscriptionActivityRepository  # noqa: PLC0415
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository  # noqa: PLC0415

    rt = base.Runtime(payload_["db_url"])
    queue = TransactionalSubscriptionSearchRepository(rt.factory)
    subscriptions = TransactionalSubscriptionRepository(sync_session=rt.factory, async_session=rt.afactory)
    service = activity.SubscriptionActivityService(TransactionalSubscriptionActivityRepository(rt.factory, rt.afactory))

    def run_round(args: dict[str, Any]) -> Any:
        subscribe = subscriptions.get(args["subscription_id"])
        opened: list[Any] = []
        counts: list[str] = []
        end = args["end"]
        try:
            with service.scope(subscribe, args["kind"], args["source"], args["run_id"]) as run:
                with rt.engine.connect() as conn:
                    rows = conn.execute(text(f"SELECT status, counts::text, details::text, tracking::text FROM {ACTIVITY} "
                                             "WHERE event_id = :id"), {"id": run.event_id}).all()
                opened = [list(row) for row in rows]
                Clock.advance(1)
                for action in args["actions"]:
                    _act(run, action)
                    counts.append(dumps(run.snapshot().counts))
                if end == "cancelled":
                    raise sitebudget.SubscriptionSearchCancelled
                if end == "error":
                    raise RuntimeError("内部错误")
                if end:
                    raise sitebudget.SubscriptionSearchDeferred(retry_at=end["retry_at"], site_ids=tuple(end["site_ids"]))
        except (RuntimeError, sitebudget.SubscriptionSearchDeferred, sitebudget.SubscriptionSearchCancelled):
            assert end
        return {"opened": opened, "counts": counts}

    def run_returned(args: dict[str, Any]) -> Any:
        context = SimpleNamespace(download_started=args["started"], incremental_search=args["incremental"], scan_finished=args["scan_finished"],
                                  is_expired=lambda: args["expired"], result_message=args["message"])
        _, outcome, reason = observability.finish_returned_search_task(
            queue=queue, task_id=args["task_id"], lease_token=args["lease"], subscription_id=1, execution_context=context,
            system_stopped=args["stopped"], cancel_requested=args["cancel"])
        return [outcome, reason]

    seed = site._rows_sql("subscribe", SUBSCRIBES)  # noqa: SLF001
    scenarios = []
    for scenario in (*round_scenarios(), *settle_scenarios(), *execution.queue_scenarios()):
        Clock.reset()
        execution._reset(rt.engine, seed)  # noqa: SLF001
        budgets, mask, saved, steps = execution.Budgets(), execution.Mask(), {}, []
        previous: list[Any] = []
        for raw in scenario["steps"]:
            args = {key: execution._resolve(value, saved) for key, value in raw["args"].items() if key != "save"}  # noqa: SLF001
            args = base._sorted(args)  # noqa: SLF001
            try:
                if raw["op"] == "round":
                    result = run_round(args)
                elif raw["op"] == "returned":
                    result = run_returned(args)
                else:
                    result = execution._run_step(rt, queue, budgets, raw["op"], args)  # noqa: SLF001
            except Exception as err:  # noqa: BLE001
                result = base._error(err)  # noqa: SLF001
            if "save" in raw["args"]:
                saved[raw["args"]["save"]] = result
            current = execution._tables(rt.engine)  # noqa: SLF001
            shown, tables = mask(result, current)
            step = {**raw, "changed": current[ACTIVITY]["rows"] != previous}
            if step["changed"]:
                step["rows"] = tables[ACTIVITY]["rows"]
            if raw["op"] in ("round", "returned"):
                step["result"] = shown
            steps.append(step)
            previous = current[ACTIVITY]["rows"]
        scenarios.append({"name": scenario["name"], "steps": steps})
    columns = execution._tables(rt.engine)[ACTIVITY]["columns"]  # noqa: SLF001
    rt.close()
    return {"start": execution.START, "seed": seed, "columns": columns, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 子进程：接口
# ---------------------------------------------------------------------------
def _touch(root: Path, action: dict[str, Any]) -> None:
    """改动日志目录。"""
    path = root / action["path"]
    path.parent.mkdir(parents=True, exist_ok=True)
    if action["file"] == "write":
        path.write_bytes(action["content"].encode())
        os.utime(path, (action["mtime"], action["mtime"]))
    elif action["file"] == "append":
        with path.open("ab") as file:
            file.write(action["content"].encode())
    elif action["file"] == "rename":
        path.rename(root / action["target"])
    else:
        path.symlink_to(action["target"])


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _setup(payload_["python_repo"])
    import asyncio  # noqa: PLC0415
    import io  # noqa: PLC0415
    import shutil  # noqa: PLC0415
    import zipfile  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api import context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import subexecution, system  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.system import SystemService  # noqa: PLC0415
    from app.db.adapters.subscription import SessionSubscriptionRepository  # noqa: PLC0415
    from app.db.adapters.subscriptionactivity import TransactionalSubscriptionActivityRepository  # noqa: PLC0415
    from app.db.session import async_session_scope  # noqa: F401, PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415
    from app.startup.composition import system as composition  # noqa: PLC0415

    moving = sys.modules["app.application.subscription.sitebudget"].datetime
    system.datetime = subexecution.datetime = moving
    rt = base.Runtime(payload_["db_url"])
    root = Path(tempfile.mkdtemp(prefix="mp-logs-"))
    settings = SimpleNamespace(get=lambda key: {"LOG_PATH": root, "PROJECT_NAME": "MoviePilot"}[key])
    service = SystemService.__new__(SystemService)
    service.settings, service._logs = settings, composition._FileLogAdapter(settings)  # noqa: SLF001

    async def sessions():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with rt.afactory() as session:
            yield session

    host = SimpleNamespace(system=service, subscription=SimpleNamespace(
        activity_repository=TransactionalSubscriptionActivityRepository(rt.factory, rt.afactory), async_session=sessions,
        repository=SessionSubscriptionRepository))

    def payload(name: str) -> Any:
        data = base.PRINCIPALS[name]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], purpose="resource")

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    def resource(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return payload(request.headers["x-contract-user"])

    principal.__annotations__ = resource.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(subexecution.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user_async: principal, access.verify_resource_token: resource, context.get_host_runtime: lambda: host})
    client = TestClient(app, raise_server_exceptions=False)
    shown = ("content-type", "cache-control", "content-disposition", "x-accel-buffering")

    def exchange(request: dict[str, Any]) -> dict[str, Any]:
        response = client.request("GET", "/api/v1" + request["path"], params=request.get("query"), headers={"x-contract-user": request["user"]})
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

    async def follow(stream: dict[str, Any], actions: list[Any]) -> dict[str, Any]:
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

        composition.asyncio = SimpleNamespace(sleep=pause, to_thread=asyncio.to_thread)
        request = SimpleNamespace(is_disconnected=connected, cookies={})
        response = await subexecution.get_subscription_logs(request, stream["id"], stream["length"], payload(stream["user"]), host)
        output: list[str] = []

        async def consume() -> None:
            async for part in response.body_iterator:
                output.append(part)

        reader = asyncio.ensure_future(consume())
        segments = []
        for index in range(len(actions) + 1):
            if index:
                if actions[index - 1]:
                    _touch(root, actions[index - 1])
                go.release()
            await ticks.acquire()
            segments.append("".join(output))
            output.clear()
        reader.cancel()
        composition.asyncio = asyncio
        return {"headers": {h: response.headers[h] for h in shown if h in response.headers}, "segments": segments}

    execution._reset(rt.engine, [])  # noqa: SLF001
    with rt.engine.begin() as conn:
        from sqlalchemy import text  # noqa: PLC0415

        conn.execute(text("TRUNCATE subscribehistory RESTART IDENTITY"))
        for statement in api_seed():
            conn.execute(text(statement.replace(":", "\\:")))
    Clock.reset()
    scenarios = []
    for scenario in api_scenarios():
        for item in root.iterdir():
            shutil.rmtree(item) if item.is_dir() and not item.is_symlink() else item.unlink()
        steps = []
        for step in scenario["steps"]:
            if "file" in step:
                _touch(root, step)
                steps.append(step)
            elif "stream" in step:
                steps.append({**step, "response": rt.run(follow(step["stream"], step["actions"]))})
            else:
                steps.append({"request": step, "response": exchange(step)})
        scenarios.append({"name": scenario["name"], "steps": steps})
    shutil.rmtree(root)
    rt.close()
    return {"start": execution.START, "principals": base.PRINCIPALS, "seed": api_seed(), "scenarios": scenarios}


CHILDREN = {"rules": child_rules, "repository": child_repository, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t78")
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
        return transfer._meta(python_repo, {"generator": GENERATOR, "fixed_utc": execution.START, **extra})  # noqa: SLF001

    def run(mode: str) -> Any:
        return site._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))

    rules = transfer._run_child("rules", python_repo)  # noqa: SLF001
    cases = sum(len(section) for section in rules.values())
    transfer._write(output / "rules.json", {"meta": meta({"cases": cases}), **rules})  # noqa: SLF001
    counts = [f"rules {cases} 条"]
    for name, note in (
        ("repository", {"hex": "随机标识与资源键按在场景内各表中首次出现的次序写成 <hex:n>",
                        "changed": "本步是否改动 subscribeactivity，改动时 rows 为全部行，列名见 columns"}),
        ("api", {"segments": "日志实时流每次轮询产生的全部文本，第一段为连接建立时，其后与 actions 一一对应"}),
    ):
        document = run(name)
        steps = sum(len(s["steps"]) for s in document["scenarios"])
        transfer._write(output / f"{name}.json", {"meta": meta({  # noqa: SLF001
            "scenarios": len(document["scenarios"]), "steps": steps, "normalization": note}), **document})
        counts.append(f"{name} {len(document['scenarios'])} 个场景 {steps} 步")
    print(f"{'，'.join(counts)}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
