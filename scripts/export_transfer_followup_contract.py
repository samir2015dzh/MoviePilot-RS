#!/usr/bin/env python3
"""
从 Python 版导出整理失败 AI 队列、整理通知聚合与整理 Outbox 主题契约（工单 #48）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓；``--pg-url`` 是可建库的 PostgreSQL 管理连接，
脚本只在上面建删一次性库（库名带 ``--pg-prefix`` 前缀与随机后缀），按 ``contracts/schema/baseline.sql`` 建表：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_followup_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer_followup \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres

输出：

- ``aiqueue.json``：真实 ``TransferAiQueueService`` + ``TransactionalTransferAiQueueRepository`` 与真实整理历史仓储，
  在一次性库上按场景执行入队、列表、认领、回写与直接改库操作。时钟固定（每步可推进），租约令牌按序生成，
  持久任务端口（``get_snapshot``、``grant_manual_identity_authorization``、``request_replan``）为按场景配置的替身，
  记录每步结果或异常、替身调用，以及场景结束时 ``transferaiqueue``、``outboxmessage`` 的全部行。
- ``api.json``：``TestClient`` 驱动只挂载整理路由的 ``FastAPI``，``/api/v1/transfer/ai-queue`` 三个接口的请求与响应
  （状态码与响应体），用户经 ``x-contract-user`` 选择，管理权限判断保持真实。
- ``notifications.json``：失败阶段标签、失败文案、失败通知渲染与按钮、失败通知快照构造、通知回调解析、自动入队资格、
  成功与失败通知分组键、成功通知合并、聚合器（虚拟事件循环）的操作序列与发送记录。
- ``outbox.json``：``transfer.*`` 父主题展开（逐处理器子意图与整理失败 webhook）、``transfer_failed_webhook_data``、
  ``webhook.delivery`` 处理器的请求与结果。
- ``results.json``：整理终态的 ``transfer.*`` 结果事件。输入取自执行契约 ``contracts/transfer_execution/scenarios.json``
  中每次已结算的执行回合（冻结计划、源文件、整理结果、覆盖裁定与结算回执），另在源文件上替换扩展名覆盖字幕、音轨、
  非媒体文件与无目标文件；真实 ``restore_planned_task``、``_durable_transfer_event``、``_transfer_result_payload``、
  ``transfer_result_event_key`` 与 ``snapshot_transfer_result`` 给出主题、事件键与载荷。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），临时目录与库名不写入输出。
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
from urllib.parse import urlsplit, urlunsplit

GENERATOR = "scripts/export_transfer_followup_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent

# 所有场景的时钟原点（UTC）；``advance`` 操作按秒推进。
T0 = "2026-12-01T08:00:00.123456+00:00"
# webhook 投递时 ``time.time()`` 的固定值。
DELIVERY_NOW = 1764576000

# ---------------------------------------------------------------------------
# 整理历史种子
# ---------------------------------------------------------------------------


def history(history_id: int, **fields: Any) -> dict[str, Any]:
    """一条失败整理历史行；``fields`` 覆盖默认列值。"""
    row = {
        "id": history_id, "transfer_task_id": None, "transfer_settlement_revision": None,
        "src": f"/downloads/Show.S01E{history_id % 100:02d}.mkv", "src_storage": "local",
        "dest": None, "dest_storage": None, "mode": "link", "type": "电视剧", "category": None,
        "title": "Queue Show", "year": "2026", "media_source": None, "media_id": None,
        "seasons": "S01", "episodes": f"E{history_id % 100:02d}", "downloader": "qbittorrent",
        "download_hash": "abcdef0123456789", "status": False, "errmsg": "未识别到媒体信息",
        "failure_stage": "recognition", "recovery_action": None, "retry_count": 0, "auto_paused": False,
        "date": "2026-12-01 16:00:00",
    }
    row.update(fields)
    return row


TASK_HISTORY = {"transfer_task_id": "task-a", "transfer_settlement_revision": 4}
FAILED = {"terminal_history_id": 11, "state": "failed"}

REPLAN_TV = {"settlement_revision": 4, "media_source": "themoviedb", "media_id": "100", "media_type": "tv",
             "season": 1, "episode": 2}

# 每个场景：settings（max_failed_retries、webhook）、histories、snapshots（任务 → 执行快照）、
# grant（授权结果）、replan（依次返回的重新规划结果）、ops。
# 操作：enqueue、list、claim、resolve、advance（秒）、sql（直接改库）、set_snapshot。
# ``claim_token`` 写成 ``{"token": n}`` 时取第 n 次认领（从 1 开始）返回的令牌。
AIQUEUE_SCENARIOS: list[dict[str, Any]] = [
    {
        "name": "enqueue_rejections_and_idempotency",
        "settings": {"max_failed_retries": 3, "webhook": False},
        "histories": [history(1, status=True, errmsg=None, failure_stage=None), history(2), history(3, title=None)],
        "ops": [
            {"op": "enqueue", "history_id": 99},
            {"op": "enqueue", "history_id": 1},
            {"op": "enqueue", "history_id": 2},
            {"op": "advance", "seconds": 1.5},
            {"op": "enqueue", "history_id": 2},
            {"op": "enqueue", "history_id": 2, "origin": "manual"},
            {"op": "enqueue", "history_id": 3, "origin": "manual"},
            {"op": "list"},
        ],
    },
    {
        "name": "enqueue_takeover_rejections_with_webhook",
        "settings": {"max_failed_retries": 3, "webhook": True},
        "histories": [
            history(11, **TASK_HISTORY),
            history(12, transfer_task_id="task-missing", transfer_settlement_revision=2),
            history(13, transfer_task_id="task-other", transfer_settlement_revision=2),
            history(14, transfer_task_id="task-review", transfer_settlement_revision=2),
            history(15, transfer_task_id="task-running", transfer_settlement_revision=2),
            history(16, transfer_task_id="task-retry", transfer_settlement_revision=2),
        ],
        "snapshots": {
            "task-a": FAILED,
            "task-other": {"terminal_history_id": 99, "state": "failed"},
            "task-review": {"terminal_history_id": 14, "state": "manual_review"},
            "task-running": {"terminal_history_id": 15, "state": "running"},
            "task-retry": {"terminal_history_id": 16, "state": "retry_wait"},
        },
        "ops": [
            {"op": "enqueue", "history_id": 12},
            {"op": "enqueue", "history_id": 13},
            {"op": "enqueue", "history_id": 14},
            {"op": "enqueue", "history_id": 15},
            {"op": "enqueue", "history_id": 16},
            {"op": "enqueue", "history_id": 11},
            {"op": "advance", "seconds": 2},
            {"op": "enqueue", "history_id": 11},
            {"op": "list", "statuses": ["pending", "claimed"]},
        ],
    },
    {
        "name": "list_filters_cursor_and_context",
        "settings": {"max_failed_retries": 2, "webhook": False},
        "histories": [
            history(21, retry_count=1, media_source="themoviedb", media_id="100", category="国产剧",
                    dest="/media/tv/Show", dest_storage="local"),
            history(22, retry_count=None, failure_stage=None, errmsg="目标目录不可写"),
            history(23, retry_count=5, auto_paused=True, type="电影", seasons=None, episodes=None),
            history(24, media_source="douban", media_id="35000001"),
        ],
        "ops": [
            {"op": "enqueue", "history_id": 21},
            {"op": "enqueue", "history_id": 22},
            {"op": "enqueue", "history_id": 23},
            {"op": "enqueue", "history_id": 24},
            {"op": "sql", "sql": "DELETE FROM transferhistory WHERE id = 24"},
            {"op": "list"},
            {"op": "list", "limit": 2},
            {"op": "list", "since": 2, "limit": 20},
            {"op": "list", "statuses": [], "limit": 100},
            {"op": "list", "statuses": ["resolved", "declined"]},
        ],
    },
    {
        "name": "claim_lease_conflicts_and_expiry",
        "settings": {"max_failed_retries": 3, "webhook": True},
        "histories": [history(31), history(32), history(33, status=True, errmsg=None)],
        "ops": [
            {"op": "claim", "history_id": 31},
            {"op": "enqueue", "history_id": 31},
            {"op": "enqueue", "history_id": 32},
            {"op": "claim", "history_id": 31, "owner": "agent-" + "x" * 70, "lease_seconds": 5},
            {"op": "claim", "history_id": 31, "owner": "agent-b"},
            {"op": "claim", "history_id": 32, "owner": "", "lease_seconds": 99999},
            {"op": "list", "statuses": ["claimed"]},
            {"op": "advance", "seconds": 59},
            {"op": "claim", "history_id": 31, "owner": "agent-c"},
            {"op": "advance", "seconds": 2},
            {"op": "claim", "history_id": 31, "owner": "agent-c", "lease_seconds": 120},
            {"op": "advance", "seconds": 121},
            {"op": "claim", "history_id": 31},
            {"op": "advance", "seconds": 61},
            {"op": "claim", "history_id": 31},
            {"op": "advance", "seconds": 840},
            {"op": "claim", "history_id": 31},
            {"op": "claim", "history_id": 31},
            {"op": "list", "statuses": ["manual_review"]},
        ],
    },
    {
        "name": "claim_superseded_and_authorization",
        "settings": {"max_failed_retries": 3, "webhook": False},
        "histories": [
            history(11, **TASK_HISTORY),
            history(42, transfer_task_id="task-b", transfer_settlement_revision=7),
            history(43, transfer_task_id="task-c", transfer_settlement_revision=None),
        ],
        "snapshots": {"task-a": FAILED, "task-b": {"terminal_history_id": 42, "state": "failed"},
                      "task-c": {"terminal_history_id": 43, "state": "failed"}},
        "grant": [True, False],
        "ops": [
            {"op": "enqueue", "history_id": 11},
            {"op": "enqueue", "history_id": 42},
            {"op": "enqueue", "history_id": 43},
            {"op": "set_snapshot", "task_id": "task-b", "snapshot": {"terminal_history_id": 42, "state": "running"}},
            {"op": "claim", "history_id": 42, "owner": "agent"},
            {"op": "claim", "history_id": 42},
            {"op": "claim", "history_id": 11, "owner": "agent"},
            {"op": "claim", "history_id": 43, "owner": "agent"},
            {"op": "list", "statuses": ["all"]},
        ],
    },
    {
        "name": "resolve_validation_replay_and_tokens",
        "settings": {"max_failed_retries": 3, "webhook": True},
        "histories": [history(51), history(52)],
        "ops": [
            {"op": "resolve", "history_id": 51, "claim_token": "x", "idempotency_key": "k-unknown",
             "action": "delete"},
            {"op": "resolve", "history_id": 51, "claim_token": "x", "idempotency_key": "k-missing", "action": "skip"},
            {"op": "enqueue", "history_id": 51},
            {"op": "resolve", "history_id": 51, "claim_token": "x", "idempotency_key": "k-pending", "action": "skip"},
            {"op": "claim", "history_id": 51, "owner": "agent"},
            {"op": "resolve", "history_id": 51, "claim_token": "wrong", "idempotency_key": "k1", "action": "skip"},
            {"op": "resolve", "history_id": 51, "claim_token": {"token": 1}, "idempotency_key": "k1",
             "action": "replan"},
            {"op": "resolve", "history_id": 51, "claim_token": {"token": 1}, "idempotency_key": "k1",
             "action": "replan", "replan": REPLAN_TV},
            {"op": "advance", "seconds": 3},
            {"op": "resolve", "history_id": 51, "claim_token": {"token": 1}, "idempotency_key": "k1",
             "action": "skip", "note": "不是影视文件 \"引号\""},
            {"op": "advance", "seconds": 3},
            {"op": "resolve", "history_id": 51, "claim_token": "anything", "idempotency_key": "k1",
             "action": "manual"},
            {"op": "resolve", "history_id": 51, "claim_token": {"token": 1}, "idempotency_key": "k2",
             "action": "skip"},
            {"op": "enqueue", "history_id": 52},
            {"op": "claim", "history_id": 52, "owner": "agent"},
            {"op": "resolve", "history_id": 52, "claim_token": {"token": 2}, "idempotency_key": "m1",
             "action": "manual"},
            {"op": "resolve", "history_id": 52, "claim_token": {"token": 2}, "idempotency_key": "m1",
             "action": "skip", "note": "ignored"},
            {"op": "enqueue", "history_id": 52},
            {"op": "enqueue", "history_id": 51},
            {"op": "advance", "seconds": 1},
            {"op": "enqueue", "history_id": 52, "origin": "manual"},
        ],
    },
    {
        "name": "resolve_replan_outcomes",
        "settings": {"max_failed_retries": 2, "webhook": True},
        "histories": [history(11, **TASK_HISTORY)],
        "snapshots": {"task-a": FAILED},
        "grant": [True, True, True, True],
        "replan": [
            {"accepted": True, "message": "已提交重新规划"},
            {"accepted": False, "message": "整理任务状态已变化，请刷新后重试"},
            {"raise": "ValueError", "message": "电影识别修正不能指定季集"},
            {"accepted": True, "message": ""},
        ],
        "ops": [
            {"op": "enqueue", "history_id": 11},
            {"op": "claim", "history_id": 11, "owner": "agent"},
            {"op": "resolve", "history_id": 11, "claim_token": {"token": 1}, "idempotency_key": "stale",
             "action": "replan", "replan": {**REPLAN_TV, "settlement_revision": 3}},
            {"op": "resolve", "history_id": 11, "claim_token": {"token": 1}, "idempotency_key": "r1",
             "action": "replan", "replan": REPLAN_TV},
            {"op": "sql", "sql": "UPDATE transferhistory SET transfer_settlement_revision = 5 WHERE id = 11"},
            {"op": "advance", "seconds": 5},
            {"op": "enqueue", "history_id": 11},
            {"op": "claim", "history_id": 11, "owner": "agent"},
            {"op": "resolve", "history_id": 11, "claim_token": {"token": 2}, "idempotency_key": "r2",
             "action": "replan", "note": "核实为第二季", "replan": {**REPLAN_TV, "settlement_revision": 5}},
            {"op": "claim", "history_id": 11, "owner": "agent"},
            {"op": "resolve", "history_id": 11, "claim_token": {"token": 3}, "idempotency_key": "r3",
             "action": "replan", "replan": {**REPLAN_TV, "settlement_revision": 5, "media_type": "movie"}},
            {"op": "list", "statuses": ["all"]},
        ],
    },
    {
        "name": "resolve_replan_accepted_with_note_and_reactivation",
        "settings": {"max_failed_retries": 3, "webhook": True},
        "histories": [history(11, **TASK_HISTORY), history(62)],
        "snapshots": {"task-a": FAILED},
        "grant": [True],
        "replan": [{"accepted": True, "message": ""}],
        "ops": [
            {"op": "enqueue", "history_id": 11},
            {"op": "claim", "history_id": 11},
            {"op": "resolve", "history_id": 11, "claim_token": {"token": 1}, "idempotency_key": "ok-1",
             "action": "replan", "note": None, "replan": {**REPLAN_TV, "season": None, "episode": None}},
            {"op": "enqueue", "history_id": 11},
            {"op": "sql", "sql": "UPDATE transferhistory SET transfer_settlement_revision = 6 WHERE id = 11"},
            {"op": "advance", "seconds": 1},
            {"op": "enqueue", "history_id": 11},
            {"op": "enqueue", "history_id": 62},
            {"op": "claim", "history_id": 62},
            {"op": "resolve", "history_id": 62, "claim_token": {"token": 2}, "idempotency_key": "legacy-1",
             "action": "replan", "replan": REPLAN_TV},
            {"op": "resolve", "history_id": 62, "claim_token": {"token": 2}, "idempotency_key": "legacy-2",
             "action": "skip"},
            {"op": "sql", "sql": "UPDATE transferhistory SET errmsg = '再次失败' WHERE id = 62"},
            {"op": "advance", "seconds": 1},
            {"op": "enqueue", "history_id": 62},
            {"op": "list", "statuses": ["all"]},
        ],
    },
]

# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------

API_BASE = "/transfer/ai-queue"


def api(method: str, path: str, *, user: str = "admin", **extra: Any) -> dict[str, Any]:
    return {"method": method, "path": path, "user": user, **extra}


API_SCENARIOS: list[dict[str, Any]] = [
    {
        "name": "list_and_validation",
        "settings": {"max_failed_retries": 3, "webhook": False},
        "histories": [history(71), history(72, transfer_task_id="task-x", transfer_settlement_revision=2)],
        "snapshots": {"task-x": {"terminal_history_id": 72, "state": "failed"}},
        "seed": [{"history_id": 71, "origin": "manual"}, {"history_id": 72, "origin": "auto"}],
        "requests": [
            api("GET", API_BASE),
            api("GET", API_BASE, query=[["status", "pending,bogus,zzz, "]]),
            api("GET", API_BASE, query=[["status", " all ,pending"], ["limit", "1"]]),
            api("GET", API_BASE, query=[["status", "resolved"]]),
            api("GET", API_BASE, query=[["status", ""]]),
            api("GET", API_BASE, query=[["status", " , "]]),
            api("GET", API_BASE, query=[["since", "1"], ["limit", "100"]]),
            api("GET", API_BASE, query=[["limit", "101"]]),
            api("GET", API_BASE, query=[["limit", "0"], ["since", "-1"]]),
            api("GET", API_BASE, query=[["since", "abc"], ["limit", "1.5"]]),
            api("GET", API_BASE, query=[["status", "p" * 129]]),
            api("GET", API_BASE, user="plain"),
            api("GET", API_BASE, user="manager"),
        ],
    },
    {
        "name": "claim_and_resolve",
        "settings": {"max_failed_retries": 3, "webhook": True},
        "histories": [history(81), history(82), history(11, **TASK_HISTORY)],
        "snapshots": {"task-a": FAILED},
        "grant": [True],
        "replan": [{"accepted": False, "message": "整理任务状态已变化，请刷新后重试"}],
        "seed": [{"history_id": 81, "origin": "manual"}, {"history_id": 82, "origin": "auto"},
                 {"history_id": 11, "origin": "auto"}],
        "requests": [
            api("POST", f"{API_BASE}/81/claim", json={"owner": "agent-a", "lease_seconds": 120}),
            api("POST", f"{API_BASE}/81/claim"),
            api("POST", f"{API_BASE}/999/claim"),
            api("POST", f"{API_BASE}/abc/claim"),
            api("POST", f"{API_BASE}/82/claim", json={"lease_seconds": 30}),
            api("POST", f"{API_BASE}/82/claim", json={"lease_seconds": 3601, "owner": "o" * 65}),
            api("POST", f"{API_BASE}/82/claim", json={"lease_seconds": "abc", "extra": 1}),
            api("POST", f"{API_BASE}/82/claim", json={"lease_seconds": None}),
            api("POST", f"{API_BASE}/82/claim", json=[1]),
            api("POST", f"{API_BASE}/82/claim", raw="{bad json"),
            api("POST", f"{API_BASE}/82/claim", json={"owner": None, "lease_seconds": "90"}),
            api("POST", f"{API_BASE}/81/resolve",
                json={"claim_token": "wrong-token", "idempotency_key": "endpoint-skip-1", "action": "skip",
                      "note": "不是媒体"}),
            api("POST", f"{API_BASE}/81/resolve",
                json={"claim_token": {"token": 1}, "idempotency_key": "endpoint-skip-1", "action": "skip",
                      "note": "不是媒体"}),
            api("POST", f"{API_BASE}/81/resolve",
                json={"claim_token": {"token": 1}, "idempotency_key": "endpoint-skip-1", "action": "skip",
                      "note": "不是媒体"}),
            api("POST", f"{API_BASE}/81/resolve",
                json={"claim_token": {"token": 1}, "idempotency_key": "endpoint-skip-2", "action": "skip"}),
            api("POST", f"{API_BASE}/999/resolve",
                json={"claim_token": "t", "idempotency_key": "endpoint-404", "action": "manual"}),
            api("POST", f"{API_BASE}/82/resolve",
                json={"claim_token": {"token": 2}, "idempotency_key": "endpoint-manual", "action": "manual",
                      "note": "需要人工"}),
            api("POST", f"{API_BASE}/11/claim", json={"owner": "agent-r"}),
            api("POST", f"{API_BASE}/11/resolve",
                json={"claim_token": {"token": 3}, "idempotency_key": "endpoint-replan", "action": "replan",
                      "settlement_revision": 4, "media_source": "tmdb", "media_id": "100", "media_type": "tv",
                      "season": 0, "episode": 3}),
            api("POST", f"{API_BASE}/11/resolve",
                json={"claim_token": {"token": 3}, "idempotency_key": "endpoint-replan", "action": "replan",
                      "settlement_revision": 4, "media_source": "tmdb", "media_id": "100", "media_type": "tv",
                      "season": 0, "episode": 3}),
            api("GET", API_BASE, query=[["status", "all"]]),
        ],
    },
    {
        "name": "resolve_request_validation",
        "settings": {"max_failed_retries": 3, "webhook": False},
        "histories": [history(91)],
        "seed": [{"history_id": 91, "origin": "auto"}],
        "requests": [
            api("POST", f"{API_BASE}/91/resolve"),
            api("POST", f"{API_BASE}/91/resolve", json={}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "", "idempotency_key": "short",
                                                          "action": "delete"}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t" * 65, "idempotency_key": "has space!",
                                                          "action": "skip", "note": "n" * 1001}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": 1, "idempotency_key": "k" * 129,
                                                          "action": None}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-replan-1",
                                                          "action": "replan", "media_source": "themoviedb",
                                                          "media_id": "1", "media_type": "tv"}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-replan-2",
                                                          "action": "replan", "settlement_revision": 0,
                                                          "media_source": "bogus-source!", "media_id": "",
                                                          "media_type": "anime", "season": -1, "episode": 0}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-skip-3",
                                                          "action": "skip", "unexpected": 1}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-skip-4",
                                                          "action": "skip", "settlement_revision": "2",
                                                          "season": True, "note": None}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-replan-3",
                                                          "action": "replan", "settlement_revision": 1,
                                                          "media_source": "douban", "media_id": "m" * 129,
                                                          "media_type": "movie"}),
            api("POST", f"{API_BASE}/91/resolve", json={"claim_token": "t", "idempotency_key": "endpoint-replan-4",
                                                          "action": "replan", "settlement_revision": 1,
                                                          "media_source": "douban", "media_id": "1",
                                                          "media_type": "movie"}),
            api("POST", f"{API_BASE}/91/resolve", raw="[]"),
        ],
    },
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> None:
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()


def _plain(value: Any) -> Any:
    """把结果转换为 JSON 值（保留键顺序）。"""
    return json.loads(json.dumps(value, ensure_ascii=False, default=str))


class _Harness:
    """
    一次场景的运行环境：固定时钟、按序令牌、执行端口替身与一次性库读写。
    """

    def __init__(self, scenario: dict[str, Any]) -> None:
        import datetime as dt  # noqa: PLC0415
        from types import SimpleNamespace  # noqa: PLC0415

        import app.application.transfer.aiqueue as aiqueue  # noqa: PLC0415
        import app.db.adapters.transfer.aiqueue as adapter  # noqa: PLC0415
        from app.application import configuration  # noqa: PLC0415
        from app.application.transfer.execution import (  # noqa: PLC0415
            TransferExecutionConflictError,
            TransferExecutionState,
        )
        from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
        from app.db.session import SessionFactory  # noqa: PLC0415

        self.sql_session = SessionFactory
        self.now = dt.datetime.fromisoformat(T0)
        self.tokens: list[str] = []
        self.calls: list[dict[str, Any]] = []
        settings = scenario.get("settings") or {}
        self.snapshots = dict(scenario.get("snapshots") or {})
        self.grants = list(scenario.get("grant") or [])
        self.replans = list(scenario.get("replan") or [])
        harness = self

        class FixedDatetime(dt.datetime):
            @classmethod
            def now(cls, tz: Any = None) -> Any:  # noqa: D102
                return harness.now if tz is not None else harness.now.replace(tzinfo=None)

        aiqueue.datetime = FixedDatetime  # type: ignore[attr-defined]
        adapter.datetime = FixedDatetime  # type: ignore[attr-defined]

        def token_urlsafe(_nbytes: int) -> str:
            token = f"claim-token-{len(harness.tokens) + 1:020d}"
            harness.tokens.append(token)
            return token

        adapter.secrets = SimpleNamespace(token_urlsafe=token_urlsafe,  # type: ignore[attr-defined]
                                          compare_digest=secrets.compare_digest)
        max_failed = settings.get("max_failed_retries", 3)
        configuration.configure_transfer_retry_config(
            lambda: configuration.TransferRetryConfig(max_failed_retries=max_failed))

        class StubExecutionRepository:
            def get_snapshot(self, *, task_id: str) -> Any:
                harness.calls.append({"get_snapshot": {"task_id": task_id}})
                snapshot = harness.snapshots.get(task_id)
                if snapshot is None:
                    return None
                return SimpleNamespace(terminal_history_id=snapshot["terminal_history_id"],
                                       state=TransferExecutionState(snapshot["state"]))

        class StubCommand:
            def __init__(self, repository: Any) -> None:
                del repository

            def grant_manual_identity_authorization(self, **kwargs: Any) -> bool:
                harness.calls.append({"grant": kwargs})
                return harness.grants.pop(0)

            def request_replan(self, **kwargs: Any) -> Any:
                harness.calls.append({"replan": kwargs})
                outcome = harness.replans.pop(0)
                if outcome.get("raise") == "ValueError":
                    raise ValueError(outcome["message"])
                if outcome.get("raise") == "TransferExecutionConflictError":
                    raise TransferExecutionConflictError(outcome["message"])
                return SimpleNamespace(accepted=outcome["accepted"], message=outcome["message"])

        aiqueue.TransferExecutionCommand = StubCommand  # type: ignore[attr-defined]
        from contextlib import asynccontextmanager  # noqa: PLC0415

        @asynccontextmanager
        async def no_async_session() -> Any:
            raise RuntimeError("契约场景不使用异步 Session")
            yield  # pragma: no cover

        self.service = aiqueue.TransferAiQueueService(
            repository=adapter.TransactionalTransferAiQueueRepository(SessionFactory),
            history_repository=TransactionalTransferHistoryRepository(
                sync_session=SessionFactory, async_session=no_async_session),
            execution_repository=StubExecutionRepository(),
            webhook_enabled=lambda: bool(settings.get("webhook")),
        )
        self.aiqueue = aiqueue

    def sql(self, statement: str, **params: Any) -> Any:
        from sqlalchemy import text  # noqa: PLC0415

        with self.sql_session() as session:
            result = session.execute(text(statement), params)
            rows = [dict(row._mapping) for row in result.fetchall()] if result.returns_rows else None
            session.commit()
            return rows

    def reset(self, histories: list[dict[str, Any]]) -> None:
        self.sql("TRUNCATE transferaiqueue, outboxmessage, transferhistory RESTART IDENTITY")
        for row in histories:
            columns = ", ".join(row)
            values = ", ".join(f":{key}" for key in row)
            self.sql(f"INSERT INTO transferhistory ({columns}) VALUES ({values})", **row)

    def advance(self, seconds: float) -> None:
        import datetime as dt  # noqa: PLC0415

        self.now = self.now + dt.timedelta(seconds=seconds)

    def token(self, value: Any) -> Any:
        if isinstance(value, dict) and "token" in value:
            return self.tokens[value["token"] - 1]
        return value

    def tables(self) -> dict[str, Any]:
        queue = self.sql("SELECT * FROM transferaiqueue ORDER BY id")
        outbox = self.sql("SELECT id, event_key, topic, payload_version, payload::text AS payload, status, attempt, "
                          "next_retry_at, lease_until, last_error, created_at, completed_at "
                          "FROM outboxmessage ORDER BY id")
        return {"transferaiqueue": _plain(queue), "outboxmessage": _plain(outbox)}


def _error(error: BaseException) -> dict[str, Any]:
    return {"type": type(error).__name__, "message": str(error)}


def _run_op(harness: _Harness, op: dict[str, Any]) -> Any:  # noqa: PLR0911
    service = harness.service
    kind = op["op"]
    if kind == "advance":
        harness.advance(op["seconds"])
        return None
    if kind == "sql":
        harness.sql(op["sql"])
        return None
    if kind == "set_snapshot":
        harness.snapshots[op["task_id"]] = op["snapshot"]
        return None
    if kind == "enqueue":
        result = service.enqueue(op["history_id"], origin=op.get("origin", "auto"))
        return {"item": result.item.to_dict() if result.item else None, "queued": result.queued,
                "created": result.created, "message": result.message}
    if kind == "list":
        kwargs: dict[str, Any] = {}
        if "statuses" in op:
            kwargs["statuses"] = () if op["statuses"] == ["all"] else tuple(op["statuses"])
        if "since" in op:
            kwargs["since"] = op["since"]
        if "limit" in op:
            kwargs["limit"] = op["limit"]
        return service.list_items(**kwargs)
    if kind == "claim":
        kwargs = {}
        if "owner" in op:
            kwargs["owner"] = op["owner"]
        if "lease_seconds" in op:
            kwargs["lease_seconds"] = op["lease_seconds"]
        return service.claim(op["history_id"], **kwargs)
    if kind == "resolve":
        replan = op.get("replan")
        return service.resolve(
            op["history_id"], claim_token=harness.token(op["claim_token"]), idempotency_key=op["idempotency_key"],
            action=op["action"], note=op.get("note"),
            replan=harness.aiqueue.TransferAiQueueReplan(**replan) if replan else None,
        )
    raise ValueError(kind)


# ---------------------------------------------------------------------------
# 子进程：AI 队列服务
# ---------------------------------------------------------------------------
def child_aiqueue(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    scenarios = []
    for scenario in AIQUEUE_SCENARIOS:
        harness = _Harness(scenario)
        harness.reset(scenario["histories"])
        steps = []
        for op in scenario["ops"]:
            harness.calls = []
            try:
                step: dict[str, Any] = {"result": _plain(_run_op(harness, op))}
            except Exception as error:  # noqa: BLE001
                step = {"error": _error(error)}
            if harness.calls:
                step["calls"] = _plain(harness.calls)
            steps.append(step)
        scenarios.append({**scenario, "steps": steps, "tokens": harness.tokens, **harness.tables()})
    return {"t0": T0, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 子进程：接口
# ---------------------------------------------------------------------------
def child_api(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies.history import get_transfer_ai_queue_service  # noqa: PLC0415
    from app.api.endpoints import transfer as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415

    principals = {
        "admin": SimpleNamespace(id=1, name="admin", is_superuser=True, is_active=True, permissions={}),
        "manager": SimpleNamespace(id=2, name="manager", is_superuser=False, is_active=True,
                                   permissions={"manage": True}),
        "plain": SimpleNamespace(id=3, name="plain", is_superuser=False, is_active=True, permissions={}),
    }

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return principals[request.headers["x-contract-user"]]

    principal.__annotations__ = {"request": Request}
    state: dict[str, Any] = {}

    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/transfer")
    for dep in ("get_current_active_user", "get_current_active_user_async"):
        app.dependency_overrides[getattr(auth_deps, dep)] = principal
    app.dependency_overrides[get_transfer_ai_queue_service] = lambda: state["harness"].service
    client = TestClient(app, raise_server_exceptions=False)

    scenarios = []
    for scenario in API_SCENARIOS:
        harness = _Harness(scenario)
        state["harness"] = harness
        harness.reset(scenario["histories"])
        for seed in scenario["seed"]:
            result = harness.service.enqueue(seed["history_id"], origin=seed["origin"])
            if not result.queued:
                raise SystemExit(f"种子入队失败：{result.message}")
        harness.calls = []
        exchanges = []
        for request in scenario["requests"]:
            harness.calls = []
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "json" in request:
                body = request["json"]
                if isinstance(body, dict):
                    body = {key: harness.token(value) for key, value in body.items()}
                kwargs["content"] = json.dumps(body, ensure_ascii=False).encode()
                kwargs["headers"]["content-type"] = "application/json"
            elif "raw" in request:
                kwargs["content"] = request["raw"].encode()
                kwargs["headers"]["content-type"] = "application/json"
            if "query" in request:
                kwargs["params"] = [tuple(pair) for pair in request["query"]]
            response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
            exchange: dict[str, Any] = {"request": request,
                                        "response": {"status": response.status_code, "json": response.json()}}
            if harness.calls:
                exchange["calls"] = _plain(harness.calls)
            exchanges.append(exchange)
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges,
                          "tokens": harness.tokens, **harness.tables()})
    return {"t0": T0, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 通知用例
# ---------------------------------------------------------------------------
STAGES = ["source_access", "recognition", "planning", "destination_access", "transfer", "overwrite",
          "downloader_cleanup", "execution", "unknown", None, "", "bogus-stage"]

FORMAT_CASES: list[dict[str, Any]] = [
    {"error": "未识别到媒体信息"},
    {"error": None},
    {"error": "  多余   空白\n换行  "},
    {"error": "目标目录不可写", "source_path": "/d/a.mkv", "target_path": "/m/a.mkv", "retry_count": 1,
     "max_retries": 3},
    {"error": "x", "target_path": "/m/a.mkv", "retry_count": 2},
    {"error": "整理计划失败", "stage": "bogus", "action": "自定义动作", "auto_paused": True,
     "retry_count": 3, "max_retries": 3},
    {"error": "", "stage": "overwrite", "source_path": "/d/b.mkv"},
    {"error": 404},
]


def note(**fields: Any) -> dict[str, Any]:
    base = {"media_title": "绝命毒师 (2008)", "season_episode": "S01 E01", "reason": "未识别到媒体信息",
            "history_id": 7, "image": "https://img/p.jpg", "username": "tester"}
    base.update(fields)
    return base


RENDER_CASES: list[list[dict[str, Any]]] = [
    [note()],
    [note(manual_identity=True)],
    [note(history_id=None)],
    [note(history_id=None, manual_identity=True)],
    [note(failure_stage="destination_access", source_path="/d/a.mkv", target_path="/m/a.mkv",
          recovery_action="检查目标存储", retry_count=1, max_retries=3, auto_paused=True)],
    [note(failure_stage="bogus", retry_count=2, max_retries=None, recovery_action="")],
    [note(reason="A", source_path="/d/1.mkv"), note(reason="B", history_id=8, source_path="/d/2.mkv"),
     note(reason="A", history_id=9, source_path="/d/3.mkv"), note(reason="B", history_id=None),
     note(reason="C", history_id=10, source_path="/d/4.mkv", auto_paused=True)],
    [note(history_id=None), note(history_id=0, reason="x")],
    [note(reason="同一原因"), note(reason="同一原因", history_id=8)],
]

BUTTON_CASES: list[dict[str, Any]] = [
    {"history_id": 12, "enabled": True, "status": None},
    {"history_id": 12, "enabled": False, "status": None},
    {"history_id": 12, "enabled": False, "status": "pending"},
    {"history_id": 12, "enabled": True, "status": "claimed"},
    {"history_id": 12, "enabled": True, "status": "resolved"},
    {"history_id": 12, "enabled": False, "status": "manual_review"},
    {"history_id": 12, "enabled": True, "status": "error"},
    {"history_id": 12, "enabled": True, "repository": False},
    {"history_id": None, "enabled": True, "status": None},
    {"history_id": 0, "enabled": True, "status": None},
]

CALLBACK_CASES = ["transfer_retry_12", "transfer_regenerate_7", "transfer_ai_queue_3", "transfer_ai_retry_44",
                  "transfer_retry_", "transfer_retry_1a", "transfer_retry_-1", "transfer_retry_+3",
                  "transfer_ai_queue_transfer_retry_5", "other_12", "transfer_retry_007", ""]

STEP = {"phase": "planning", "kind": "reject", "state": "succeeded"}
TAKEOVER_CASES: list[dict[str, Any]] = [
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": False, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 3, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": None, "error": "未识别到媒体信息"},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "目标目录不可写",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "目标目录不可写",
     "failure_stage": "planning",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "规划失败",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息"},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "manual_review", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 6, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP, STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 3}},
    {"enabled": True, "max": 5, "retry_count": 4, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 4}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5,
                  "steps": [{**STEP, "phase": "execution"}], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5,
                  "steps": [{**STEP, "kind": "transfer"}], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "snapshot": {"state": "failed", "terminal_history_id": 5,
                  "steps": [{**STEP, "state": "failed"}], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "t", "error": "未识别到媒体信息",
     "service": False,
     "snapshot": {"state": "failed", "terminal_history_id": 5, "steps": [STEP], "retry_count": 0}},
    {"enabled": True, "max": 3, "retry_count": 0, "task_id": "", "error": "未识别到媒体信息"},
]

FAILURE_NOTIFICATION_CASES: list[dict[str, Any]] = [
    {"task": {"title_year": "绝命毒师 (2008)", "image": "https://img/p.jpg", "file_name": "a.mkv",
              "path": "/d/a.mkv", "season_episode": "S01 E01", "username": "tester", "task_id": "task-1"},
     "transferinfo": {"message": "未识别到媒体信息"}, "history_id": 7, "retry_count": 1, "max": 3},
    {"task": {"title_year": None, "image": None, "file_name": "b.mkv", "path": "/d/b.mkv",
              "season_episode": None, "username": None, "task_id": None, "has_media": False},
     "transferinfo": {"message": "  目标目录   不可写 ", "target_path": "/m/b.mkv",
                      "failure_stage": "transfer", "recovery_action": "重试", "cleanup_status": "failed",
                      "cleanup_error": "下载器离线"},
     "history_id": None, "manual_identity": True, "auto_paused": True, "max": 5},
    {"task": {"title_year": "", "image": None, "file_name": None, "path": None, "season_episode": "",
              "username": "u", "task_id": "t", "has_fileitem": False},
     "transferinfo": {"message": None}, "history_id": 3, "max": 3},
    {"task": {"title_year": "电影 (2020)", "image": None, "file_name": "c.mkv", "path": "/d/c.mkv",
              "season_episode": "", "username": "u", "task_id": "t", "has_image_method": False},
     "transferinfo": {"message": ""}, "history_id": 4, "max": 3},
]

GROUP_TASKS: list[dict[str, Any]] = [
    {"media": {"media_source": "themoviedb", "media_id": 1396}, "begin_season": 1, "username": "tester",
     "download_hash": "hash", "downloader": "qb", "path": "/d/Show/E01.mkv", "storage": "local",
     "target_storage": "local", "target_path": "/media/tv", "result_dir": {"storage": "local", "path": "/media/tv/Show"}},
    {"media": {"media_source": "douban", "media_id": " 35 "}, "begin_season": None, "username": None,
     "download_hash": None, "downloader": None, "path": "/d/Movie/m.mkv", "storage": "local",
     "target_storage": "local", "target_path": "/media/movie", "result_dir": None},
    {"media": {"media_source": "bogus!", "media_id": "1"}, "task_media": {"media_source": "tmdb", "media_id": "9"},
     "begin_season": 2, "username": "u", "download_hash": None, "downloader": "tr", "path": "/d/x/y.mkv",
     "storage": "local", "target_storage": None, "target_path": None, "result_dir": None},
    {"media": None, "begin_season": None, "username": "", "download_hash": "h2", "downloader": "qb",
     "path": "/d/z.mkv", "storage": "local", "target_storage": "local", "target_path": "/m",
     "result_dir": {"storage": "local", "path": "/m/Z"}},
    {"media": {"media_source": "themoviedb", "media_id": "0"}, "begin_season": None, "username": "u",
     "download_hash": None, "downloader": None, "path": "/z.mkv", "storage": "local",
     "target_storage": "local", "target_path": "/m", "result_dir": None},
    {"media": None, "begin_season": None, "username": "u", "download_hash": "", "downloader": None,
     "path": None, "storage": "local", "target_storage": "local", "target_path": "/m",
     "result_dir": None, "has_fileitem": False},
    {"media": None, "begin_season": 0, "username": "u'q\"", "download_hash": None, "downloader": None,
     "path": "/dir/it's.mkv", "storage": "smb", "target_storage": "local", "target_path": "/m",
     "result_dir": {"storage": None, "path": None}},
]


def success_note(episodes: list[int], files: list[str] | None, total: int | None, *, target: str | None = None,
                 username: str | None = "tester", media_type: str = "电视剧", season: str = "S01",
                 episodes_info: Any = None) -> dict[str, Any]:
    return {"episodes": episodes, "files": files, "total_size": total, "target": target, "username": username,
            "media_type": media_type, "season": season, "episodes_info": episodes_info}


SUCCESS_CASES: list[dict[str, Any]] = [
    {"history_url": "https://mp/history", "notes": [success_note([1], ["/m/S01E01.mkv"], 100)]},
    {"history_url": "https://mp/history", "notes": [
        success_note([1], ["/m/S01E01.mkv"], 100, episodes_info=[{"episode_number": 1}]),
        success_note([3], ["/m/S01E03.mkv", "/m/S01E03.zh.ass"], 101),
        success_note([2, 3], ["/m/S01E02.mkv"], 7),
        success_note([5], [], 9, target="/m/S01E05.mkv")]},
    {"history_url": None, "notes": [success_note([1], ["/m/a.mkv"], 10), success_note([2], ["/m/b.mkv"], 20)]},
    {"history_url": "", "notes": [success_note([1], ["/m/a.mkv"], 10), success_note([2], ["/m/a.mkv"], 30)]},
    {"history_url": "https://mp/history", "notes": [
        success_note([], ["/m/Movie.mkv"], 5, media_type="电影", season=""),
        success_note([], [], None, media_type="电影", season="")]},
    {"history_url": "https://mp/history", "notes": [success_note([], [], 0, season="S02")]},
    {"history_url": "https://mp/history", "notes": [success_note([4, 1, 2], ["/m/x.mkv", "/m/y.mkv", "/m/z.mkv"], 10)]},
]

# 聚合器操作：schedule（分组、通知、是否带事件循环、等待的批次）、release（批次、是否带循环）、
# advance（推进虚拟时间）、fire_all（按登记顺序触发全部定时器，含已取消的）、close。
# 通知 "boom" 会让发送回调抛出异常；``loop`` 为 "broken_soon"/"broken_later" 时对应调用抛出异常。
AGGREGATOR_CASES: list[dict[str, Any]] = [
    {"name": "immediate_without_loop", "ops": [
        {"op": "schedule", "group": "g", "notification": "a"},
        {"op": "schedule", "group": "g", "notification": "b"}]},
    {"name": "debounce_resets_window", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "loop": "main"},
        {"op": "advance", "seconds": 20},
        {"op": "schedule", "group": "g", "notification": "b", "loop": "main"},
        {"op": "schedule", "group": "h", "notification": "x", "loop": "main"},
        {"op": "advance", "seconds": 20},
        {"op": "advance", "seconds": 10},
        {"op": "advance", "seconds": 30}]},
    {"name": "stale_timer_generation_guard", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "loop": "main"},
        {"op": "schedule", "group": "g", "notification": "b", "loop": "main"},
        {"op": "fire_all"},
        {"op": "schedule", "group": "g", "notification": "c", "loop": "main"},
        {"op": "fire_all"}]},
    {"name": "batch_waits_for_release", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "defer": "b1"},
        {"op": "schedule", "group": "g", "notification": "b", "defer": "b2"},
        {"op": "schedule", "group": "g", "notification": "c", "loop": "main"},
        {"op": "advance", "seconds": 60},
        {"op": "release", "batch": "b1"},
        {"op": "release", "batch": "zz"},
        {"op": "release", "batch": "b2"},
        {"op": "schedule", "group": "g", "notification": "d", "defer": "b3"},
        {"op": "release", "batch": "b3", "loop": "main"},
        {"op": "schedule", "group": "g", "notification": "e", "loop": "main"},
        {"op": "advance", "seconds": 30}]},
    {"name": "release_with_loop_then_close", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "defer": "b1", "loop": "main"},
        {"op": "schedule", "group": "h", "notification": "b", "defer": "b1"},
        {"op": "release", "batch": "b1"},
        {"op": "schedule", "group": "k", "notification": "c", "loop": "main"},
        {"op": "schedule", "group": "w", "notification": "d", "defer": "b9"},
        {"op": "close"},
        {"op": "schedule", "group": "g", "notification": "late"},
        {"op": "advance", "seconds": 60},
        {"op": "close"}]},
    {"name": "broken_loops_flush_immediately", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "loop": "broken_soon"},
        {"op": "schedule", "group": "h", "notification": "b", "loop": "broken_later"},
        {"op": "schedule", "group": "k", "notification": "boom"},
        {"op": "schedule", "group": "k", "notification": "after-boom"}]},
    {"name": "manual_flush_generation", "ops": [
        {"op": "schedule", "group": "g", "notification": "a", "loop": "main"},
        {"op": "flush", "group": "g", "generation": 0},
        {"op": "flush", "group": "g", "generation": 1},
        {"op": "flush", "group": "g", "generation": 1},
        {"op": "schedule", "group": "g", "notification": "b", "defer": "b1"},
        {"op": "flush", "group": "g", "generation": 2},
        {"op": "close"}]},
]


def child_notifications(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    from dataclasses import asdict  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app.application import configuration  # noqa: PLC0415
    from app.application.transfer import feedback, notifications  # noqa: PLC0415
    from app.application.transfer.execution import TransferExecutionState  # noqa: PLC0415
    from app.application.transfer.feedback import TransferFailureNotification  # noqa: PLC0415
    from app.chain.transfer import format as format_module  # noqa: PLC0415
    from app.chain.transfer.history import TransferHistoryOwner  # noqa: PLC0415
    from app.chain.transfer.retry import FailedRetryMixin  # noqa: PLC0415
    from app.chain.transfer.settlement import TransferSettlementOwner  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.transfer import TransferInfo  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    state = {"max": 3}
    configuration.configure_transfer_retry_config(
        lambda: configuration.TransferRetryConfig(max_failed_retries=state["max"]))

    labels = [{"stage": stage, "label": feedback.transfer_failure_stage_label(stage)} for stage in STAGES]
    formats = []
    for case in FORMAT_CASES:
        kwargs = {key: value for key, value in case.items() if key != "error"}
        formats.append({**case, "text": feedback.format_transfer_failure_message(case["error"], **kwargs)})

    renders = []
    for group in RENDER_CASES:
        title, text = feedback.render_transfer_failure_notification(
            [TransferFailureNotification(**item) for item in group])
        renders.append({"notifications": group, "title": title, "text": text})

    # 失败通知按钮与失败消息
    def retry_host(case: dict[str, Any]) -> Any:
        repository = None
        if case.get("repository", True):
            def get_by_history(history_id: int) -> Any:
                if case.get("status") == "error":
                    raise RuntimeError("db down")
                status = case.get("status")
                return SimpleNamespace(status=status) if status else None
            repository = SimpleNamespace(get_by_history=get_by_history)
        host = SimpleNamespace(transfer_ai_queue_repository=repository,
                               runtime_config=SimpleNamespace(transfer_ai_queue_enable=case["enabled"],
                                                              history_url="https://mp/history"))
        return host

    buttons = []
    for case in BUTTON_CASES:
        host = retry_host(case)
        buttons.append({**case, "buttons": FailedRetryMixin.build_failed_transfer_buttons(host, case["history_id"])})

    failure_messages = []
    for index, group in enumerate(RENDER_CASES):
        case = BUTTON_CASES[index % len(BUTTON_CASES)]
        host = retry_host(case)
        sent: list[Any] = []
        host.build_failed_transfer_buttons = lambda history_id, host=host: FailedRetryMixin.build_failed_transfer_buttons(
            host, history_id)
        host.post_message = sent.append
        TransferSettlementOwner._send_transfer_failure_notifications(
            host, [TransferFailureNotification(**item) for item in group])
        message = sent[0]
        failure_messages.append({
            "notifications": group, "queue": {k: v for k, v in case.items() if k != "history_id"},
            "message": {"mtype": message.mtype.value, "title": message.title, "text": message.text,
                        "image": message.image, "username": message.username, "link": message.link,
                        "buttons": message.buttons},
        })

    callbacks = [{"data": data, "parsed": list(FailedRetryMixin.parse_failed_transfer_callback(data) or []) or None}
                 for data in CALLBACK_CASES]

    takeovers = []
    for case in TAKEOVER_CASES:
        state["max"] = case["max"]
        enqueued: list[Any] = []
        reads: list[str] = []

        def get_snapshot(*, task_id: str, case: dict[str, Any] = case, reads: list[str] = reads) -> Any:
            reads.append(task_id)
            snap = case.get("snapshot")
            if snap is None:
                return None
            return SimpleNamespace(
                state=TransferExecutionState(snap["state"]), terminal_history_id=snap["terminal_history_id"],
                retry_count=snap["retry_count"],
                steps=[SimpleNamespace(phase=s["phase"], kind=s["kind"], state=SimpleNamespace(value=s["state"]))
                       for s in snap["steps"]])

        service = SimpleNamespace(enqueue=lambda history_id, origin, enqueued=enqueued: (
            enqueued.append({"history_id": history_id, "origin": origin}) or SimpleNamespace(message="ok")))
        host = SimpleNamespace(
            runtime_config=SimpleNamespace(transfer_ai_queue_enable=case["enabled"]),
            transfer_execution_repository=SimpleNamespace(get_snapshot=get_snapshot),
            _transfer_ai_queue_service=(lambda service=service: service) if case.get("service", True) else (
                lambda: None),
        )
        FailedRetryMixin._maybe_take_over_failed_transfer(
            host, history_id=5, task_id=case["task_id"], error=case["error"],
            failure_stage=case.get("failure_stage"), retry_count=case["retry_count"], username="u")
        takeovers.append({**case, "snapshot_reads": reads, "enqueued": enqueued})
    state["max"] = 3

    failure_notifications = []
    for case in FAILURE_NOTIFICATION_CASES:
        state["max"] = case["max"]
        t = case["task"]
        mediainfo = None
        if t.get("has_media", True):
            mediainfo = SimpleNamespace(title_year=t["title_year"])
            if t.get("has_image_method", True):
                mediainfo.get_message_image = lambda image=t["image"]: image
        fileitem = FileItem(storage="local", path=t["path"], name=t["file_name"]) if t.get(
            "has_fileitem", True) else None
        task = SimpleNamespace(mediainfo=mediainfo, fileitem=fileitem,
                               meta=SimpleNamespace(season_episode=t["season_episode"]),
                               username=t["username"], admission_task_id=t["task_id"])
        info = case["transferinfo"]
        transferinfo = TransferInfo(
            message=info.get("message"),
            target_item=FileItem(storage="local", path=info["target_path"]) if info.get("target_path") else None,
            failure_stage=info.get("failure_stage"), recovery_action=info.get("recovery_action"),
            cleanup_status=info.get("cleanup_status"), cleanup_error=info.get("cleanup_error"))
        built = format_module.build_failure_notification(
            task, transferinfo, case["history_id"], manual_identity=case.get("manual_identity", False),
            retry_count=case.get("retry_count"), auto_paused=case.get("auto_paused", False))
        failure_notifications.append({**case, "notification": asdict(built)})
    state["max"] = 3

    def group_task(case: dict[str, Any]) -> Any:
        media = case["media"]
        task_media = case.get("task_media") or {}
        fileitem = FileItem(storage=case["storage"], path=case["path"]) if case.get("has_fileitem", True) else None
        return SimpleNamespace(
            mediainfo=SimpleNamespace(**media) if media is not None else None,
            media_source=task_media.get("media_source"), media_id=task_media.get("media_id"),
            meta=SimpleNamespace(begin_season=case["begin_season"]), username=case["username"],
            download_hash=case["download_hash"], downloader=case["downloader"], fileitem=fileitem,
            target_storage=case["target_storage"],
            target_path=Path(case["target_path"]) if case["target_path"] is not None else None)

    group_keys = []
    for case in GROUP_TASKS:
        task = group_task(case)
        result_dir = case["result_dir"]
        result = TransferInfo(target_diritem=FileItem(storage=result_dir["storage"] or "local",
                                                      path=result_dir["path"]) if result_dir else None)
        if result_dir and result_dir["storage"] is None:
            result.target_diritem.storage = None
        failure = notifications.build_transfer_failure_group_key(task)
        try:
            success: Any = notifications.build_transfer_success_group_key(task, result)
        except Exception as error:  # noqa: BLE001
            success = {"error": _error(error)}
        group_keys.append({**case, "failure": failure, "success": success})

    successes = []
    for case in SUCCESS_CASES:
        sent = []
        host = SimpleNamespace(runtime_config=SimpleNamespace(history_url=case["history_url"]),
                               send_transfer_message=lambda **kwargs: sent.append(kwargs))
        items = []
        for raw in case["notes"]:
            meta = SimpleNamespace(episode_list=list(raw["episodes"]), season=raw["season"], tag="meta")
            media = SimpleNamespace(type=MediaType(raw["media_type"]), tag="media")
            info = TransferInfo(
                file_list_new=raw["files"], total_size=raw["total_size"], transfer_type="link",
                target_item=FileItem(storage="local", path=raw["target"]) if raw["target"] else None)
            items.append(notifications.TransferSuccessNotification(
                meta=meta, mediainfo=media, transferinfo=info, episodes_info=raw["episodes_info"],
                username=raw["username"]))
        TransferHistoryOwner._send_transfer_success_notifications(host, items)
        call = sent[0]
        merged = call["transferinfo"]
        successes.append({**case, "sent": {
            "file_list_new": merged.file_list_new, "file_count": merged.file_count, "total_size": merged.total_size,
            "season_episode": call["season_episode"], "episodes_info": call["episodes_info"],
            "username": call["username"], "buttons": call["buttons"],
            "first_meta": call["meta"] is items[0].meta, "first_media": call["mediainfo"] is items[0].mediainfo,
        }})

    aggregators = [_run_aggregator(notifications, case) for case in AGGREGATOR_CASES]
    return {
        "debounce_seconds": notifications.TransferNotificationAggregator.NOTIFICATION_DEBOUNCE_SECONDS,
        "labels": labels, "format_message": formats, "render": renders, "buttons": buttons,
        "failure_messages": failure_messages, "callbacks": callbacks, "takeover": takeovers,
        "failure_notifications": failure_notifications, "group_keys": group_keys, "success": successes,
        "aggregator": aggregators,
    }


def _run_aggregator(notifications: Any, case: dict[str, Any]) -> dict[str, Any]:
    class Timer:
        def __init__(self, deadline: float, callback: Any, args: tuple[Any, ...]) -> None:
            self.deadline, self.callback, self.args, self.cancelled = deadline, callback, args, False

        def cancel(self) -> None:
            self.cancelled = True

    class Loop:
        def __init__(self, broken: str | None = None) -> None:
            self.broken = broken

        def call_soon_threadsafe(self, callback: Any, *args: Any) -> None:
            if self.broken == "broken_soon":
                raise RuntimeError("event loop is closed")
            callback(*args)

        def call_later(self, delay: float, callback: Any, *args: Any) -> Any:
            if self.broken == "broken_later":
                raise RuntimeError("event loop is closed")
            timer = Timer(clock["now"] + delay, callback, args)
            timers.append(timer)
            return timer

    clock = {"now": 0.0}
    timers: list[Timer] = []
    loops = {"main": Loop(), "broken_soon": Loop("broken_soon"), "broken_later": Loop("broken_later")}
    deliveries: list[dict[str, Any]] = []
    aggregator = notifications.TransferNotificationAggregator()
    steps = []
    for index, op in enumerate(case["ops"]):
        def callback(items: list[str], index: int = index) -> None:
            deliveries.append({"op": index, "notifications": list(items)})
            if "boom" in items:
                raise RuntimeError("send failed")

        step: dict[str, Any] = {}
        try:
            kind = op["op"]
            if kind == "schedule":
                aggregator.schedule(group_key=op["group"], notification=op["notification"], callback=callback,
                                    loop=loops[op["loop"]] if op.get("loop") else None,
                                    defer_until=op.get("defer"))
            elif kind == "release":
                aggregator.release_batch(op["batch"], loop=loops[op["loop"]] if op.get("loop") else None)
            elif kind == "advance":
                clock["now"] += op["seconds"]
                for timer in list(timers):
                    if timer.deadline <= clock["now"] and not timer.cancelled:
                        timer.callback(*timer.args)
            elif kind == "fire_all":
                for timer in list(timers):
                    timer.callback(*timer.args)
            elif kind == "flush":
                aggregator.flush(op["group"], op["generation"], callback)
            elif kind == "close":
                aggregator.close()
        except Exception as error:  # noqa: BLE001
            step["error"] = _error(error)
        step["pending_timers"] = sum(1 for t in timers if not t.cancelled and t.deadline > clock["now"])
        steps.append(step)
    return {**case, "steps": steps, "deliveries": deliveries}


# ---------------------------------------------------------------------------
# Outbox 主题
# ---------------------------------------------------------------------------
FAILED_PAYLOAD = {
    "fileitem": {"storage": "local", "type": "file", "path": "/d/Show.S01E01.mkv", "name": "Show.S01E01.mkv",
                 "basename": "Show.S01E01", "extension": "mkv", "size": 1024, "modify_time": 1.5},
    "meta": {"name": "Show", "year": "2026", "season_episode": "S01 E01", "begin_season": 1},
    "mediainfo": {"title": "节目", "year": "2026", "type": "电视剧", "tmdb_id": 9, "douban_id": "3",
                  "overview": "很长的简介"},
    "transferinfo": {"success": False, "message": "未识别到媒体信息", "failure_stage": "recognition",
                     "file_list": ["/d/Show.S01E01.mkv"]},
    "downloader": "qbittorrent", "download_hash": "abc", "transfer_history_id": 5,
}

FANOUT_CASES: list[dict[str, Any]] = [
    {"event_type": event_type, "event_key": f"{topic}:k1", "handler_ids": ids, "webhook": webhook,
     "payload": FAILED_PAYLOAD}
    for event_type, topic in (("transfer.complete", "transfer.completed"), ("transfer.failed", "transfer.failed"),
                              ("transfer.subtitle.complete", "transfer.subtitle.completed"),
                              ("transfer.subtitle.failed", "transfer.subtitle.failed"),
                              ("transfer.audio.complete", "transfer.audio.completed"),
                              ("transfer.audio.failed", "transfer.audio.failed"))
    for ids, webhook in ((["plugin.A.handler", "module.notify"], True), ([], False), ([], True))
]

WEBHOOK_DATA_CASES: list[dict[str, Any]] = [
    FAILED_PAYLOAD,
    {},
    {"fileitem": "x", "meta": None, "mediainfo": [1], "transferinfo": 5, "cookie": "secret"},
    {"meta": {"name": "名字", "year": 2020}, "mediainfo": {"title": "", "year": None, "type": 1}},
    {"mediainfo": {"title": None, "type": None, "tmdb_id": 0}, "meta": {"name": None}, "transfer_history_id": None,
     "transferinfo": {"message": None}},
    {"mediainfo": {"type": "电影", "year": "", "douban_id": "1"}, "meta": {"year": "1999", "season_episode": ""}},
]

DELIVERY_CASES: list[dict[str, Any]] = [
    {"settings": {}, "status": 200},
    {"settings": {"TRANSFER_WEBHOOK_URL": "   "}, "status": 200},
    {"settings": {"TRANSFER_WEBHOOK_URL": " https://hook.example/in ", "TRANSFER_WEBHOOK_SECRET": " s3cret "},
     "status": 204},
    {"settings": {"TRANSFER_WEBHOOK_URL": "https://hook.example/in", "TRANSFER_WEBHOOK_SECRET": "  "},
     "status": 200},
    {"settings": {"TRANSFER_WEBHOOK_URL": "https://hook.example/in"}, "status": 500},
    {"settings": {"TRANSFER_WEBHOOK_URL": "https://hook.example/in"}, "status": 302},
    {"settings": {"TRANSFER_WEBHOOK_URL": "https://hook.example/in"}, "raise": "Timeout"},
    {"settings": {"TRANSFER_WEBHOOK_URL": "https://hook.example/in"}, "raise": "ConnectionError"},
]

DELIVERY_PAYLOADS: list[dict[str, Any]] = [
    {"event": "transfer.failed", "delivery_id": "transfer.failed:k1", "occurred_at": "2026-12-01T08:00:00.000000+00:00",
     "data": {"history_id": 5, "media": {"title": "节目"}}, "idempotency_key": "webhook:transfer.failed:k1"},
    {"event": "transfer.ai_queue.enqueued", "delivery_id": "d", "occurred_at": None, "data": {}},
]


def child_outbox(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    import datetime as dt  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    import requests  # noqa: PLC0415

    import app.application.transfer.aiqueue as aiqueue  # noqa: PLC0415
    import app.application.webhook as webhook  # noqa: PLC0415
    from app.application.outbox import ClaimedOutboxMessage  # noqa: PLC0415
    from app.schemas.types import EventType  # noqa: PLC0415
    from app.startup.composition import outbox as composition  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(T0)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: D102
            return fixed if tz is not None else fixed.replace(tzinfo=None)

    aiqueue.datetime = FixedDatetime  # type: ignore[attr-defined]
    composition.datetime = FixedDatetime  # type: ignore[attr-defined]

    class CaptureStore:
        def __init__(self) -> None:
            self.calls: list[Any] = []

        def stage_fanout(self, message: Any, intents: tuple[Any, ...], now: Any) -> None:
            self.calls.append({"message_id": message.message_id, "attempt": message.attempt, "now": now.isoformat(),
                               "intents": [{"event_key": i.event_key, "topic": i.topic, "payload": i.payload,
                                            "payload_version": i.payload_version} for i in intents]})

    fanout = []
    for case in FANOUT_CASES:
        store = CaptureStore()
        composition.EventManager = lambda case=case: SimpleNamespace(  # type: ignore[attr-defined]
            broadcast_handler_ids=lambda _event_type: list(case["handler_ids"]))
        composition.SqlAlchemyOutboxDispatchStore = lambda _factory, store=store: store  # type: ignore[attr-defined]
        composition.webhook_configured = lambda case=case: case["webhook"]  # type: ignore[attr-defined]
        message = ClaimedOutboxMessage(message_id=7, event_key=case["event_key"], topic="x",
                                       payload=json.loads(json.dumps(case["payload"])), payload_version=1, attempt=2)
        composition._stage_event_handlers(EventType(case["event_type"]), message)
        fanout.append({**case, "staged": store.calls})

    topics = sorted(key for key in _handler_topics(composition) if key.startswith(("transfer.", "webhook.")))

    webhook_data = [{"payload": case, "data": aiqueue.transfer_failed_webhook_data(case)}
                    for case in WEBHOOK_DATA_CASES]

    webhook.time = SimpleNamespace(time=lambda: DELIVERY_NOW + 0.75)  # type: ignore[attr-defined]
    deliveries = []
    for case in DELIVERY_CASES:
        for body in DELIVERY_PAYLOADS:
            webhook.get_runtime_setting = lambda key, case=case: case["settings"].get(key)  # type: ignore[attr-defined]
            posted: list[Any] = []

            def post(url: str, data: bytes, headers: dict[str, str], *, timeout: float, case: dict[str, Any] = case,
                     posted: list[Any] = posted) -> int:
                posted.append({"url": url, "body": data.decode("utf-8"), "headers": [[k, v] for k, v in headers.items()],
                               "timeout": timeout})
                if case.get("raise") == "Timeout":
                    raise requests.exceptions.Timeout("timed out https://hook.example/in")
                if case.get("raise") == "ConnectionError":
                    raise requests.exceptions.ConnectionError("refused https://hook.example/in")
                return case["status"]

            composition.post_webhook = post  # type: ignore[attr-defined]
            message = ClaimedOutboxMessage(message_id=1, event_key="webhook:x", topic="webhook.delivery",
                                           payload=json.loads(json.dumps(body)), payload_version=1, attempt=1)
            try:
                composition._dispatch_webhook(message)
                outcome: dict[str, Any] = {"ok": True}
            except Exception as error:  # noqa: BLE001
                outcome = {"error": _error(error)}
            deliveries.append({**case, "payload": body, "requests": posted, "outcome": outcome})
    return {"t0": T0, "delivery_now": DELIVERY_NOW, "handled_topics": topics, "fanout": fanout,
            "webhook_data": webhook_data, "delivery": deliveries}


# ---------------------------------------------------------------------------
# results：整理终态的 transfer.* 结果事件
# ---------------------------------------------------------------------------
RESULT_ROOT = "/srv/mp48"
RESULT_TASK_ID = "task-47"
# 执行契约把易变字段写为 ``<masked>``；这里替换为固定值，两端读取同一份输入。
RESULT_MASKED = {"modify_time": 1767225700.5, "fileid": "fid-48"}
# 在执行契约场景的源文件上替换扩展名（``...`` 表示保持源文件），覆盖字幕、音轨、非媒体文件、无目标文件，
# 以及目录源不是蓝光目录的情形；``bluray`` 是蓝光目录判定（``StorageChain.is_bluray_folder``）的替身结果。
RESULT_VARIANTS: list[tuple[str, str, Any, dict[str, Any], dict[str, Any]]] = [
    ("movie_copy", "subtitle", "srt", {}, {}),
    ("movie_copy", "audio", "FLAC", {}, {}),
    ("movie_copy", "other", "nfo", {}, {}),
    ("movie_copy", "no_extension", None, {}, {}),
    ("movie_copy", "no_target", ..., {"target_item": None}, {}),
    ("overwrite_never_failed", "subtitle", "ass", {}, {}),
    ("overwrite_never_failed", "audio", "mka", {}, {}),
    ("overwrite_never_failed", "other", "txt", {}, {}),
    ("overwrite_never_declined", "subtitle", "srt", {}, {}),
    ("latest_removes_versions", "not_bluray", ..., {}, {"bluray": False}),
    ("tv_extra_overwritten", "not_bluray", ..., {}, {"bluray": False}),
]


def _result_inputs(value: Any, key: str | None = None) -> Any:
    if value == "<masked>":
        return RESULT_MASKED[key or ""]
    if isinstance(value, dict):
        return {k: _result_inputs(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [_result_inputs(item, key) for item in value]
    if isinstance(value, str):
        return value.replace("<ROOT>", RESULT_ROOT)
    return value


def _with_extension(item: dict[str, Any], extension: str | None) -> dict[str, Any]:
    item = dict(item)
    stem = item["basename"]
    name = f"{stem}.{extension}" if extension else stem
    item["extension"] = extension
    item["name"] = name
    item["path"] = item["path"].rsplit("/", 1)[0] + "/" + name
    return item


def _result_cases() -> list[dict[str, Any]]:
    """
    从执行契约（``contracts/transfer_execution/scenarios.json``）取每次已结算的执行回合作为输入。
    """
    document = json.loads((SCRIPTS.parent / "contracts" / "transfer_execution" / "scenarios.json")
                          .read_text(encoding="utf-8"))
    cases: list[dict[str, Any]] = []
    for scenario in document["scenarios"]:
        rounds = [r for r in scenario["rounds"] if r.get("op") == "run" and "settlement" in r]
        for index, run in enumerate(rounds):
            info = run["transferinfo"]
            declined = run["overwrite_declined"]
            cases.append(_result_inputs({
                "name": scenario["name"] if len(rounds) == 1 else f"{scenario['name']}#{index}",
                "checkpoint": scenario["checkpoint"],
                "fileitem": scenario["planning_input"]["source_fileitem"],
                "transferinfo": info,
                "overwrite_declined": declined,
                "task_id": RESULT_TASK_ID,
                "history_id": run["settlement"]["history_id"],
                "settlement_revision": run["settlement"]["settlement_revision"],
                "outcome": "succeeded" if info["success"] or declined else "failed",
                "bluray": scenario["planning_input"]["source_fileitem"]["type"] == "dir",
            }))
    by_name = {case["name"]: case for case in cases}
    for base, label, extension, info_overrides, case_overrides in RESULT_VARIANTS:
        case = json.loads(json.dumps(by_name[base]))
        case["name"] = f"{base}:{label}"
        if extension is not ...:
            case["fileitem"] = _with_extension(case["fileitem"], extension)
        case["transferinfo"].update(info_overrides)
        case.update(case_overrides)
        cases.append(case)
    return cases


def child_results(payload: dict[str, Any]) -> Any:
    """
    真实 ``restore_planned_task``、``_durable_transfer_event``、``_transfer_result_payload``、
    ``transfer_result_event_key`` 与 ``snapshot_transfer_result``，按 ``__default_callback`` 的规则选择主题。
    """
    _bootstrap(payload["python_repo"])
    from app.application.chain.events import (  # noqa: PLC0415
        TransferResultSettlement,
        snapshot_transfer_result,
        transfer_result_event_key,
    )
    from app.application.transfer.workflow import TransferPlanCheckpoint, TransferTask  # noqa: PLC0415
    from app.chain.transfer.checkpoint import restore_planned_task  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.transfer import TransferInfo  # noqa: PLC0415

    import app.chain.transfer.filter as transfer_filter  # noqa: PLC0415

    current: dict[str, Any] = {}

    class _StorageChain:
        """蓝光目录判定替身：结果取自用例输入，不访问存储。"""

        @staticmethod
        def is_bluray_folder(fileitem: Any) -> bool:
            return bool(fileitem and fileitem.type == "dir" and current["bluray"])

    transfer_filter.StorageChain = _StorageChain  # type: ignore[attr-defined, misc]
    chain = object.__new__(TransferChain)
    chain._media_exts = tuple(settings.RMT_MEDIAEXT)  # noqa: SLF001
    chain._subtitle_exts = tuple(settings.RMT_SUBEXT)  # noqa: SLF001
    chain._audio_exts = tuple(settings.RMT_AUDIOEXT)  # noqa: SLF001
    out = []
    for case in _result_cases():
        current["bluray"] = case["bluray"]
        checkpoint = TransferPlanCheckpoint.from_payload(json.loads(json.dumps(case["checkpoint"])))
        options = checkpoint.planning_input.options
        task = TransferTask(fileitem=FileItem.model_validate(case["fileitem"]),
                            downloader=options.get("downloader"), download_hash=options.get("download_hash"),
                            username=options.get("username"), background=True)
        task.bind_planning_input(checkpoint.planning_input)
        task.bind_plan_checkpoint(checkpoint)
        restore_planned_task(task, restore_meta=TransferChain._TransferChain__restore_meta_snapshot,  # noqa: SLF001
                             restore_media=TransferChain._TransferChain__restore_mediainfo_snapshot)  # noqa: SLF001
        task.fileitem = FileItem.model_validate(case["fileitem"])
        info = TransferInfo.model_validate(case["transferinfo"])
        if not info.success and case["overwrite_declined"]:
            durable = None
        elif info.success:
            durable = chain._durable_transfer_event(task, success=True) if info.target_item is not None else None  # noqa: SLF001
        else:
            durable = chain._durable_transfer_event(task, success=False)  # noqa: SLF001
        expected: dict[str, Any] = {"topic": None, "event_key": None, "payload": None}
        if durable is not None:
            settlement = TransferResultSettlement(
                task_id=case["task_id"], lease_token="lease", execution_fingerprint="0" * 64,
                outcome=case["outcome"], error=None if case["outcome"] == "succeeded" else "整理失败")
            key = transfer_result_event_key(durable[0], case["history_id"], settlement=settlement,
                                            settlement_revision=case["settlement_revision"])
            event_payload = TransferChain._transfer_result_payload(task, info)  # noqa: SLF001
            event_payload["transfer_history_id"] = case["history_id"]
            event_payload["idempotency_key"] = key
            expected = {"topic": durable[0], "event_key": key, "payload": snapshot_transfer_result(event_payload)}
        out.append({**case, "expected": expected})
    return {"extensions": {"media": list(settings.RMT_MEDIAEXT), "subtitle": list(settings.RMT_SUBEXT),
                           "audio": list(settings.RMT_AUDIOEXT)}, "cases": _plain(out)}


def _handler_topics(composition: Any) -> list[str]:
    saved = composition.validate_durable_event_handlers
    composition.validate_durable_event_handlers = lambda handlers: None
    try:
        return list(composition.build_outbox_handlers())
    finally:
        composition.validate_durable_event_handlers = saved


CHILDREN: dict[str, Any] = {"aiqueue": child_aiqueue, "api": child_api, "notifications": child_notifications,
                             "outbox": child_outbox, "results": child_results}


# ---------------------------------------------------------------------------
# 一次性数据库与子进程
# ---------------------------------------------------------------------------
def _pg_env(pg_url: str, database: str) -> dict[str, str]:
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": database}


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    """建一次性库并按基线结构建表，执行 ``func(库名)`` 后删除。"""
    import psycopg  # noqa: PLC0415

    name = f"{prefix}_followup_{secrets.token_hex(4)}"
    with psycopg.connect(pg_url, autocommit=True) as conn:
        conn.execute(f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
        with psycopg.connect(target, autocommit=True) as conn:
            conn.execute(baseline)
        return func(name)
    finally:
        with psycopg.connect(pg_url, autocommit=True) as conn:
            conn.execute(f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


def _run_child(mode: str, python_repo: str, extra_env: dict[str, str] | None = None) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpfollow-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **(extra_env or {})}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo}), env=env, cwd=tmp, capture_output=True, text=True,
            check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-8000:]}")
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


NOTIFICATION_SECTIONS = ("labels", "format_message", "render", "buttons", "failure_messages", "callbacks", "takeover",
                         "failure_notifications", "group_keys", "success", "aggregator")
OUTBOX_SECTIONS = ("fanout", "webhook_data", "delivery")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 管理连接，只用来建删一次性库")
    parser.add_argument("--pg-prefix", default="mpfollowup")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)

    def database_children(name: str) -> tuple[Any, Any]:
        env = _pg_env(args.pg_url, name)
        return _run_child("aiqueue", python_repo, env), _run_child("api", python_repo, env)

    aiqueue, api_doc = _with_database(args.pg_url, args.pg_prefix, database_children)
    notes = _run_child("notifications", python_repo)
    outbox = _run_child("outbox", python_repo)
    results = _run_child("results", python_repo)

    steps = sum(len(sc["steps"]) for sc in aiqueue["scenarios"])
    _write(output / "aiqueue.json", {"meta": _meta(python_repo, ("SQLAlchemy",), {
        "scenarios": len(aiqueue["scenarios"]), "steps": steps}), **aiqueue})
    requests = sum(len(sc["exchanges"]) for sc in api_doc["scenarios"])
    _write(output / "api.json", {"meta": _meta(python_repo, ("fastapi", "starlette", "pydantic", "SQLAlchemy"), {
        "scenarios": len(api_doc["scenarios"]), "requests": requests}), **api_doc})
    note_counts = {key: len(notes[key]) for key in NOTIFICATION_SECTIONS}
    _write(output / "notifications.json", {"meta": _meta(python_repo, ("pydantic",), {"counts": note_counts}),
                                           **notes})
    outbox_counts = {key: len(outbox[key]) for key in OUTBOX_SECTIONS}
    _write(output / "outbox.json", {"meta": _meta(python_repo, ("requests",), {"counts": outbox_counts}), **outbox})
    topics = sum(1 for case in results["cases"] if case["expected"]["topic"])
    _write(output / "results.json", {"meta": _meta(python_repo, ("pydantic",), {
        "cases": len(results["cases"]), "events": topics}), **results})
    print(f"AI 队列 {len(aiqueue['scenarios'])} 个场景（{steps} 步），接口 {len(api_doc['scenarios'])} 个场景"
          f"（{requests} 个请求），通知 {sum(note_counts.values())} 例，Outbox {sum(outbox_counts.values())} 例，"
          f"结果事件 {len(results['cases'])} 例，"
          f"已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
