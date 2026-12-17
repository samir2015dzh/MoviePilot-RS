#!/usr/bin/env python3
"""
从 Python 版导出整理仓储层与整理历史契约（工单 #45；重新规划场景 #46）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_history_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/history \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres

输出：

- ``repository.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上，用真实的
  SQLAlchemy 模型类方法、``*Oper`` 与事务适配器执行操作序列。每个场景先清空七张表（``transferhistory``、
  ``downloadhistory``、``downloadfiles``、``transferpending``、``transferexecutionstep``、
  ``transfersettlementreceipt``、``transferaiqueue``）并写入种子行，再依次执行操作，记录每步结果（记录以主键
  表示，异常记为类别与文案），最后记录七张表的行原文（全部列按 ``::text`` 读出，JSON 列保留原始文本）。
  另含失败阶段识别与清理状态投影的纯函数样例。
- ``api.json``：``TestClient`` 驱动只挂载 ``/api/v1/history`` 与 ``/api/v1/dashboard`` 的 FastAPI 应用（异常
  处理器与生产相同）。依赖装配与启动组合根相同（真实同步/异步会话、``TransactionalTransferHistoryRepository``、
  ``TransactionalTransferExecutionRepository``、登记短事务与本地文件探针），文件操作走真实
  ``FileManagerModule`` 本地存储；认证依赖换成按 ``x-contract-user`` 取主体。每个场景在临时目录下建文件树，
  地址在输出中替换为 ``<ROOT>``，文件时间与标识替换为 ``<masked>``。重新规划场景（#46）的种子任务带 ``$replan`` 规格，
  在子进程里用真实规划/检查点模型与操作身份函数展开为冻结拒绝计划、步骤与执行检查点，展开后的种子写入输出。

时钟固定为 ``FIXED_NOW``（时区 Asia/Shanghai）：历史 ``date``、统计窗口、租约时间、AI 队列时间与登记审计
时间均取该值；AI 队列认领令牌按调用顺序编号。每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需
项），一次性库名随机、用完即删，临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit, urlunsplit

GENERATOR = "scripts/export_history_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent
FIXED_NOW = "2026-12-10T08:00:00+00:00"
ROOT = "<ROOT>"
MASK = "<masked>"
TABLES = ("transferhistory", "downloadhistory", "downloadfiles", "transferpending", "transferexecutionstep",
          "transfersettlementreceipt", "transferaiqueue")

MOVIE = "电影"
TV = "电视剧"
TMDB = "themoviedb"

# 固定时钟下的常用时间文本（宿主本地 = UTC+8）。
LOCAL_NOW = "2026-12-10 16:00:00"
LEASE_NOW = "2026-12-10 08:00:00.000000"
LEASE_PAST = "2026-12-10 07:59:00.000000"
LEASE_FUTURE = "2026-12-10 08:10:00.000000"
PLANNING = {"schema_version": 1, "storage": "local", "meta": {"title": "x"}}


def th(row_id: int, src: str, **cols: Any) -> dict[str, Any]:
    """``transferhistory`` 种子行。"""
    return {"id": row_id, "src": src, "src_storage": "local", "status": True, "date": "2026-12-01 10:00:00",
            "files": [], **cols}


def dh(row_id: int, path: str, **cols: Any) -> dict[str, Any]:
    """``downloadhistory`` 种子行。"""
    return {"id": row_id, "path": path, "type": MOVIE, "title": f"下载{row_id}", "date": "2026-12-01 10:00:00",
            **cols}


def df(row_id: int, fullpath: str, **cols: Any) -> dict[str, Any]:
    """``downloadfiles`` 种子行。"""
    return {"id": row_id, "fullpath": fullpath, "state": 1, **cols}


def tp(row_id: int, task_id: str, src_path: str, **cols: Any) -> dict[str, Any]:
    """``transferpending`` 种子行。"""
    return {"id": row_id, "task_id": task_id, "storage": "local", "src_path": src_path, "state": "accepted",
            "created_at": "2026-12-10 07:00:00.000000", "updated_at": "2026-12-10 15:00:00", "input_version": 1,
            "planning_input": PLANNING, "input_fingerprint": "fp-" + task_id, "attempt_count": 0,
            "execution_state": "not_started", "retry_generation": 0, "retry_count": 0, "settlement_revision": 0,
            "manual_review_revision": 0, **cols}


def ts(row_id: int, task_id: str, ordinal: int, **cols: Any) -> dict[str, Any]:
    """``transferexecutionstep`` 种子行。"""
    return {"id": row_id, "task_id": task_id, "operation_id": f"op-{task_id}-{ordinal}",
            "checkpoint_fingerprint": "cp-" + task_id, "ordinal": ordinal, "phase": "planning", "kind": "reject",
            "state": "succeeded", "attempt_count": 1, "intent_version": 1, "intent_payload": {"kind": "reject"},
            "prepared_at": "2026-12-10 07:00:00.000000", "updated_at": "2026-12-10 15:00:00", **cols}


def rp(row_id: int, **spec: Any) -> dict[str, Any]:
    """重新规划用的失败任务：``$replan`` 规格在 API 子进程里用真实模型展开为冻结的零步骤拒绝计划、
    唯一的 ``planning/reject`` 步骤与（可选的）执行检查点，展开结果写回场景种子。"""
    task_id = f"p{row_id}"
    cols = spec.pop("cols", {})
    return {**tp(row_id, task_id, f"/dl/p{row_id}.mkv", state="planned", execution_state="failed",
                 settlement_revision=1, terminal_history_id=row_id, retry_count=1, last_error="未识别到媒体信息"),
            **cols, "$replan": spec}


AUTH_VALID = {"history_id": 2, "settlement_revision": 1, "expires_at": "2026-12-10 08:30:00.000000"}
REPLAN_META = {"name": "修正", "title": "Fix.2024.S02E05.mkv", "type": "电视剧", "begin_season": 2,
               "end_season": None, "total_season": 1, "begin_episode": 5, "end_episode": None, "total_episode": 1,
               "year": "2024"}
# 历史行的差异（键为历史/任务序号）。
REPLAN_HISTORY: dict[int, dict[str, Any]] = {
    2: {"failure_stage": None, "retry_count": 3},
    3: {"retry_count": 3},
    4: {"auto_paused": True},
    5: {"failure_stage": "transfer"},
    6: {"failure_stage": None},
}
# 任务规格：``error`` 拒绝原因、``meta`` 规划输入元数据、``execution`` 执行检查点形态、``step`` 步骤改动、
# ``cols`` 直接覆盖的列、``checkpoint`` 检查点列改动。
REPLAN_TASKS: dict[int, dict[str, Any]] = {
    1: {"execution": "valid"},
    2: {"cols": {"manual_identity_authorization": AUTH_VALID, "retry_count": 2}},
    3: {"cols": {"retry_count": 0}},
    4: {"cols": {"manual_identity_authorization": {**AUTH_VALID, "history_id": 4,
                                                    "expires_at": "2026-12-10 07:00:00.000000"}}},
    5: {},
    6: {"error": "目标目录不可写"},
    7: {"cols": {"execution_state": "manual_review"}},
    8: {"cols": {"terminal_history_id": 1}},
    9: {"checkpoint": "corrupt"},
    10: {"checkpoint": "version"},
    11: {"cols": {"state": "accepted"}},
    12: {"step": "operation_id"},
    13: {"step": "extra"},
    14: {"step": "failed"},
    15: {"step": "result_version"},
    16: {"meta": {}},
    17: {"execution": "no_fingerprint"},
    18: {"checkpoint": "input_fingerprint"},
    19: {"step": "intent_version"},
    20: {"execution": "bad_fingerprint"},
}


def op(name: str, **args: Any) -> dict[str, Any]:
    return {"op": name, "args": args}


# ---------------------------------------------------------------------------
# 仓储场景
# ---------------------------------------------------------------------------
REPOSITORY_SCENARIOS: list[dict[str, Any]] = [
    {"name": "transfer_history_lookup", "seed": {"transferhistory": [
        th(1, "/dl/a/movie.mkv", dest="/media/movie/a.mkv", dest_storage="local", mode="move", type=MOVIE,
           title="甲", media_source=TMDB, media_id="100", download_hash="h1", date="2026-12-01 10:00:00"),
        th(2, "/dl/a/movie.mkv", src_storage="alist", status=False, download_hash="h1", type=MOVIE,
           date="2026-12-02 10:00:00"),
        th(3, "/dl/b/ep1.mkv", dest="/media/tv/b/S01E01.mkv", dest_storage="local", mode="copy", type=TV,
           title="乙", media_source=TMDB, media_id="200", episodes="E01", download_hash="h2",
           date="2026-12-09 23:00:00"),
        th(4, "/dl/b/ep2.mkv", dest="/media/tv/b/S01E02.mkv", dest_storage="local", mode="move", type=TV,
           title="乙", media_source=TMDB, media_id="200", episodes="E02-E03", download_hash="h2",
           date="2026-12-10 09:00:00", transfer_task_id="task-4", transfer_settlement_revision=1),
        th(5, "/dl/b_sub/x.mkv", dest="/media/tv/b_other/x.mkv", mode="move", type=TV, date="2026-12-08 08:00:00",
           files=["/media/tv/b_other/x.mkv", "/media/tv/b_other/y.mkv"]),
        th(6, "/dl/c%_\\x.mkv", dest="/media/c%_/x.mkv", mode="move", type=MOVIE, date="2026-11-30 23:59:59"),
        th(7, "/dl/d.mkv", dest="/media/movie/d.mkv", mode="link", type=MOVIE, status=False,
           date="2026-12-10 15:59:59"),
        th(8, "/dl/b/sub/ep3.mkv", dest="/media/tv/b/sub/S01E03.mkv", mode="move", type=TV, title="乙",
           date="2026-12-10 12:00:00"),
    ]}, "ops": [
        op("transfer_history.get_by_src", src="/dl/a/movie.mkv", storage=None),
        op("transfer_history.get_by_src", src="/dl/a/movie.mkv", storage="local"),
        op("transfer_history.get_by_src", src="/dl/a/movie.mkv", storage=""),
        op("transfer_history.get_by_src", src="/dl/none.mkv", storage=None),
        op("transfer_history.get_success_by_src", src="/dl/a/movie.mkv", storage=None),
        op("transfer_history.get_success_by_src", src="/dl/a/movie.mkv", storage="alist"),
        op("transfer_history.get_by_dest", dest="/media/movie/a.mkv", storage=None),
        op("transfer_history.get_by_dest", dest="/media/movie/a.mkv", storage="alist"),
        op("transfer_history.get_by_transfer_task_id", task_id="task-4"),
        op("transfer_history.get_by_transfer_task_id", task_id=""),
        op("transfer_history.get_by_media_identity", media_source=TMDB, media_id="100", media_type=MOVIE),
        op("transfer_history.get_by_media_identity", media_source=TMDB, media_id="200", media_type=None),
        op("transfer_history.get_by_media_identity", media_source=TMDB, media_id="200", media_type=TV),
        op("transfer_history.list_success_by_src", src="/dl/b", storage=None, recursive=True),
        op("transfer_history.list_success_by_src", src="/dl/b/", storage="local", recursive=True),
        op("transfer_history.list_success_by_src", src="/dl/b", storage=None, recursive=False),
        op("transfer_history.list_success_by_src", src="/dl/b/ep1.mkv", storage=None, recursive=False),
        op("transfer_history.list_success_by_src", src="/dl/c%_\\x.mkv", storage=None, recursive=True),
        op("transfer_history.list_success_by_src", src="/", storage=None, recursive=True),
        op("transfer_history.list_success_move_by_dest", dest="/media/tv/b", storage=None, recursive=True),
        op("transfer_history.list_success_move_by_dest", dest="/media/c%_", storage=None, recursive=True),
        op("transfer_history.list_success_move_by_dest", dest="/media/movie/a.mkv", storage="local",
           recursive=False),
        op("transfer_history.list_by_hash", download_hash="h1"),
        op("transfer_history.list_by_hash", download_hash="h2"),
        op("transfer_history.list_by_date", date="2026-12-09 00:00:00"),
        op("query.statistic", days=7),
        op("query.statistic", days=1),
        op("query.monthly_media_statistics"),
        op("transfer_history.delete_before", before="2026-12-02 00:00:00", limit=500),
        op("transfer_history.delete_before", before="2026-12-10 10:00:00", limit=1),
    ]},
    {"name": "transfer_history_writes", "seed": {"transferhistory": [
        th(1, "/dl/x.mkv", dest="/media/x.mkv", mode="copy", type=MOVIE, title="旧"),
        th(2, "/dl/y.mkv", status=False, type=MOVIE, title="失败", transfer_task_id="task-y",
           transfer_settlement_revision=1, errmsg="未识别到媒体信息", failure_stage="recognition"),
    ]}, "ops": [
        op("transfer_history.replace_by_src", values={
            "src": "/dl/x.mkv", "dest": "/media/x2.mkv", "dest_storage": "local", "mode": "copy", "type": MOVIE,
            "title": "新", "year": "2020", "media_source": TMDB, "media_id": "9", "status": True,
            "src_fileitem": {"storage": "local", "path": "/dl/x.mkv", "type": "file", "size": 3},
            "files": ["/media/x2.mkv"], "image": "https://img/x.jpg", "category": "外语电影"}),
        op("transfer_history.replace_by_src", values={"src": "/dl/y.mkv", "status": True, "title": "覆盖"}),
        op("transfer_history.replace_by_src", values={"src": "/dl/w.mkv", "src_storage": "", "status": False,
                                                      "errmsg": "源文件不存在", "retry_count": 2,
                                                      "auto_paused": False}),
        op("transfer_history.upsert_by_transfer_task_id", task_id="task-y", settlement_revision=2,
           retain_task_mapping=True, values={"src": "/dl/y.mkv", "status": False, "title": "失败2",
                                             "errmsg": "整理计划失败", "failure_stage": "planning",
                                             "recovery_action": "重新规划", "retry_count": 1}),
        op("transfer_history.upsert_by_transfer_task_id", task_id="task-y", settlement_revision=2,
           retain_task_mapping=True, values={"src": "/dl/y.mkv", "status": False}),
        op("transfer_history.upsert_by_transfer_task_id", task_id="task-z", settlement_revision=1,
           retain_task_mapping=False, values={"src": "/dl/w.mkv", "dest": "/media/w.mkv", "status": True,
                                              "mode": "move", "type": TV, "title": "成功", "seasons": "S01",
                                              "episodes": "E01"}),
        op("transfer_history.upsert_by_transfer_task_id", task_id="task-q", settlement_revision=1,
           retain_task_mapping=True, values={"src": "/dl/q.mkv", "status": False, "errmsg": "目标目录不可写"}),
        op("transfer_history.bind_settlement", src="/dl/x.mkv", storage="local"),
        op("transfer_history.bind_settlement", src="/dl/q.mkv", storage=None),
        op("transfer_history.update_download_hash", id=3, download_hash="hh"),
        op("transfer_history.update_cleanup_status", id=3, cleanup_status="failed", cleanup_error="删除种子失败"),
        op("transfer_history.get", id=3),
        op("transfer_history.update_cleanup_status", id=3, cleanup_status="resolved", cleanup_error="x"),
        op("transfer_history.update_cleanup_status", id=3, cleanup_status="succeeded", cleanup_error=None),
        op("transfer_history.detach_failed_transfer_task", history_id=2, task_id="task-y", settlement_revision=1),
        op("transfer_history.detach_failed_transfer_task", history_id=2, task_id="task-y", settlement_revision=2),
        op("transfer_history.delete_non_durable", id=3),
        op("transfer_history.delete_non_durable", id=6),
        op("transfer_history.truncate_non_durable"),
    ]},
    {"name": "download_history", "seed": {
        "downloadhistory": [
            dh(1, "/dl/a", download_hash="h1", downloader="qb", media_source=TMDB, media_id="1",
               date="2026-12-01 10:00:00", username="alice", note={"source": "订阅"}),
            dh(2, "/dl/b", download_hash="h2", downloader="tr", type=TV, date="2026-12-02 10:00:00",
               username="bob"),
            dh(3, "/dl/a", download_hash="h1", downloader="tr", media_source=TMDB, media_id="1",
               date="2026-12-01 10:00:00"),
            dh(4, "/dl/c", download_hash="h3", date="2026-12-03 10:00:00"),
        ],
        "downloadfiles": [
            df(1, "/dl/a/a.mkv", download_hash="h1", savepath="/dl/a", filepath="a.mkv", downloader="qb"),
            df(2, "/dl/a/a.nfo", download_hash="h1", savepath="/dl/a", filepath="a.nfo", state=0),
            df(3, "/dl/a/a.mkv", download_hash="h9", savepath="/dl/a", filepath="a.mkv"),
            df(4, "/dl/b/b.mkv", download_hash="h2", savepath="/dl/b", filepath="b.mkv"),
        ]}, "ops": [
        op("download_history.get_by_hash", download_hash="h1"),
        op("download_history.get_by_hash", download_hash="none"),
        op("download_history.get_by_hashes", download_hashes=["h2", "h1", "", "h1", "hx"], downloader=None),
        op("download_history.get_by_hashes", download_hashes=["h1", "h2"], downloader="qb"),
        op("download_history.get_by_path", path="/dl/a"),
        op("download_history.get_by_media_identity", media_source=TMDB, media_id="1"),
        op("download_history.get_by_media_identity", media_source=TMDB, media_id=" "),
        op("download_history.count", username=None),
        op("download_history.count", username="alice"),
        op("download_history.list_by_page", page=1, count=2, username=None),
        op("download_history.list_by_page", page=2, count=2, username=None),
        op("download_history.list_by_page", page=1, count=30, username="bob"),
        op("download_history.get_files_by_hash", download_hash="h1", state=None),
        op("download_history.get_files_by_hash", download_hash="h1", state=1),
        op("download_history.get_file_by_fullpath", fullpath="/dl/a/a.mkv"),
        op("download_history.get_files_by_fullpath", fullpath="/dl/a/a.mkv"),
        op("download_history.get_files_by_savepath", savepath="/dl/a"),
        op("download_history.mark_file_deleted", fullpath="/dl/a/a.mkv"),
        op("download_history.mark_file_deleted", fullpath="/dl/a/a.nfo"),
        op("download_history.delete_history", id=2),
        op("download_history.delete_history", id=99),
    ]},
    {"name": "pending_lease", "seed": {"transferpending": [
        tp(1, "t1", "/dl/1.mkv", created_at="2026-12-10 07:00:00.000000"),
        tp(2, "t2", "/dl/2.mkv", created_at="2026-12-10 07:00:00.000000", execution_state="running",
           lease_owner="old", lease_token="tok-old", lease_expires_at=LEASE_PAST, heartbeat_at=LEASE_PAST),
        tp(3, "t3", "/dl/3.mkv", created_at=None, execution_state="retry_wait"),
        tp(9, "t9", "/dl/9.mkv", created_at="2026-12-10 05:00:00.000000", execution_state="retry_wait",
           retry_due_at="2026-12-10 07:30:00.000000"),
        tp(4, "t4", "/dl/4.mkv", created_at="2026-12-10 06:00:00.000000", execution_state="failed"),
        tp(5, "t5", "/dl/5.mkv", created_at="2026-12-10 06:30:00.000000", state="planned",
           execution_state="settling", lease_owner="busy", lease_token="tok-busy", lease_expires_at=LEASE_FUTURE),
    ]}, "ops": [
        op("pending.stage_admit", task_id="t6", storage="local", src_path="/dl/6.mkv", state="accepted",
           now_time="2026-12-10 08:00:00.000000", input_version=1, planning_input={"schema_version": 1, "a": [1]},
           input_fingerprint="fp6"),
        op("pending.stage_admit", task_id="t7", storage="local", src_path="/dl/6.mkv", state="accepted",
           now_time="2026-12-10 08:00:00.000000", input_version=1, planning_input={"x": 1},
           input_fingerprint="fp7"),
        op("pending.stage_admit", task_id="t8", storage="local", src_path="/dl/8.mkv", state="accepted",
           now_time="2026-12-10 08:00:00.000000", input_version=1, planning_input={}, input_fingerprint="fp8"),
        op("pending.get_by_task_id", task_id="t6"),
        op("pending.get_by_identity", storage="local", src_path="/dl/2.mkv"),
        op("pending.get_task_id_by_identity", storage="local", src_path="/dl/3.mkv"),
        op("pending.get_task_id_by_identity", storage="alist", src_path="/dl/3.mkv"),
        op("pending.list_claimable_candidates", states=["accepted", "planned"], now_time=LEASE_NOW, limit=10,
           after=None),
        op("pending.list_claimable_candidates", states=["accepted", "planned"], now_time=LEASE_NOW, limit=2,
           after=None),
        op("pending.list_claimable_candidates", states=["accepted", "planned"], now_time=LEASE_NOW, limit=2,
           after=["2026-12-10 07:00:00.000000", 1]),
        op("pending.list_claimable_candidates", states=[], now_time=LEASE_NOW, limit=2, after=None),
        op("pending.claim_task", task_id="t1", states=["accepted", "planned"],
           owner_id="worker-a", lease_token="tok-a", now_time=LEASE_NOW, lease_expires_at=LEASE_FUTURE,
           updated_at=LOCAL_NOW),
        op("pending.claim_task", task_id="t1", states=["accepted", "planned"],
           owner_id="worker-b", lease_token="tok-b", now_time=LEASE_NOW, lease_expires_at=LEASE_FUTURE,
           updated_at=LOCAL_NOW),
        op("pending.claim_task", task_id="t2", states=["accepted", "planned"],
           owner_id="worker-b", lease_token="tok-b2", now_time=LEASE_NOW, lease_expires_at=LEASE_FUTURE,
           updated_at=LOCAL_NOW),
        op("pending.claim_task", task_id="t4", states=["accepted", "planned"],
           owner_id="worker-b", lease_token="tok-b4", now_time=LEASE_NOW, lease_expires_at=LEASE_FUTURE,
           updated_at=LOCAL_NOW),
        op("pending.heartbeat", task_id="t1", lease_token="tok-b", now_time=LEASE_NOW,
           lease_expires_at="2026-12-10 08:20:00.000000"),
        op("pending.heartbeat", task_id="t1", lease_token="tok-a", now_time=LEASE_NOW,
           lease_expires_at="2026-12-10 08:20:00.000000"),
        op("pending.release_claim", task_id="t1", lease_token="tok-a", error="源文件不存在", now_time=LEASE_NOW,
           updated_at=LOCAL_NOW),
        op("pending.release_claim", task_id="t2", lease_token="tok-old", error=None, now_time=LEASE_NOW,
           updated_at=LOCAL_NOW),
        op("pending.release_claim", task_id="t2", lease_token="tok-b2", error=None, now_time=LEASE_NOW,
           updated_at=LOCAL_NOW),
        op("pending.record_projection_failure", task_id="t3", states=["accepted"],
           error="规划输入损坏", now_time=LEASE_NOW, updated_at=LOCAL_NOW),
        op("pending.record_projection_failure", task_id="t3", states=["accepted"],
           error="规划输入损坏", now_time=LEASE_NOW, updated_at=LOCAL_NOW),
        op("pending.record_projection_failure", task_id="t5", states=["planned"], error="x", now_time=LEASE_NOW,
           updated_at=LOCAL_NOW),
        op("pending.clear_inactive_claim", task_id="t5", execution_state="settling", now_utc=LEASE_NOW),
        op("pending.clear_inactive_claim", task_id="t2", execution_state="running", now_utc=LEASE_NOW),
        op("pending.clear_inactive_claim", task_id="t2", execution_state="failed", now_utc=LEASE_NOW),
        op("pending.delete_inactive_for_replacement", task_id="t5", storage="local", src_path="/dl/5.mkv",
           now_time=LEASE_NOW),
        op("pending.delete_inactive_for_replacement", task_id="t3", storage="local", src_path="/dl/3.mkv",
           now_time=LEASE_NOW),
    ]},
    {"name": "pending_settlement", "seed": {
        "transferhistory": [th(10, "/dl/f.mkv", status=False, transfer_task_id="tf", transfer_settlement_revision=2)],
        "transferpending": [
            tp(1, "tf", "/dl/f.mkv", state="planned", execution_state="failed", settlement_revision=2,
               terminal_history_id=10),
            tp(2, "ts", "/dl/s.mkv", state="planned", execution_state="settling", settlement_revision=1,
               lease_owner="w", lease_token="tok-s", lease_expires_at=LEASE_FUTURE, execution_fingerprint="ef-s"),
            tp(3, "tl", "/dl/l.mkv", state="planned", execution_state="failed", settlement_revision=1,
               terminal_history_id=11, lease_token="tok-l", lease_expires_at=LEASE_FUTURE),
        ],
        "transferexecutionstep": [ts(1, "tf", 0), ts(2, "tf", 1, kind="transfer", phase="execution")]}, "ops": [
        op("pending.delete_terminal_failure", task_id="tf", history_id=10, settlement_revision=1),
        op("pending.delete_terminal_failure", task_id="tl", history_id=11, settlement_revision=1),
        op("step.get_by_operation_id", operation_id="op-tf-1"),
        op("step.get_by_operation_id", operation_id="op-none"),
        op("step.list_by_task_id", task_id="tf"),
        op("pending.delete_terminal_failure", task_id="tf", history_id=10, settlement_revision=2),
        op("step.list_by_task_id", task_id="tf"),
        op("pending.delete_terminal_success", task_id="ts", lease_token="tok-s", execution_fingerprint="other",
           expected_revision=1, now_utc=LEASE_NOW),
        op("pending.delete_terminal_success", task_id="ts", lease_token="tok-s", execution_fingerprint="ef-s",
           expected_revision=0, now_utc=LEASE_NOW),
        op("pending.delete_terminal_success", task_id="ts", lease_token="tok-s", execution_fingerprint="ef-s",
           expected_revision=1, now_utc=LEASE_NOW),
        op("receipt.stage_append", task_id="ts", history_id=10, settlement_revision=1, outcome="succeeded",
           execution_fingerprint="ef-s", lease_token="tok-s", history_status=True, src="/dl/s.mkv",
           src_storage="local", pending_deleted=True, error=None, settled_at=LOCAL_NOW),
        op("receipt.stage_append", task_id="ts", history_id=10, settlement_revision=2, outcome="failed",
           execution_fingerprint="ef-s2", lease_token="tok-s2", history_status=False, src="/dl/s.mkv",
           src_storage="local", pending_deleted=False, error="目标目录不可写", settled_at=LOCAL_NOW),
        op("receipt.stage_append", task_id="ts", history_id=10, settlement_revision=4, outcome="failed",
           execution_fingerprint="ef-s4", lease_token="tok-s4", history_status=False, src=None, src_storage=None,
           pending_deleted=False, error=None, settled_at=LOCAL_NOW),
        op("receipt.stage_append", task_id="ts", history_id=10, settlement_revision=3, outcome="failed",
           execution_fingerprint="ef-s2", lease_token="tok-s2", history_status=False, src=None, src_storage=None,
           pending_deleted=False, error=None, settled_at=LOCAL_NOW),
        op("receipt.stage_append", task_id="", history_id=10, settlement_revision=1, outcome="failed",
           execution_fingerprint="e", lease_token="t", history_status=False, src=None, src_storage=None,
           pending_deleted=False, error=None, settled_at=LOCAL_NOW),
        op("receipt.get_latest_by_task_id", task_id="ts"),
        op("receipt.get_latest_by_task_id", task_id="none"),
        op("receipt.get_by_identity", task_id="ts", execution_fingerprint="ef-s", lease_token="tok-s",
           outcome="succeeded"),
        op("receipt.get_by_identity", task_id="ts", execution_fingerprint="ef-s", lease_token="tok-s",
           outcome="failed"),
        op("step.delete_by_task_id", task_id="none"),
    ]},
    {"name": "recovery_discard", "seed": {
        "transferhistory": [
            th(1, "/dl/1.mkv", status=False, transfer_task_id="d1", transfer_settlement_revision=1),
            th(2, "/dl/2.mkv", status=False, transfer_task_id="d2", transfer_settlement_revision=1),
            th(3, "/dl/3.mkv", status=False, transfer_task_id="d3", transfer_settlement_revision=1),
            th(4, "/dl/4.mkv", status=False, transfer_task_id="d4", transfer_settlement_revision=1),
            th(5, "/dl/5.mkv", status=False, transfer_task_id="c5", transfer_settlement_revision=1),
            th(6, "/dl/6.mkv", status=False, transfer_task_id="c6", transfer_settlement_revision=1),
            th(7, "/dl/7.mkv", status=False),
        ],
        "transferpending": [
            tp(1, "d1", "/dl/1.mkv", execution_state="failed", settlement_revision=1, terminal_history_id=1),
            tp(2, "d2", "/dl/2.mkv", execution_state="manual_review", settlement_revision=1, terminal_history_id=2),
            tp(3, "d3", "/dl/3.mkv", execution_state="failed", settlement_revision=1, terminal_history_id=3,
               lease_owner="w", lease_token="tok", lease_expires_at=LEASE_FUTURE),
            tp(4, "d4", "/dl/4.mkv", execution_state="retry_wait", settlement_revision=1, terminal_history_id=4),
            tp(5, "c5", "/dl/5.mkv", execution_state="not-a-state", settlement_revision=1, lease_token="old",
               lease_expires_at=LEASE_PAST),
            tp(6, "c6", "/dl/6.mkv", execution_state="running", settlement_revision=1, lease_token="busy",
               lease_expires_at=LEASE_FUTURE),
        ],
        "transferexecutionstep": [ts(1, "d1", 0), ts(2, "c5", 0)]}, "ops": [
        op("recovery.discard_failed", task_id="d1", history_id=1, settlement_revision=2),
        op("recovery.discard_failed", task_id="d1", history_id=1, settlement_revision=1),
        op("recovery.discard_failed", task_id="d1", history_id=1, settlement_revision=1),
        op("recovery.discard_failed", task_id="d2", history_id=2, settlement_revision=1),
        op("recovery.discard_failed", task_id="d3", history_id=3, settlement_revision=1),
        op("recovery.discard_failed", task_id="d4", history_id=4, settlement_revision=1),
        op("recovery.discard_failed", task_id="none", history_id=7, settlement_revision=1),
        op("recovery.discard_failed", task_id="none", history_id=4, settlement_revision=1),
        op("recovery.discard_corrupt_by_history", task_id="c6", history_id=6),
        op("recovery.discard_corrupt_by_history", task_id="c5", history_id=4),
        op("recovery.discard_corrupt_by_history", task_id="c5", history_id=5),
        op("recovery.discard_corrupt_by_history", task_id="c5", history_id=5),
    ]},
    {"name": "ai_queue", "seed": {}, "ops": [
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=1, origin="auto",
           now="2026-12-10T08:00:00.000000+00:00"),
        op("aiqueue.enqueue", history_id=2, task_id=None, settlement_revision=None, origin="manual",
           now="2026-12-10T08:00:01.000000+00:00"),
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=2, origin="auto",
           now="2026-12-10T08:00:02.000000+00:00"),
        op("aiqueue.claim", item_id=None, limit=1, owner="agent-a", lease_seconds=600, max_attempts=3,
           now="2026-12-10T08:01:00+00:00"),
        op("aiqueue.claim", item_id=1, limit=1, owner="agent-b", lease_seconds=600, max_attempts=3,
           now="2026-12-10T08:02:00+00:00"),
        op("aiqueue.claim", item_id=99, limit=1, owner="agent-b", lease_seconds=600, max_attempts=3,
           now="2026-12-10T08:02:00+00:00"),
        op("aiqueue.settle", item_id=1, claim_token="wrong", idempotency_key="k1", status="resolved",
           action="replan", message="已修正", attempts_increment=1, now="2026-12-10T08:03:00.000000+00:00"),
        op("aiqueue.settle", item_id=1, claim_token="tok-1", idempotency_key="k1", status="resolved",
           action="replan", message="已修正", attempts_increment=1, now="2026-12-10T08:03:00.000000+00:00"),
        op("aiqueue.settle", item_id=1, claim_token="tok-1", idempotency_key="k1", status="resolved",
           action="replan", message="已修正", attempts_increment=1, now="2026-12-10T08:03:00.000000+00:00"),
        op("aiqueue.replay", item_id=1, idempotency_key="k1"),
        op("aiqueue.replay", item_id=1, idempotency_key="k2"),
        op("aiqueue.replay", item_id=2, idempotency_key="k1"),
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=1, origin="auto",
           now="2026-12-10T08:04:00.000000+00:00"),
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=3, origin="auto",
           now="2026-12-10T08:05:00.000000+00:00"),
        op("aiqueue.claim", item_id=None, limit=5, owner="", lease_seconds=60, max_attempts=3,
           now="2026-12-10T08:06:00+00:00"),
        op("aiqueue.claim", item_id=None, limit=5, owner="agent-c" * 20, lease_seconds=60, max_attempts=2,
           now="2026-12-10T08:08:00+00:00"),
        op("aiqueue.claim", item_id=None, limit=5, owner="agent-d", lease_seconds=60, max_attempts=2,
           now="2026-12-10T08:10:00+00:00"),
        op("aiqueue.list_items", statuses=["pending", "claimed"], since=None, limit=10),
        op("aiqueue.list_items", statuses=[], since=1, limit=10),
        op("aiqueue.get", item_id=2),
        op("aiqueue.get_by_history", history_id=1),
        op("aiqueue.get_by_history", history_id=9),
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=4, origin="auto",
           now="2026-12-10T08:11:00.000000+00:00"),
        op("aiqueue.enqueue", history_id=1, task_id="t1", settlement_revision=4, origin="manual",
           now="2026-12-10T08:12:00.000000+00:00"),
    ]},
]

FEEDBACK_ERRORS = [None, "", "源文件不存在", "  未识别到媒体信息  ", "整理计划失败", "目标已存在，跳过覆盖",
                   "删除种子失败", "租约已过期", "目标目录不可写", "剩余空间不足", "未知错误", "读取源文件  失败",
                   "识别媒体失败：目标目录不存在"]
CLEANUP_CASES = [("failed", "删除种子失败"), ("failed", None), ("resolved", "x"), ("succeeded", None),
                 ("pending", "y")]

# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------
PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "manager": {"id": 2, "name": "manager", "is_superuser": False, "permissions": {"manage": True}},
    "searcher": {"id": 3, "name": "searcher", "is_superuser": False, "permissions": {"search": True}},
    "viewer": {"id": 4, "name": "viewer", "is_superuser": False, "permissions": {"discovery": True}},
}
STORAGES = [{"type": "local", "name": "本地"}]
DIRECTORIES = [{"name": "媒体", "storage": "local", "download_path": ROOT + "/dl", "priority": 1,
                "library_path": ROOT + "/media", "library_storage": "local", "monitor_type": None,
                "transfer_type": "copy", "media_type": "", "media_category": "", "library_type_folder": True,
                "library_category_folder": False, "renaming": True, "scraping": False, "notify": True}]


def req(method: str, path: str, user: str = "admin", body: Any = None, *, raw: str | None = None,
        query: dict[str, str] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": method, "path": path, "user": user}
    if body is not None:
        out["body"] = body
    if raw is not None:
        out["raw"] = raw
    if query is not None:
        out["query"] = query
    return out


def file_item(path: str, **extra: Any) -> dict[str, Any]:
    name = path.rsplit("/", 1)[-1]
    return {"storage": "local", "type": "file", "path": path, "name": name, "basename": name.rsplit(".", 1)[0],
            "extension": name.rsplit(".", 1)[-1], "size": 4, **extra}


H = "/history"
LIST_ROWS = [
    th(1, ROOT + "/dl/流浪地球.2019.mkv", dest=ROOT + "/media/电影/流浪地球 (2019)/流浪地球.mkv", dest_storage="local",
       mode="copy", type=MOVIE, title="流浪地球", year="2019", media_source=TMDB, media_id="535167",
       date="2026-12-01 10:00:00", category="华语电影", files=[ROOT + "/media/电影/流浪地球 (2019)/流浪地球.mkv"],
       src_fileitem=file_item(ROOT + "/dl/流浪地球.2019.mkv"),
       dest_fileitem=file_item(ROOT + "/media/电影/流浪地球 (2019)/流浪地球.mkv"), downloader="qbittorrent",
       download_hash="h1"),
    th(2, ROOT + "/dl/Show.S01E01.mkv", dest=ROOT + "/media/电视剧/Show/Season 1/S01E01.mkv", mode="move", type=TV,
       title="Show", year="2024", seasons="S01", episodes="E01", media_source=TMDB, media_id="77",
       date="2026-12-09 21:00:00", episode_group="eg1"),
    th(3, ROOT + "/dl/Show.S01E02.mkv", status=False, type=TV, title="Show", seasons="S01", episodes="E02",
       date="2026-12-10 08:00:00", errmsg="未识别到媒体信息", retry_count=1),
    th(4, ROOT + "/dl/Bad.mkv", status=False, type=MOVIE, title="坏文件", date="2026-12-10 09:00:00",
       errmsg="目标目录不可写", transfer_task_id="task-4", transfer_settlement_revision=2, failure_stage="transfer",
       recovery_action="检查", retry_count=3, auto_paused=True),
    th(5, ROOT + "/dl/外部.mkv", dest=ROOT + "/media/外部.mkv", mode="link", type=MOVIE, title="外部登记",
       date="2026-12-10 10:00:00", registration={"actor_id": 1, "actor_name": "admin",
                                                    "registered_at": "2026-12-10T01:00:00+00:00",
                                                    "verification": "native_hardlink", "source_state": "present"},
       cleanup_status="failed", cleanup_error="删除种子失败", failure_stage="downloader_cleanup"),
    th(6, ROOT + "/dl/sub/a_b%.mkv", dest=ROOT + "/media/a_b%.mkv", mode="copy", type=MOVIE, title="百分号",
       date="2026-12-10 11:00:00", src_fileitem=file_item(ROOT + "/dl/sub/a_b%.mkv"),
       dest_fileitem=file_item(ROOT + "/media/a_b%.mkv")),
    th(7, ROOT + "/dl/gone.mkv", dest=ROOT + "/media/gone.mkv", mode="move", type=MOVIE, title="缺失",
       date="2026-11-01 11:00:00", src_fileitem=file_item(ROOT + "/dl/gone.mkv"),
       dest_fileitem={"storage": "local", "type": "file", "path": ROOT + "/media/gone.mkv", "size": "bad"}),
    th(8, ROOT + "/dl/gone2.mkv", type=MOVIE, title="缺失2", date="2026-11-01 12:00:00",
       src_fileitem=["not", "an", "object"]),
]
DOWNLOAD_ROWS = [
    dh(1, "/dl/a", download_hash="h1", username="searcher", media_source=TMDB, media_id="1",
       date="2026-12-01 10:00:00", torrent_name="A", note={"k": "v"}, episode_group="eg"),
    dh(2, "/dl/b", download_hash="h2", username="other", type=TV, date="2026-12-02 10:00:00"),
    dh(3, "/dl/c", download_hash="h3", username="searcher", date="2026-12-03 10:00:00"),
]

API_SCENARIOS: list[dict[str, Any]] = [
    {"name": "download_history", "seed": {"downloadhistory": DOWNLOAD_ROWS}, "requests": [
        req("GET", H + "/download"),
        req("GET", H + "/download", query={"page": "2", "count": "2"}),
        req("GET", H + "/download", query={"page": "0"}),
        req("GET", H + "/download", query={"count": "x"}),
        req("GET", H + "/download", "searcher"),
        req("GET", H + "/download", "manager"),
        req("GET", H + "/download", "viewer"),
        req("DELETE", H + "/download", "searcher", {"id": 1, "path": "/dl/a", "type": MOVIE, "title": "x"}),
        req("DELETE", H + "/download", "manager", {"path": "/dl/a"}),
        req("DELETE", H + "/download", "manager", {"id": "abc"}),
        req("DELETE", H + "/download", "manager", {"id": 2, "media_source": TMDB}),
        req("DELETE", H + "/download", "manager", {"id": 2, "type": TV, "title": "x", "path": "/dl/b"}),
        req("DELETE", H + "/download", "manager", {"id": 99}),
        req("DELETE", H + "/download", "manager", raw="[]"),
        req("GET", H + "/download", query={"count": "1"}),
    ]},
    {"name": "transfer_list", "seed": {"transferhistory": LIST_ROWS}, "requests": [
        req("GET", H + "/transfer", "viewer"),
        req("GET", H + "/transfer", query={"page": "2", "count": "2"}),
        req("GET", H + "/transfer", query={"status": "false"}),
        req("GET", H + "/transfer", query={"status": "true", "count": "2"}),
        req("GET", H + "/transfer", query={"origin": "external"}),
        req("GET", H + "/transfer", query={"origin": "manual"}),
        req("GET", H + "/transfer", query={"title": "流浪地球"}),
        req("GET", H + "/transfer", query={"title": "流浪"}),
        req("GET", H + "/transfer", query={"title": "*.mkv", "count": "2"}),
        req("GET", H + "/transfer", query={"title": "Show.S01E0?.mkv"}),
        req("GET", H + "/transfer", query={"title": "百_号"}),
        req("GET", H + "/transfer", query={"title": "*a_b%*"}),
        req("GET", H + "/transfer", query={"title": "show", "status": "false"}),
        req("GET", H + "/transfer", query={"title": ROOT + "/dl/sub"}),
        req("GET", H + "/transfer", query={"title": "不存在"}),
        req("GET", H + "/transfer", query={"title": "  "}),
        req("GET", H + "/transfer", query={"page": "-1"}),
        req("GET", "/dashboard/transfer"),
        req("GET", "/dashboard/transfer", query={"days": "2"}),
        req("GET", "/dashboard/transfer", query={"days": "0"}),
        req("GET", "/dashboard/transfer", "manager"),
        req("GET", "/dashboard/statistic"),
    ]},
    {"name": "transfer_mutation", "seed": {"transferhistory": LIST_ROWS, "downloadfiles": [
        df(1, ROOT + "/dl/sub/a_b%.mkv", download_hash="h1"), df(2, "local:" + ROOT + "/dl/sub/a_b%.mkv"),
        df(3, ROOT + "/dl/流浪地球.2019.mkv", download_hash="h1"), df(4, ROOT + "/dl/gone.mkv")]},
     "files": ["dl/流浪地球.2019.mkv", "media/电影/流浪地球 (2019)/流浪地球.mkv",
               "media/电影/流浪地球 (2019)/流浪地球.nfo", "dl/sub/a_b%.mkv", "media/a_b%.mkv"],
     "requests": [
         req("DELETE", H + "/transfer", "searcher", {"id": 1}),
         req("DELETE", H + "/transfer", "manager", {"id": 4}),
         req("DELETE", H + "/transfer", "manager", {"id": 99}),
         req("DELETE", H + "/transfer", "manager", {"id": 1, "src_storage": "local"},
             query={"deletesrc": "true", "deletedest": "true"}),
         req("DELETE", H + "/transfer", "manager", {"id": 6}, query={"deletesrc": "1", "deletedest": "on"}),
         req("DELETE", H + "/transfer", "manager", {"id": 7}, query={"deletesrc": "true", "deletedest": "true"}),
         req("DELETE", H + "/transfer", "manager", {"id": 7}, query={"deletesrc": "true"}),
         req("DELETE", H + "/transfer", "manager", {"id": 8}, query={"deletesrc": "true"}),
         req("DELETE", H + "/transfer", "manager", {"id": 8}, query={"deletesrc": "false"}),
         req("DELETE", H + "/transfer", "manager", {"id": 2}, query={"deletesrc": "yes"}),
         req("DELETE", H + "/transfer", "manager", {"id": 2}, query={"deletesrc": "maybe"}),
         req("DELETE", H + "/transfer", "manager", {"src": "x"}),
         req("POST", H + "/transfer/5/cleanup-resolved", "manager"),
         req("POST", H + "/transfer/5/cleanup-resolved", "manager"),
         req("POST", H + "/transfer/99/cleanup-resolved", "manager"),
         req("POST", H + "/transfer/abc/cleanup-resolved", "manager"),
         req("POST", H + "/transfer/3/cleanup-resolved", "searcher"),
         req("GET", H + "/empty/transfer", "manager"),
         req("DELETE", H + "/transfer/all", "manager"),
         req("DELETE", H + "/transfer/all"),
         req("GET", H + "/transfer"),
         req("GET", H + "/empty/transfer"),
     ]},
    {"name": "transfer_recovery", "seed": {
        "transferhistory": [
            th(1, "/dl/1.mkv", status=False, title="甲", transfer_task_id="r1", transfer_settlement_revision=1,
               errmsg="未识别到媒体信息", failure_stage="recognition"),
            th(2, "/dl/2.mkv", status=False, title="乙", transfer_task_id="r2", transfer_settlement_revision=1),
            th(3, "/dl/3.mkv", status=False, title="丙"),
            th(4, "/dl/4.mkv", status=False, title="丁", transfer_task_id="r4", transfer_settlement_revision=3),
        ],
        "transferpending": [
            tp(1, "r1", "/dl/1.mkv", state="planned", execution_state="failed", settlement_revision=1,
               terminal_history_id=1, lease_token="busy", lease_expires_at=LEASE_FUTURE),
            tp(2, "r2", "/dl/2.mkv", execution_state="bogus", settlement_revision=1),
        ],
        "transferexecutionstep": [ts(1, "r2", 0)]}, "requests": [
        req("POST", H + "/transfer/1/discard-corrupt", "searcher"),
        req("POST", H + "/transfer/99/discard-corrupt", "manager"),
        req("POST", H + "/transfer/3/discard-corrupt", "manager"),
        req("POST", H + "/transfer/1/discard-corrupt", "manager"),
        req("POST", H + "/transfer/2/discard-corrupt", "manager"),
        req("POST", H + "/transfer/2/discard-corrupt", "manager"),
        req("POST", H + "/transfer/4/discard-corrupt", "manager"),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "r1", "settlement_revision": 1,
                                                         "media_source": TMDB, "media_id": "1", "media_type": "movie"}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "r1", "settlement_revision": 2,
                                                         "media_source": TMDB, "media_id": "1", "media_type": "movie"}),
        req("POST", H + "/transfer/4/replan", "manager", {"task_id": "r4", "settlement_revision": 3,
                                                         "media_source": TMDB, "media_id": "1", "media_type": "tv",
                                                         "season": 1, "episode": 2}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "r1", "settlement_revision": 1,
                                                         "media_source": TMDB, "media_id": "1",
                                                         "media_type": "movie", "season": 1}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "r1", "settlement_revision": 1,
                                                         "media_source": TMDB, "media_id": "1",
                                                         "media_type": "anime"}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "r1", "settlement_revision": 1,
                                                         "media_source": "imdb", "media_id": "1",
                                                         "media_type": "movie"}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "", "settlement_revision": 0,
                                                         "media_source": TMDB, "media_id": "0",
                                                         "media_type": "movie", "extra": 1}),
        req("POST", H + "/transfer/1/replan", "manager", {}),
        req("POST", H + "/transfer/1/replan", "searcher", {}),
    ]},
    {"name": "transfer_replan", "seed": {
        "transferhistory": [
            th(i, f"/dl/p{i}.mkv", **{"status": False, "title": f"修正{i}", "transfer_task_id": f"p{i}",
                                      "transfer_settlement_revision": 1, "errmsg": "未识别到媒体信息",
                                      "failure_stage": "recognition", "retry_count": 1, **REPLAN_HISTORY.get(i, {})})
            for i in range(1, 21)
        ],
        "transferpending": [rp(i, **spec) for i, spec in REPLAN_TASKS.items()]}, "requests": [
        *[req("POST", H + f"/transfer/{i}/replan", "manager",
              {"task_id": f"p{i}", "settlement_revision": 1, "media_source": TMDB, "media_id": f" {100 + i} ",
               "media_type": "movie"}) for i in range(1, 21) if i not in (2, 3)],
        req("POST", H + "/transfer/2/replan", "manager", {"task_id": "p2", "settlement_revision": 1,
                                                         "media_source": "douban", "media_id": "2002",
                                                         "media_type": "tv", "season": 3, "episode": 7}),
        req("POST", H + "/transfer/3/replan", "manager", {"task_id": "p3", "settlement_revision": 1,
                                                         "media_source": TMDB, "media_id": "3003",
                                                         "media_type": "tv", "season": 0}),
        req("POST", H + "/transfer/1/replan", "manager", {"task_id": "p1", "settlement_revision": 1,
                                                         "media_source": TMDB, "media_id": "101",
                                                         "media_type": "movie"}),
        req("GET", H + "/transfer", "manager", query={"page": "1", "count": "3"}),
    ]},
    {"name": "transfer_register", "seed": {"transferhistory": [
        th(1, ROOT + "/dl/dup.mkv", dest=ROOT + "/media/dup.mkv", mode="copy", type=MOVIE, title="已有"),
    ]}, "files": ["dl/a.mkv", "media/a.mkv", "dl/dup.mkv", "media/dup.mkv", "media/moved.mkv", "dl/big.mkv",
                  "media/small.mkv"],
     "sizes": {"dl/big.mkv": 9}, "requests": [
        req("POST", H + "/transfer", "manager", {}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": " 新片 ", "year": "2024",
            "media_source": TMDB, "media_id": "42", "download_hash": "abc"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": "新片", "year": "2024",
            "media_source": TMDB, "media_id": "42", "download_hash": "abc"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/dup.mkv",
            "dest": ROOT + "/media/dup.mkv", "mode": "copy", "type": MOVIE, "title": "已有",
            "media_source": TMDB, "media_id": "1"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/gone.mkv",
            "dest": ROOT + "/media/moved.mkv", "mode": "move", "type": TV, "title": "剧", "seasons": "S01",
            "episodes": "E01-E02", "media_source": TMDB, "media_id": "7"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/big.mkv",
            "dest": ROOT + "/media/small.mkv", "mode": "copy", "type": MOVIE, "title": "大小",
            "media_source": TMDB, "media_id": "8"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/media/missing.mkv", "mode": "copy", "type": MOVIE, "title": "缺失",
            "media_source": TMDB, "media_id": "9"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/x.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "link", "type": MOVIE, "title": "链接",
            "media_source": TMDB, "media_id": "10"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": "relative/a.mkv", "dest": ROOT + "/media/a.mkv",
            "mode": "copy", "type": MOVIE, "title": "相对", "media_source": TMDB, "media_id": "11"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/dl/a.mkv", "mode": "copy", "type": MOVIE, "title": "同址", "media_source": TMDB,
            "media_id": "12"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": "电影季", "seasons": "S01",
            "media_source": TMDB, "media_id": "13"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "", "dest_storage": "local", "src": ROOT + "/dl/a.mkv", "dest": ROOT + "/media/a.mkv",
            "mode": "rename", "type": "动漫", "title": "", "year": "24", "media_source": "unknown",
            "media_id": "", "seasons": "1", "episodes": "E00", "extra": True}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a\u0007.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": "控制", "media_source": TMDB,
            "media_id": "14"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/../a.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": "跳转", "media_source": TMDB,
            "media_id": "15"}),
        req("POST", H + "/transfer", "admin", {
            "src_storage": "local", "dest_storage": "local", "src": ROOT + "/dl/a.mkv",
            "dest": ROOT + "/media/a.mkv", "mode": "copy", "type": MOVIE, "title": "零", "media_source": TMDB,
            "media_id": "0"}),
        req("POST", H + "/transfer", "admin", raw='{"src_storage": }'),
        # 两条登记历史的 date 相同（固定时钟），同序行的返回顺序由数据库决定，这里按标题分别查询。
        req("GET", H + "/transfer", query={"origin": "external", "title": "新片"}),
        req("GET", H + "/transfer", query={"origin": "external", "title": "剧", "status": "true"}),
    ]},
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> None:
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()


def _fixed_clock() -> Any:
    """把历史模型与写入入口使用的 ``time``/``datetime`` 换成固定时钟。"""
    import datetime as dt  # noqa: PLC0415
    import time as real_time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(FIXED_NOW)
    stamp = fixed.timestamp()

    def localtime(seconds: float | None = None) -> Any:
        return real_time.localtime(stamp if seconds is None else seconds)

    fake_time = SimpleNamespace(time=lambda: stamp, localtime=localtime, strftime=real_time.strftime,
                                struct_time=real_time.struct_time, mktime=real_time.mktime)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return fixed.astimezone(tz) if tz is not None else fixed.astimezone().replace(tzinfo=None)

    from app.application.history import registration as registration_module  # noqa: PLC0415
    from app.db.models import downloadhistory as download_model  # noqa: PLC0415
    from app.db.models import transferhistory as transfer_model  # noqa: PLC0415
    from app.db.oper import transferhistory as transfer_oper  # noqa: PLC0415

    for module in (transfer_model, transfer_oper, download_model):
        module.time = fake_time  # type: ignore[attr-defined]
    registration_module.datetime = FixedDatetime  # type: ignore[attr-defined]
    return fixed


def _session_factory() -> Any:
    from app.db.session import get_session_factory  # noqa: PLC0415

    return get_session_factory()


def _sql(factory: Any, statement: str, **params: Any) -> Any:
    from sqlalchemy import text  # noqa: PLC0415

    with factory() as session:
        result = session.execute(text(statement), params)
        rows = result.fetchall() if result.returns_rows else None
        session.commit()
        return rows


def _columns(factory: Any, table: str) -> list[tuple[str, str]]:
    rows = _sql(factory, "SELECT column_name, data_type FROM information_schema.columns "
                         "WHERE table_schema = 'public' AND table_name = :t ORDER BY column_name", t=table)
    return [(row[0], row[1]) for row in rows]


def _seed_text(value: Any) -> str | None:
    """种子值统一按文本写入并在 SQL 中转换为列类型；JSON 列按 ``json.dumps`` 默认格式。"""
    if value is None:
        return None
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (dict, list)):
        return json.dumps(value)
    return str(value)


def _materialize_replan(seed: dict[str, list[dict[str, Any]]]) -> None:
    """把 ``$replan`` 规格展开为真实的冻结拒绝计划、步骤与执行检查点（原地改写种子）。"""
    from app.application.transfer.execution import (  # noqa: PLC0415
        TransferExecutionCheckpoint,
        build_transfer_operation_id,
    )
    from app.application.transfer.models import TransferPlanCheckpoint, TransferPlanningInput  # noqa: PLC0415

    steps = seed.setdefault("transferexecutionstep", [])
    for row in seed.get("transferpending", []):
        spec = row.pop("$replan", None)
        if spec is None:
            continue
        error = spec.get("error", "未识别到媒体信息")
        source = {"storage": "local", "type": "file", "path": row["src_path"], "name": row["src_path"][4:],
                  "basename": row["src_path"][4:-4], "extension": "mkv", "size": 4}
        planning = TransferPlanningInput(
            source_fileitem=source, meta=spec.get("meta", REPLAN_META), media_source=TMDB, media_id="1",
            media_type="电视剧", need_rename=True, need_notify=True, overwrite_mode="never",
            requested_transfer_type="copy", target_storage="local", target_path="/media",
            episodes_info=({"episode_number": 5, "name": "第五集"},),
            options={"scrape": False, "manual": False, "_meta_kind": "MetaVideo", "_mediainfo_kind": "MediaInfo"},
        )
        checkpoint = TransferPlanCheckpoint(
            planning_input=planning, target_storage="local", root_target_path=row["src_path"],
            final_target_path=row["src_path"], resolved_transfer_type="copy", items=(), resolved_meta=planning.meta,
            resolved_meta_kind="MetaVideo", resolved_episodes_info=planning.episodes_info, need_notify=True,
            overwrite_mode="never", rejection_error=error,
        )
        row.update(input_version=planning.schema_version, planning_input=planning.to_payload(),
                   input_fingerprint=planning.fingerprint, checkpoint_version=checkpoint.schema_version,
                   checkpoint_payload=checkpoint.to_payload(), planned_at="2026-12-10 15:00:00")
        mode = spec.get("checkpoint")
        if mode == "corrupt":
            row["checkpoint_payload"] = {**checkpoint.to_payload(), "items": "bogus"}
        elif mode == "version":
            row["checkpoint_version"] = 1
        elif mode == "input_fingerprint":
            row["input_fingerprint"] = "0" * 64
        fingerprint = checkpoint.fingerprint
        intent = {"error": error}
        operation_id = build_transfer_operation_id(task_id=row["task_id"], checkpoint_fingerprint=fingerprint,
                                                   ordinal=0, phase="planning", kind="reject", intent_payload=intent)
        step = {"task_id": row["task_id"], "operation_id": operation_id, "checkpoint_fingerprint": fingerprint,
                "ordinal": 0, "phase": "planning", "kind": "reject", "state": "succeeded", "attempt_count": 1,
                "intent_version": 1, "intent_payload": intent, "result_version": 1,
                "result_payload": {"rejected": True, "error": error}, "prepared_at": "2026-12-10 15:00:00",
                "started_at": "2026-12-10 15:00:00", "completed_at": "2026-12-10 15:00:00",
                "updated_at": "2026-12-10 15:00:00", "attempt_token": "att-" + row["task_id"]}
        mode = spec.get("step")
        if mode == "operation_id":
            step["operation_id"] = "f" * 64
        elif mode == "failed":
            step["state"] = "failed"
        elif mode == "result_version":
            step["result_payload"] = None
        elif mode == "intent_version":
            step["intent_version"] = 2
        steps.append(step)
        if mode == "extra":
            steps.append({**step, "operation_id": "e" * 64, "ordinal": 1, "phase": "transfer", "kind": "copy",
                          "intent_payload": {"source": row["src_path"], "target": "/media/x.mkv"}})
        mode = spec.get("execution")
        if mode is not None:
            execution = TransferExecutionCheckpoint.create(
                payload={"outcome": "failed", "transferinfo": {"success": False, "message": error}},
                operation_ids=(operation_id,))
            row.update(execution_version=1, execution_payload=execution.to_payload(),
                       execution_fingerprint=execution.fingerprint)
            if mode == "no_fingerprint":
                row["execution_fingerprint"] = None
            elif mode == "bad_fingerprint":
                row["execution_fingerprint"] = "0" * 64
    for index, step in enumerate(steps, start=1):
        step.setdefault("id", index)


def _reset(factory: Any, seed: dict[str, list[dict[str, Any]]], root: str | None = None) -> None:
    """清空七张表、重置序列，再写入种子行（``<ROOT>`` 换成临时根目录）。"""
    for table in reversed(TABLES):
        _sql(factory, f"DELETE FROM {table}")
    for table in TABLES:
        _sql(factory, f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)")
    for table in TABLES:
        rows = seed.get(table, [])
        if not rows:
            continue
        types = dict(_columns(factory, table))
        for row in rows:
            if root is not None:
                row = json.loads(json.dumps(row).replace(ROOT, root))
            names = list(row)
            values = ", ".join(f"CAST(:p{i} AS {types[name]})" for i, name in enumerate(names))
            params = {f"p{i}": _seed_text(row[name]) for i, name in enumerate(names)}
            _sql(factory, f"INSERT INTO {table} ({', '.join(names)}) VALUES ({values})", **params)
        _sql(factory, f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))")


def _snapshot(factory: Any) -> dict[str, list[dict[str, Any]]]:
    """七张表的全部行（按主键），每列按 ``::text`` 读出。"""
    out: dict[str, list[dict[str, Any]]] = {}
    for table in TABLES:
        names = [name for name, _ in _columns(factory, table)]
        select = ", ".join(f'"{name}"::text' for name in names)
        rows = _sql(factory, f"SELECT {select} FROM {table} ORDER BY id")
        out[table] = [dict(zip(names, row, strict=True)) for row in rows]
    return out


# ---------------------------------------------------------------------------
# 仓储子进程
# ---------------------------------------------------------------------------
def _error(error: Exception) -> dict[str, Any]:
    from sqlalchemy.exc import DBAPIError  # noqa: PLC0415

    from app.application.transfer.aiqueue import (  # noqa: PLC0415
        TransferAiQueueConflictError,
        TransferAiQueueNotFoundError,
    )
    from app.application.transfer.execution import TransferExecutionConflictError  # noqa: PLC0415

    if isinstance(error, DBAPIError):
        return {"error": "db"}
    if isinstance(error, (TransferAiQueueConflictError, TransferExecutionConflictError)):
        return {"error": "conflict", "message": str(error)}
    if isinstance(error, TransferAiQueueNotFoundError):
        return {"error": "not_found", "message": str(error)}
    if isinstance(error, ValueError):
        return {"error": "invalid", "message": str(error)}
    raise error


def child_repository(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    import datetime as dt  # noqa: PLC0415
    from dataclasses import asdict  # noqa: PLC0415

    fixed = _fixed_clock()
    from app.application.transfer import feedback  # noqa: PLC0415
    from app.application.transfer.aiqueue import TransferAiQueueSettlement  # noqa: PLC0415
    from app.db.adapters.transfer import aiqueue as aiqueue_adapter  # noqa: PLC0415
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
    from app.db.models.downloadhistory import DownloadFiles, DownloadHistory  # noqa: PLC0415
    from app.db.models.transferexecutionstep import TransferExecutionStep  # noqa: PLC0415
    from app.db.models.transferhistory import TransferHistory  # noqa: PLC0415
    from app.db.models.transferpending import TransferPending  # noqa: PLC0415
    from app.db.models.transfersettlementreceipt import TransferSettlementReceipt  # noqa: PLC0415
    from app.db.oper.downloadhistory import DownloadHistoryOper  # noqa: PLC0415
    from app.db.oper.transferhistory import TransferHistoryOper  # noqa: PLC0415
    from app.schemas.types import MediaSource  # noqa: PLC0415

    factory = _session_factory()
    tokens = {"n": 0}

    def next_token(_size: int = 24) -> str:
        tokens["n"] += 1
        return f"tok-{tokens['n']}"

    aiqueue_adapter.secrets = type("FixedSecrets", (), {  # type: ignore[attr-defined]
        "token_urlsafe": staticmethod(next_token), "compare_digest": staticmethod(secrets.compare_digest)})
    queue = aiqueue_adapter.TransactionalTransferAiQueueRepository(factory)
    execution = TransactionalTransferExecutionRepository(factory, local_clock=lambda: fixed.astimezone(),
                                                         lease_clock=lambda: fixed)

    def ident(value: Any) -> Any:
        if value is None:
            return None
        if isinstance(value, (list, tuple)):
            return [ident(item) for item in value]
        return value.id

    def item(value: Any) -> Any:
        return None if value is None else json.loads(json.dumps(asdict(value), default=str))

    def run(session: Any, name: str, a: dict[str, Any]) -> Any:  # noqa: C901, PLR0911, PLR0912
        th_oper = TransferHistoryOper(session)
        dh_oper = DownloadHistoryOper(session)
        if name == "transfer_history.get":
            return ident(th_oper.get(a["id"]))
        if name == "transfer_history.get_by_src":
            return ident(TransferHistory.get_by_src(session, a["src"], a["storage"]))
        if name == "transfer_history.get_success_by_src":
            return ident(TransferHistory.get_success_by_src(session, a["src"], a["storage"]))
        if name == "transfer_history.get_by_dest":
            return ident(TransferHistory.get_by_dest(session, a["dest"], a["storage"]))
        if name == "transfer_history.get_by_transfer_task_id":
            return ident(TransferHistory.get_by_transfer_task_id(session, task_id=a["task_id"]))
        if name == "transfer_history.get_by_media_identity":
            return ident(TransferHistory.get_by_media_identity(
                session, MediaSource(a["media_source"]), a["media_id"], a["media_type"]))
        if name == "transfer_history.list_success_by_src":
            return ident(TransferHistory.list_success_by_src(session, a["src"], a["storage"],
                                                             recursive=a["recursive"]))
        if name == "transfer_history.list_success_move_by_dest":
            return ident(TransferHistory.list_success_move_by_dest(session, a["dest"], a["storage"],
                                                                   recursive=a["recursive"]))
        if name == "transfer_history.list_by_hash":
            return ident(TransferHistory.list_by_hash(session, a["download_hash"]))
        if name == "transfer_history.list_by_date":
            return ident(TransferHistory.list_by_date(session, a["date"]))
        if name == "query.statistic":
            return [[row[0], row[1]] for row in TransferHistory.statistic(session, a["days"])]
        if name == "query.monthly_media_statistics":
            return list(TransferHistory.monthly_media_statistics(session))
        if name == "transfer_history.delete_before":
            return TransferHistory.delete_before(session, a["before"], a["limit"])
        if name == "transfer_history.replace_by_src":
            return ident(th_oper.stage_replace_by_src(**a["values"]))
        if name == "transfer_history.upsert_by_transfer_task_id":
            return ident(th_oper.stage_upsert_by_transfer_task_id(
                task_id=a["task_id"], settlement_revision=a["settlement_revision"],
                retain_task_mapping=a["retain_task_mapping"], payload=a["values"]))
        if name == "transfer_history.bind_settlement":
            return ident(th_oper.stage_bind_settlement(task_id="unused", settlement_revision=1, src=a["src"],
                                                       storage=a["storage"]))
        if name == "transfer_history.update_download_hash":
            return th_oper.stage_update_download_hash(a["id"], a["download_hash"])
        if name == "transfer_history.update_cleanup_status":
            return th_oper.stage_update_cleanup_status(
                a["id"], feedback.cleanup_update_fields(a["cleanup_status"], a["cleanup_error"]))
        if name == "transfer_history.detach_failed_transfer_task":
            return th_oper.stage_detach_failed_transfer_task(
                history_id=a["history_id"], task_id=a["task_id"], settlement_revision=a["settlement_revision"])
        if name == "transfer_history.delete_non_durable":
            return th_oper.stage_delete(a["id"])
        if name == "transfer_history.truncate_non_durable":
            return th_oper.stage_truncate()
        if name == "download_history.get_by_hash":
            return ident(DownloadHistory.get_by_hash(session, a["download_hash"]))
        if name == "download_history.get_by_hashes":
            found = dh_oper.get_by_hashes(a["download_hashes"], downloader=a["downloader"])
            return [[key, value.id] for key, value in found.items()]
        if name == "download_history.get_by_path":
            return ident(DownloadHistory.get_by_path(session, a["path"]))
        if name == "download_history.get_by_media_identity":
            return ident(dh_oper.get_by_media_identity(MediaSource(a["media_source"]), a["media_id"]))
        if name == "download_history.count":
            return asyncio_run_download("async_count", username=a["username"])
        if name == "download_history.list_by_page":
            return ident(asyncio_run_download("async_list_by_page", page=a["page"], count=a["count"],
                                              username=a["username"]))
        if name == "download_history.get_files_by_hash":
            return ident(DownloadFiles.get_by_hash(session, a["download_hash"], a["state"]))
        if name == "download_history.get_file_by_fullpath":
            return ident(DownloadFiles.get_by_fullpath(session, a["fullpath"]))
        if name == "download_history.get_files_by_fullpath":
            return ident(DownloadFiles.get_by_fullpath(session, a["fullpath"], all_files=True))
        if name == "download_history.get_files_by_savepath":
            return ident(DownloadFiles.get_by_savepath(session, a["savepath"]))
        if name == "download_history.mark_file_deleted":
            return dh_oper.stage_delete_file_by_fullpath(a["fullpath"])
        if name == "download_history.delete_history":
            return dh_oper.stage_delete_history(a["id"])
        if name.startswith("pending."):
            method = name.split(".", 1)[1]
            if method == "clear_inactive_claim":
                pending = TransferPending.get_by_task_id(session, task_id=a["task_id"])
                pending_view = type("P", (), {"task_id": a["task_id"], "execution_state": a["execution_state"]})
                del pending
                return execution._clear_inactive_claim(session, pending=pending_view, now_utc=a["now_utc"])
            kwargs = dict(a)
            if "states" in kwargs:
                kwargs["states"] = tuple(kwargs["states"])
            if method == "list_claimable_candidates":
                after = kwargs.pop("after")
                rows = TransferPending.list_claimable_candidates(
                    session, after_cursor=tuple(after) if after else None, **kwargs)
                return [list(row) for row in rows]
            result = getattr(TransferPending, method)(session, **kwargs)
            if method in {"stage_admit", "get_by_task_id", "get_by_identity"}:
                session.flush()
                return ident(result)
            return result
        if name == "step.get_by_operation_id":
            return ident(TransferExecutionStep.get_by_operation_id(session, operation_id=a["operation_id"]))
        if name == "step.list_by_task_id":
            return ident(TransferExecutionStep.list_by_task_id(session, task_id=a["task_id"]))
        if name == "step.delete_by_task_id":
            return TransferExecutionStep.delete_by_task_id(session, task_id=a["task_id"])
        if name == "receipt.get_latest_by_task_id":
            return ident(TransferSettlementReceipt.get_latest_by_task_id(session, task_id=a["task_id"]))
        if name == "receipt.get_by_identity":
            return ident(TransferSettlementReceipt.get_by_identity(session, **a))
        if name == "receipt.stage_append":
            result = TransferSettlementReceipt.stage_append(session, **a)
            session.flush()
            return ident(result)
        raise KeyError(name)

    def asyncio_run_download(method: str, **kwargs: Any) -> Any:
        import asyncio  # noqa: PLC0415

        from app.db.session import async_session_scope  # noqa: PLC0415

        async def go() -> Any:
            async with async_session_scope() as session:
                return await getattr(DownloadHistory, method)(session, **kwargs)

        return asyncio.run(go())

    def run_queue(name: str, a: dict[str, Any]) -> Any:
        if name == "aiqueue.enqueue":
            found, activated = queue.enqueue(history_id=a["history_id"], task_id=a["task_id"],
                                             settlement_revision=a["settlement_revision"], origin=a["origin"],
                                             now=a["now"], webhook=None)
            return {"item": item(found), "activated": activated}
        if name == "aiqueue.claim":
            outcome = queue.claim(item_id=a["item_id"], limit=a["limit"], owner=a["owner"],
                                  lease_seconds=a["lease_seconds"], max_attempts=a["max_attempts"],
                                  now=dt.datetime.fromisoformat(a["now"]), webhook=None)
            return {"claimed": [[item(claim.item), claim.claim_token] for claim in outcome.claimed],
                    "escalated": [item(entry) for entry in outcome.escalated]}
        if name == "aiqueue.settle":
            settlement = TransferAiQueueSettlement(status=a["status"], action=a["action"], message=a["message"],
                                                   attempts_increment=a["attempts_increment"])
            return queue.settle(item_id=a["item_id"], claim_token=a["claim_token"],
                                idempotency_key=a["idempotency_key"], settlement=settlement,
                                resolution=lambda entry: {"item_id": entry.id, "status": entry.status,
                                                          "attempts": entry.attempts, "message": "完成"},
                                now=a["now"])
        if name == "aiqueue.replay":
            return queue.replay(a["item_id"], a["idempotency_key"])
        if name == "aiqueue.list_items":
            return [item(entry) for entry in queue.list_items(statuses=tuple(a["statuses"]), since=a["since"],
                                                              limit=a["limit"])]
        if name == "aiqueue.get":
            return item(queue.get(a["item_id"]))
        if name == "aiqueue.get_by_history":
            return item(queue.get_by_history(a["history_id"]))
        if name == "recovery.discard_failed":
            result = execution.discard_failed(**a)
        else:
            result = execution.discard_corrupt_by_history(**a)
        return {"discarded": result.discarded, "state": None if result.state is None else result.state.value,
                "message": result.message}

    scenarios = []
    for scenario in REPOSITORY_SCENARIOS:
        tokens["n"] = 0
        _reset(factory, scenario["seed"])
        steps = []
        for step in scenario["ops"]:
            name, args = step["op"], step["args"]
            try:
                if name.startswith(("aiqueue.", "recovery.")):
                    result: Any = {"ok": run_queue(name, args)}
                else:
                    with factory() as session:
                        try:
                            result = {"ok": run(session, name, args)}
                            session.commit()
                        except Exception:
                            session.rollback()
                            raise
            except Exception as error:  # noqa: BLE001
                result = _error(error)
            steps.append({**step, "result": json.loads(json.dumps(result, ensure_ascii=False, default=str))})
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "steps": steps,
                          "tables": _snapshot(factory)})

    classify = []
    for error in FEEDBACK_ERRORS:
        for skipped in (False, True):
            result = feedback.classify_transfer_failure(error, overwrite_skipped=skipped)
            classify.append({"error": error, "overwrite_skipped": skipped, "stage": result.stage.value,
                             "action": result.action, "retryable": result.retryable})
    cleanup = [{"cleanup_status": status, "cleanup_error": error,
                "fields": feedback.cleanup_update_fields(status, error)} for status, error in CLEANUP_CASES]
    return {"now": FIXED_NOW, "timezone": TIMEZONE, "scenarios": scenarios,
            "feedback": {"classify": classify, "cleanup": cleanup}}


# ---------------------------------------------------------------------------
# 接口子进程
# ---------------------------------------------------------------------------
_MASK_RE = re.compile(r'("(?:modify_time|fileid)": )(-?[0-9][0-9.eE+-]*|"[^"]*")')


def _mask_text(text: str, root: str) -> str:
    return _MASK_RE.sub(lambda m: f'{m.group(1)}"{MASK}"', text.replace(root, ROOT))


def _mask_json(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {k: (MASK if k in {"modify_time", "fileid"} and v is not None else _mask_json(v, root))
                for k, v in value.items()}
    if isinstance(value, list):
        return [_mask_json(v, root) for v in value]
    if isinstance(value, str):
        return value.replace(root, ROOT)
    return value


def _tree(root: Path) -> list[str]:
    return sorted(str(path.relative_to(root)) for path in root.rglob("*") if path.is_file())


def child_api(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    from functools import partial  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    fixed = _fixed_clock()
    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.system.registration import probe_local_entry  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api import context as api_context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import history as history_deps  # noqa: PLC0415
    from app.api.endpoints import dashboard as dashboard_endpoint  # noqa: PLC0415
    from app.api.endpoints import history as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application import configuration  # noqa: PLC0415
    from app.application.dashboard import DashboardQueryService  # noqa: PLC0415
    from app.application.history.registration import LocalRegistrationEntry  # noqa: PLC0415
    from app.application.security import user as user_module  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415
    from app.chain.storage import StorageChain  # noqa: PLC0415
    from app.db.adapters.history.download import SessionDownloadHistoryRepository  # noqa: PLC0415
    from app.db.adapters.history.registration import TransferRegistrationScopeFactory  # noqa: PLC0415
    from app.db.adapters.history.transfer import (  # noqa: PLC0415
        SessionTransferHistoryRepository,
        TransactionalTransferHistoryRepository,
    )
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
    from app.db.session import SessionFactory, async_session_scope, get_async_db, get_db  # noqa: PLC0415
    from app.db.uow import SqlAlchemyUnitOfWork  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415
    from app.schemas.types import SystemConfigKey  # noqa: PLC0415

    factory = _session_factory()

    class MemoryRepository:
        """系统配置的内存实现（只读）。"""

        def __init__(self, values: dict[str, Any]) -> None:
            self.values = values

        def _key(self, key: Any) -> str:
            return key.value if isinstance(key, SystemConfigKey) else key

        def get(self, key: Any = None) -> Any:
            return json.loads(json.dumps(self.values.get(self._key(key))))

        def set(self, key: Any, value: Any) -> Any:
            self.values[self._key(key)] = value
            return True

        def update_atomically(self, key: Any, mutation: Any) -> Any:
            result, value = mutation(None, self.get(key))
            self.values[self._key(key)] = value
            return result

        def delete(self, key: Any) -> bool:
            self.values.pop(self._key(key), None)
            return True

    class SyncExecutor:
        async def run(self, func: Any) -> Any:
            return func()

    module = FileManagerModule()
    module.init_module()

    def run_module(self: Any, method: str, *args: Any, **kwargs: Any) -> Any:
        """非严格模块调度：模块异常记录后视为无结果（同 ModuleInvocationDispatcher）。"""
        try:
            return getattr(module, method)(*args, **kwargs)
        except Exception:  # noqa: BLE001
            return None

    def run_module_strict(self: Any, method: str, *args: Any, **kwargs: Any) -> Any:
        """严格模块调度：传播模块异常。"""
        return getattr(module, method)(*args, **kwargs)

    StorageChain.__init__ = lambda self, *a, **k: None  # type: ignore[assignment]
    StorageChain.run_module = run_module  # type: ignore[assignment]
    StorageChain.run_module_strict = run_module_strict  # type: ignore[assignment]
    from app.runtime.config import settings  # noqa: PLC0415

    StorageChain._runtime_config = SimpleNamespace(  # type: ignore[attr-defined]
        media_extensions=tuple(settings.RMT_MEDIAEXT))
    configuration.configure_transfer_retry_config(lambda: configuration.TransferRetryConfig(
        max_failed_retries=settings.TRANSFER_MAX_FAILED_RETRIES))

    transfer_repository = TransactionalTransferHistoryRepository(sync_session=SessionFactory,
                                                                 async_session=async_session_scope)
    execution_repository = TransactionalTransferExecutionRepository(
        SessionFactory, async_session=async_session_scope, local_clock=lambda: fixed.astimezone(),
        lease_clock=lambda: fixed)
    from app.startup.composition.context import HistoryRuntime, PersistenceRuntime  # noqa: PLC0415

    host = SimpleNamespace(
        persistence=PersistenceRuntime(sync_session=get_db, async_session=get_async_db,
                                       sync_transaction=SqlAlchemyUnitOfWork, async_transaction=None),
        history=HistoryRuntime(
            download_repository=SessionDownloadHistoryRepository, transfer_repository=transfer_repository,
            transfer_mutation_repository=SessionTransferHistoryRepository, media_server_repository=None,
            transfer_execution_repository=execution_repository, transfer_ai_queue_repository=None,
            registration_scope=TransferRegistrationScopeFactory(SessionFactory),
            registration_local_entry=partial(probe_local_entry, entry_factory=LocalRegistrationEntry)),
    )

    def principal_of(request: Request) -> Any:
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return principal_of(request)

    principal.__annotations__ = {"request": Request}

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                            purpose="authentication")

    token.__annotations__ = {"request": Request}

    def lookup(user_id: int) -> Any:
        for data in PRINCIPALS.values():
            if data["id"] == user_id:
                return SimpleNamespace(is_active=True, **data)
        return None

    user_module.get_configured_user_id_lookup = lambda: lookup  # type: ignore[attr-defined]

    def dashboard_service() -> Any:
        return DashboardQueryService(repository=transfer_repository, media_statistics=lambda name=None: [])

    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/history")
    app.include_router(dashboard_endpoint.router, prefix="/api/v1/dashboard")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[access.verify_token] = token
    app.dependency_overrides[endpoint.verify_token] = token
    app.dependency_overrides[api_context.get_host_runtime] = lambda: host
    app.dependency_overrides[history_deps.get_dashboard_query_service] = dashboard_service
    app.dependency_overrides[dashboard_endpoint.get_dashboard_query_service] = dashboard_service
    client = TestClient(app, raise_server_exceptions=False)

    scenarios = []
    for scenario in API_SCENARIOS:
        tmp = Path(tempfile.mkdtemp(prefix="mphist-"))
        root = tmp / "root"
        root.mkdir()
        try:
            for relative in scenario.get("files", []):
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"x" * scenario.get("sizes", {}).get(relative, 4))
            values = {"Storages": STORAGES,
                      "Directories": json.loads(json.dumps(DIRECTORIES).replace(ROOT, str(root)))}
            configuration.configure_system_config(StorageAwareSystemConfigService(
                repository=MemoryRepository(values), async_executor=SyncExecutor()))
            _materialize_replan(scenario["seed"])
            _reset(factory, scenario["seed"], str(root))
            exchanges = []
            for request in scenario["requests"]:
                kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
                if "raw" in request:
                    kwargs["content"] = request["raw"].encode()
                    kwargs["headers"]["content-type"] = "application/json"
                elif "body" in request:
                    kwargs["content"] = json.dumps(request["body"], ensure_ascii=False).replace(
                        ROOT, str(root)).encode()
                    kwargs["headers"]["content-type"] = "application/json"
                if "query" in request:
                    kwargs["params"] = {k: v.replace(ROOT, str(root)) for k, v in request["query"].items()}
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                out: dict[str, Any] = {"status": response.status_code}
                total = response.headers.get("x-total-count")
                if total is not None:
                    out["x-total-count"] = total
                out["json"] = _mask_json(response.json(), str(root))
                exchanges.append({"request": request, "response": out})
            tables = {table: [{k: (None if v is None else _mask_text(v, str(root))) for k, v in row.items()}
                              for row in rows] for table, rows in _snapshot(factory).items()}
            scenarios.append({"name": scenario["name"], "seed": scenario["seed"],
                              "files": scenario.get("files", []), "sizes": scenario.get("sizes", {}),
                              "exchanges": exchanges, "tables": tables, "tree": _tree(root)})
        finally:
            shutil.rmtree(tmp)
    return {"now": FIXED_NOW, "timezone": TIMEZONE, "principals": PRINCIPALS, "storages": STORAGES,
            "directories": DIRECTORIES, "scenarios": scenarios}


CHILDREN = {"repository": child_repository, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def _pg_env(pg_url: str, database: str) -> dict[str, str]:
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": database}


def _with_database(pg_url: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除。"""
    import psycopg  # noqa: PLC0415

    name = f"mp_history_export_{secrets.token_hex(4)}"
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


def _run_child(mode: str, python_repo: str, extra_env: dict[str, str]) -> Any:
    tmp = tempfile.mkdtemp(prefix="mphx-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **extra_env}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo}), env=env, cwd=tmp, capture_output=True, text=True,
            check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-6000:]}")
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
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 连接串")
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
    repository = _with_database(args.pg_url, lambda db: _run_child("repository", python_repo,
                                                                    _pg_env(args.pg_url, db)))
    api = _with_database(args.pg_url, lambda db: _run_child("api", python_repo, _pg_env(args.pg_url, db)))

    steps = sum(len(sc["steps"]) for sc in repository["scenarios"])
    _write(output / "repository.json", {"meta": _meta(python_repo, ("sqlalchemy", "psycopg"), {
        "scenarios": len(repository["scenarios"]), "steps": steps,
        "classify": len(repository["feedback"]["classify"])}), **repository})
    requests = sum(len(sc["exchanges"]) for sc in api["scenarios"])
    _write(output / "api.json", {"meta": _meta(python_repo, ("fastapi", "starlette", "pydantic", "sqlalchemy"), {
        "scenarios": len(api["scenarios"]), "requests": requests}), **api})
    print(f"仓储 {len(repository['scenarios'])} 个场景（{steps} 步），接口 {len(api['scenarios'])} 个场景"
          f"（{requests} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
