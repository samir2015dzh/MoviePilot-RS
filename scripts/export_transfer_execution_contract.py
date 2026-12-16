#!/usr/bin/env python3
"""
从 Python 版导出整理执行与结算契约（工单 #47：持久步骤、覆盖模式、结算回执、重试与人工复核）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_execution_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer_execution \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t47

输出：

- ``units.json``：步骤与检查点身份（规范 JSON、操作标识、执行检查点指纹）、覆盖暂存路径、结算命令构造
  （冻结整理结果比对、覆盖裁决、失败原因），以及冻结的元数据/媒体快照经 ``restore_planned_task`` 恢复后
  ``success_fields``/``failure_fields`` 的整理历史投影。
- ``repository.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上直接调用
  ``TransactionalTransferExecutionRepository``，回放步骤准备、开始、完成、失败重试、预算耗尽、人工复核判定与
  放弃、用户重试、执行检查点、异常隔离与租约 fencing，记录每步结果（或异常类名与消息）以及表行。
- ``scenarios.json``：在临时目录树上用真实 ``TransHandler.execute_transfer_plan`` 与持久步骤 runner 执行冻结
  计划，再按 ``__default_callback`` 的持久部分经 ``TransactionalChainDurableEventWriter`` 原子结算，异常按
  ``__handle_transfer_execution_error`` 隔离；记录每轮结果、最终文件树与表行。
- ``api.json``：用 ``TestClient`` 调用 ``app/api/endpoints/transfer.py`` 的人工复核查询、判定、放弃与
  ``POST /transfer/manual/history``（鉴权依赖替换为按 ``x-contract-user`` 选择的主体），记录每个请求的状态码与
  响应体、请求前后的表行。

时钟固定（本地 ``FIXED_LOCAL``、租约 ``FIXED_UTC``，时区 Asia/Shanghai），无插件（拦截与覆盖检查事件没有
处理器）。临时根目录写为 ``<ROOT>``；与根目录相关的 64 位十六进制（操作标识、计划与执行指纹）按首次出现
顺序编号为 ``<sha:N>``，覆盖暂存名中的哈希写为 ``<hash>``，文件易变身份（修改时间、纳秒时间、inode 标识，
等于固定源文件修改时间的修改时间除外）写为 ``<masked>``，``attempt_token`` 写为 ``<attempt>``。``seed`` 是执行前
的表行，Rust 端据此建同样的初始状态（重算与根目录相关的规划输入指纹），以同一规则规范化后逐值比对。每个子任务
在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），一次性库名随机、用完即删。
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

GENERATOR = "scripts/export_transfer_execution_contract.py"
SCRIPTS = Path(__file__).resolve().parent
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
ROOT = "<ROOT>"
MASK = "<masked>"

# 固定时钟：本地审计时间与租约 UTC 时间是同一瞬间。
FIXED_UTC = "2026-08-27T01:30:00+00:00"
FIXED_LOCAL = "2026-08-27 09:30:00"
LEASE_NOW = "2026-08-27 01:30:00.000000"
LEASE_EXPIRES = "2099-01-01 00:00:00.000000"
# 源文件固定修改时间（整数秒，计划快照因此稳定）。
SOURCE_MTIME = 1767225600
MAX_FAILED_RETRIES = 3

TASK_ID = "task-47"
LEASE = "lease-1"
TABLES = ("transferpending", "transferexecutionstep", "transferhistory", "transfersettlementreceipt")

# ---------------------------------------------------------------------------
# 单元样例
# ---------------------------------------------------------------------------
INTENT_CASES: list[dict[str, Any]] = [
    {"task_id": "t1", "checkpoint_fingerprint": "a" * 64, "ordinal": 0, "phase": "planning", "kind": "reject",
     "payload": {"error": "未识别到媒体信息"}},
    {"task_id": "任务-2", "checkpoint_fingerprint": "b" * 64, "ordinal": 7, "phase": "transfer",
     "kind": "materialize_target",
     "payload": {"source": {"storage": "local", "path": "/下载/电影 (2026).mkv", "size": 1024,
                            "modify_time": 1767225600.0, "children": []},
                 "target_storage": "local", "target_path": "/媒体库/电影/电影 (2026).mkv",
                 "transfer_type": "copy", "require_target_absent": True}},
    {"task_id": "t3", "checkpoint_fingerprint": "c" * 64, "ordinal": 2_147_483_646, "phase": "review",
     "kind": "unhandled_execution_review",
     "payload": {"source": {"storage": "local", "path": "/a\"b\\c\u0001.mkv"}, "z": None,
                 "a": [1, 2.5, -0.0, 1e16, 0.1], "nested": {"emoji": "🎬", "empty": {}, "list": []}}},
]

CHECKPOINT_CASES: list[dict[str, Any]] = [
    {"payload": {"outcome": "succeeded", "transferinfo": {"success": True, "overwrite_skipped": False}},
     "operation_ids": ["1" * 64, "2" * 64], "skip_reason": None},
    {"payload": {"outcome": "failed", "error": "整理失败"}, "operation_ids": [], "skip_reason": "源文件不存在"},
    {"payload": {"outcome": "overwrite_skipped",
                 "transferinfo": {"success": False, "overwrite_skipped": True, "message": "目标已存在"}},
     "operation_ids": ["3" * 64], "skip_reason": None},
]

OVERWRITE_PATH_CASES: list[dict[str, Any]] = [
    {"source": {"storage": "local", "path": "/downloads/source.mkv"}, "target_storage": storage,
     "target_path": f"/library/{name}", "transfer_type": transfer_type}
    for storage in ("local", "alist", "插件网盘Plus")
    for name in ("美人余.S01E23.mkv", "Movie.MP4", "archive.tar.gz", "Movie")
    for transfer_type in ("copy", "move")
]

# 结算命令构造：执行检查点中的冻结整理结果与当前结果、覆盖裁决。
SETTLEMENT_CASES: list[dict[str, Any]] = [
    {"name": "success", "checkpoint": "same", "transferinfo": {"success": True}, "overwrite_declined": False},
    {"name": "failure_message", "checkpoint": "same",
     "transferinfo": {"success": False, "message": "目标路径不可写"}, "overwrite_declined": False},
    {"name": "failure_empty_message", "checkpoint": "same",
     "transferinfo": {"success": False, "message": ""}, "overwrite_declined": False},
    {"name": "overwrite_declined", "checkpoint": "same",
     "transferinfo": {"success": False, "message": "目标文件已存在", "overwrite_skipped": True},
     "overwrite_declined": True},
    {"name": "overwrite_skipped_failure", "checkpoint": "same",
     "transferinfo": {"success": False, "message": "目标文件已存在", "overwrite_skipped": True},
     "overwrite_declined": False},
    {"name": "frozen_mismatch", "checkpoint": "changed", "transferinfo": {"success": True},
     "overwrite_declined": False},
    {"name": "outcome_mismatch", "checkpoint": "failed_outcome", "transferinfo": {"success": True},
     "overwrite_declined": False},
    {"name": "legacy_feedback_fields", "checkpoint": "legacy",
     "transferinfo": {"success": False, "message": "失败"}, "overwrite_declined": False},
    {"name": "no_transferinfo", "checkpoint": "without_transferinfo",
     "transferinfo": {"success": False, "message": "整理失败"}, "overwrite_declined": False},
]

META_TITLES = [
    "/dl/Show.Name.S01E02.1080p.mkv",
    "/dl/Show.Name.S01E01-E03.2024.mkv",
    "/dl/Show.Name.S01-S02.Complete.mkv",
    "/dl/流浪地球2.2023.2160p.mkv",
    "/dl/[字幕组] 某动画 - 05 [1080p].mkv",
    "/dl/Movie.Title.2019.1080p.BluRay.mkv",
]

EMPTY_CLASSIFICATION = {"category_id": None, "library_category": None, "classification_rule_id": None,
                        "classification_policy_revision": None, "classification_source": None}
MEDIA_CASES: list[dict[str, Any]] = [
    {"name": "tv_snapshot", "media": {"type": "电视剧", "title": "剧名", "year": "2020", "media_source": "themoviedb",
                                       "media_id": "123", "poster_path": "/t/p/original/a.jpg",
                                       "episode_group": "eg-1", "category": "国产剧", "library_category": "国产剧"},
     "classification": {"category_id": "cat-1", "library_category": "电视剧/国产剧",
                        "classification_rule_id": "rule-9", "classification_policy_revision": 4,
                        "classification_source": "rule"}},
    {"name": "movie_legacy", "media": {"type": "电影", "title": "Movie", "year": "2019", "media_source": "tmdb",
                                        "media_id": 0, "poster_path": None, "category": "外语电影",
                                        "library_category": "外语电影"},
     "classification": EMPTY_CLASSIFICATION},
    {"name": "effective_selection", "media": {
        "type": "电影", "title": "电影", "year": "2021", "media_source": "douban", "media_id": " 777 ",
        "poster_path": "/original/x.jpg", "library_category": "",
        "classification": {"effective": {"category_id": " c2 ", "category_path": [" 电影 ", "", "华语"],
                                         "rule_id": "", "source": "manual"}, "policy_revision": 7,
                           "state": "complete"}},
     "classification": EMPTY_CLASSIFICATION},
    {"name": "snapshot_without_revision", "media": {
        "type": "电视剧", "title": "", "year": None, "media_source": None, "media_id": None,
        "classification": {"effective": None, "policy_revision": 3, "state": "complete"}},
     "classification": {**EMPTY_CLASSIFICATION, "category_id": "x", "classification_source": "manual"}},
]


# ---------------------------------------------------------------------------
# 场景：文件树、计划与回合（路径中的 {root} 为场景临时根目录）
# ---------------------------------------------------------------------------
MOVIE_SRC = "{root}/downloads/Movie.2026.1080p.mkv"
MOVIE_DST = "{root}/library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"
SEASON = "{root}/library/电视剧/Show (2024)/Season 1"


def _movie_plan(transfer_type: str, overwrite: str, **extra: Any) -> dict[str, Any]:
    return {"source": MOVIE_SRC, "kind": "file", "meta_path": "/downloads/Movie.2026.1080p.mkv",
            "media": {"type": "电影", "title": "Movie", "year": "2026", "media_source": "themoviedb", "media_id": "550",
                      "poster_path": "/t/p/original/movie.jpg", "category": "外语电影", "library_category": "外语电影"},
            "classification": {"category_id": "foreign", "category_path": ["电影", "外语电影"], "rule_id": "r-1",
                               "policy_revision": 2, "source": "rule"},
            "root_target_path": "{root}/library", "final_target_path": MOVIE_DST,
            "items": [{"source": MOVIE_SRC, "target": MOVIE_DST}],
            "transfer_type": transfer_type, "overwrite_mode": overwrite, **extra}


def _tv_plan(transfer_type: str, overwrite: str) -> dict[str, Any]:
    return {"source": "{root}/downloads/Show.S01E02", "kind": "dir", "meta_path": "/downloads/Show.S01E02.1080p.mkv",
            "media": {"type": "电视剧", "title": "Show", "year": "2024", "media_source": "themoviedb",
                      "media_id": "1399", "poster_path": None, "category": "欧美剧", "library_category": "欧美剧"},
            "classification": None, "root_target_path": "{root}/library", "final_target_path": SEASON,
            "items": [
                {"source": "{root}/downloads/Show.S01E02/Show.S01E02.1080p.mkv",
                 "target": SEASON + "/Show - S01E02 - 第 2 集 - 1080p.mkv"},
                {"source": "{root}/downloads/Show.S01E02/Show.S01E02.1080p.chs.srt",
                 "target": SEASON + "/Show - S01E02 - 第 2 集 - 1080p.chs.srt"},
            ],
            "transfer_type": transfer_type, "overwrite_mode": overwrite}


def _episode_plan(overwrite: str) -> dict[str, Any]:
    source = "{root}/downloads/Show.S01E02.1080p.mkv"
    target = SEASON + "/Show - S01E02 - 第 2 集 - 1080p.mkv"
    return {**_tv_plan("copy", overwrite), "source": source, "kind": "file", "final_target_path": target,
            "items": [{"source": source, "target": target}]}


MOVIE_TREE = {"downloads/Movie.2026.1080p.mkv": "new-version-bytes"}
TV_TREE = {"downloads/Show.S01E02/Show.S01E02.1080p.mkv": "episode-two",
           "downloads/Show.S01E02/Show.S01E02.1080p.chs.srt": "1\n00:00:01,000 --> 00:00:02,000\n字幕\n"}
MOVIE_TARGET = "library/电影/Movie (2026)/Movie (2026) - 1080p.mkv"
SEASON_DIR = "library/电视剧/Show (2024)/Season 1/"
RUN = {"op": "run"}

SCENARIOS: list[dict[str, Any]] = [
    {"name": "movie_copy", "tree": MOVIE_TREE, "plan": _movie_plan("copy", "never"), "rounds": [RUN]},
    {"name": "movie_move_downloader", "tree": MOVIE_TREE,
     "plan": _movie_plan("move", "never", options={"downloader": "qb-main", "download_hash": "abcdef0123"}),
     "rounds": [RUN]},
    {"name": "movie_link", "tree": MOVIE_TREE, "plan": _movie_plan("link", "never"), "rounds": [RUN]},
    {"name": "movie_softlink", "tree": MOVIE_TREE, "plan": _movie_plan("softlink", "never"), "rounds": [RUN]},
    {"name": "overwrite_never_failed", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("copy", "never"), "rounds": [RUN]},
    {"name": "overwrite_never_declined", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("copy", "never"), "history": [{"status": True}], "rounds": [RUN]},
    {"name": "overwrite_always", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("copy", "always"), "rounds": [RUN]},
    {"name": "overwrite_always_move", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("move", "always"), "rounds": [RUN]},
    {"name": "overwrite_size_larger", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("copy", "size"), "rounds": [RUN]},
    {"name": "overwrite_size_smaller", "tree": {**MOVIE_TREE, MOVIE_TARGET: "a much longer old version"},
     "plan": _movie_plan("copy", "size"), "rounds": [RUN]},
    {"name": "latest_removes_versions",
     "tree": {**TV_TREE, SEASON_DIR + "Show - S01E02 - 第 2 集 - 720p.mkv": "old-720p",
              SEASON_DIR + "Show - S01E03 - 第 3 集 - 720p.mkv": "keep-other-episode"},
     "plan": _tv_plan("copy", "latest"), "rounds": [RUN]},
    {"name": "latest_single_file",
     "tree": {"downloads/Show.S01E02.1080p.mkv": "episode-two",
              SEASON_DIR + "Show - S01E02 - 第 2 集 - 720p.mkv": "old-720p",
              SEASON_DIR + "Show - S01E02 - 第 2 集 - 720p.chs.srt": "old-sub",
              SEASON_DIR + "Show - S01E03 - 第 3 集 - 720p.mkv": "keep-other-episode"},
     "plan": _episode_plan("latest"), "rounds": [RUN]},
    {"name": "tv_extra_overwritten",
     "tree": {**TV_TREE, SEASON_DIR + "Show - S01E02 - 第 2 集 - 1080p.chs.srt": "old-sub"},
     "plan": _tv_plan("move", "never"), "rounds": [RUN]},
    {"name": "planning_rejection", "tree": MOVIE_TREE,
     "plan": {**_movie_plan("copy", "never"), "items": [], "rejection_error": "未识别到媒体信息，无法整理"},
     "rounds": [RUN]},
    {"name": "skip_reason", "tree": MOVIE_TREE,
     "plan": {**_movie_plan("copy", "never"), "items": [], "skip_reason": "源目录中没有可整理的媒体文件"},
     "rounds": [RUN]},
    {"name": "retry_then_success", "tree": {}, "snapshot_tree": MOVIE_TREE, "plan": _movie_plan("copy", "never"),
     "rounds": [RUN, {"op": "write", "files": MOVIE_TREE}, {"op": "claim", "lease": "lease-2"}, RUN]},
    {"name": "retry_exhausted", "tree": {}, "snapshot_tree": MOVIE_TREE, "retry_count": MAX_FAILED_RETRIES,
     "plan": _movie_plan("copy", "never"),
     "rounds": [RUN, {"op": "request_retry"}, {"op": "write", "files": MOVIE_TREE}, {"op": "claim", "lease": "lease-2"},
                RUN]},
    {"name": "failure_counts_previous", "tree": {**MOVIE_TREE, MOVIE_TARGET: "old"},
     "plan": _movie_plan("copy", "never"), "history": [{"status": False, "retry_count": 1}], "rounds": [RUN]},
    {"name": "settling_replay", "tree": MOVIE_TREE, "plan": _movie_plan("copy", "never"),
     "rounds": [{"op": "run", "interrupt_settlement": True}, RUN]},
    {"name": "missing_meta_isolated", "tree": MOVIE_TREE, "plan": {**_movie_plan("copy", "never"), "drop_meta": True},
     "rounds": [RUN]},
    {"name": "lease_lost", "tree": MOVIE_TREE, "plan": _movie_plan("copy", "never"),
     "rounds": [{"op": "run", "lease": "other-lease"}]},
]

# ---------------------------------------------------------------------------
# 仓储操作序列（规划拒绝计划上的 reject 步骤，序号决定操作标识）
# ---------------------------------------------------------------------------
REPOSITORY_SEQUENCES: list[dict[str, Any]] = [
    {"name": "step_lifecycle", "ops": [
        {"op": "prepare", "ordinal": 0},
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "start", "ordinal": 0, "attempt": "a2"},
        {"op": "complete", "ordinal": 0, "attempt": "a2", "result": {"error": "x"}},
        {"op": "complete", "ordinal": 0, "attempt": "a1", "result": {"error": "x"}},
        {"op": "complete", "ordinal": 0, "attempt": "a1", "result": {"error": "y"}},
        {"op": "checkpoint", "ordinals": [0], "outcome": "failed"},
        {"op": "checkpoint", "ordinals": [0], "outcome": "failed"},
        {"op": "snapshot"},
    ]},
    {"name": "defer_resume_exhaust", "ops": [
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "defer", "ordinal": 0, "attempt": "a1", "error": "磁盘已满", "evidence": {"state": "not_applied"}},
        {"op": "start", "ordinal": 0, "attempt": "a2"},
        {"op": "claim", "lease": "lease-2"},
        {"op": "resume", "ordinal": 0, "attempt": "a3", "lease": "lease-2"},
        {"op": "exhaust", "ordinal": 0, "attempt": "a3", "lease": "lease-2", "error": "仍然失败"},
        {"op": "snapshot"},
        {"op": "request_retry", "reason": "已腾出空间", "by": "admin"},
        {"op": "request_retry", "reason": "重复请求", "by": "admin"},
        {"op": "snapshot"},
    ]},
    {"name": "manual_review_applied", "ops": [
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "manual_review", "ordinal": 0, "attempt": "a1", "error": "外部结果未知",
         "evidence": {"observe_error": "超时"}},
        {"op": "list", "state": "manual_review", "page": 1, "page_size": 30},
        {"op": "list", "state": "retry_wait", "page": 1, "page_size": 30},
        {"op": "get_review"},
        {"op": "resolve", "ordinal": 0, "decision": "applied", "actor": "admin", "reason": "已人工确认"},
        {"op": "resolve", "ordinal": 0, "decision": "applied", "actor": "admin", "reason": "已人工确认",
         "result": {"error": "x"}},
        {"op": "resolve", "ordinal": 0, "decision": "applied", "actor": "admin", "reason": "已人工确认",
         "result": {"error": "x"}},
        {"op": "list", "state": "retry_wait", "page": 1, "page_size": 30},
        {"op": "get_review"},
        {"op": "snapshot"},
    ]},
    {"name": "manual_review_not_applied", "ops": [
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "manual_review", "ordinal": 0, "attempt": "a1", "error": "外部结果未知", "evidence": None},
        {"op": "resolve", "ordinal": 0, "decision": "not_applied", "actor": "admin", "reason": "确认未执行"},
        {"op": "resolve", "ordinal": 0, "decision": "applied", "actor": "admin", "reason": "改判",
         "result": {"error": "x"}},
        {"op": "snapshot"},
    ]},
    {"name": "manual_review_discard", "ops": [
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "manual_review", "ordinal": 0, "attempt": "a1", "error": "外部结果未知", "evidence": None},
        {"op": "request_retry", "reason": "未确认", "by": "admin"},
        {"op": "discard", "ordinal": 1},
        {"op": "discard", "ordinal": 0},
        {"op": "discard", "ordinal": 0},
        {"op": "snapshot"},
    ]},
    {"name": "isolate_unhandled", "ops": [
        {"op": "isolate", "error": "意外异常：boom"},
        {"op": "isolate", "error": "第二次"},
        {"op": "get_review"},
        {"op": "list", "state": "manual_review", "page": 1, "page_size": 1},
        {"op": "list", "state": "manual_review", "page": 2, "page_size": 1},
        {"op": "snapshot"},
    ]},
    {"name": "lease_fencing", "ops": [
        {"op": "prepare", "ordinal": 0, "lease": "stale"},
        {"op": "prepare", "ordinal": 1},
        {"op": "prepare", "ordinal": 0},
        {"op": "start", "ordinal": 0, "attempt": "a1", "lease": "stale"},
        {"op": "expire"},
        {"op": "start", "ordinal": 0, "attempt": "a1"},
        {"op": "isolate", "error": "过期"},
        {"op": "snapshot"},
    ]},
]


# ---------------------------------------------------------------------------
# HTTP 接口（请求中的 ``<op:N>`` 为拒绝计划第 N 个步骤的操作标识，``<review_op>`` 为当前复核步骤）
# ---------------------------------------------------------------------------
PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "manager": {"id": 2, "name": "manager", "is_superuser": False, "permissions": {"manage": True}},
    "viewer": {"id": 3, "name": "viewer", "is_superuser": False, "permissions": {"discovery": True}},
}
STORAGES = [{"type": "local", "name": "本地"}]
REVIEWS = "/transfer/tasks/manual-reviews"
REVIEW = f"/transfer/tasks/{TASK_ID}/manual-review"
HISTORY = "/transfer/manual/history"


def req(method: str, path: str, body: Any = None, *, user: str = "manager", raw: str | None = None,
        query: dict[str, str] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": method, "path": path, "user": user}
    if body is not None:
        out["body"] = body
    if raw is not None:
        out["raw"] = raw
    if query is not None:
        out["query"] = query
    return out


def _fileitem(path: str, kind: str = "file") -> dict[str, Any]:
    return {"storage": "local", "path": path, "type": kind, "name": path.rsplit("/", 1)[-1]}


def _history(src: str, dest: str | None, *, mode: str, status: bool, src_item: bool = True) -> dict[str, Any]:
    return {"src": src, "dest": dest, "src_storage": "local", "dest_storage": "local" if dest else None,
            "mode": mode, "status": status, "title": src.rsplit("/", 1)[-1], "date": FIXED_LOCAL,
            "src_fileitem": _fileitem(src) if src_item else None,
            "dest_fileitem": _fileitem(dest) if dest else None}


REVIEW_SETUP = [{"op": "prepare", "ordinal": 0}, {"op": "start", "ordinal": 0, "attempt": "a1"}]
LONG_REASON = "因" * 2001

API_SCENARIOS: list[dict[str, Any]] = [
    {"name": "review_flow", "setup": [*REVIEW_SETUP, {
        "op": "manual_review", "ordinal": 0, "attempt": "a1", "error": " 外部结果\n\t未知 ",
        "evidence": {"observe_error": "超时"}}], "requests": [
        req("GET", REVIEWS),
        req("GET", REVIEWS, query={"state": "retry_wait", "page": "1", "page_size": "100"}),
        req("GET", REVIEWS, query={"state": "failed", "page": "0", "page_size": "101"}),
        req("GET", REVIEWS, user="viewer"),
        req("GET", REVIEW, user="admin"),
        req("GET", "/transfer/tasks/missing/manual-review"),
        req("POST", REVIEW, raw=""),
        req("POST", REVIEW, raw="[1]"),
        req("POST", REVIEW, {}),
        req("POST", REVIEW, {"operation_id": "  ", "decision": "maybe", "reason": 1, "result_payload": [1],
                             "extra": 1}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "applied"}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "applied", "result_payload": None}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "not_applied", "reason": LONG_REASON}),
        req("POST", REVIEW, {"operation_id": "nope", "decision": "not_applied"}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "failed"}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "applied"}, user="viewer"),
        req("POST", REVIEW, {"operation_id": " <op:0> ", "decision": "applied", "reason": " 已人工确认 ",
                             "result_payload": {"error": "x", "nested": {"n": [1, 2.5, None, True]}}}),
        req("GET", REVIEW),
        req("GET", REVIEWS),
        req("GET", REVIEWS, query={"state": "retry_wait"}),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:0>"}),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "not_applied"}),
    ]},
    {"name": "review_not_applied", "setup": [*REVIEW_SETUP, {
        "op": "manual_review", "ordinal": 0, "attempt": "a1", "error": "   ", "evidence": None}], "requests": [
        req("GET", REVIEW),
        req("POST", REVIEW, {"operation_id": "<op:0>", "decision": "not_applied", "result_payload": {"a": 1}},
            user="admin"),
        req("GET", REVIEW),
        req("GET", REVIEWS, query={"state": "retry_wait", "page": "2", "page_size": "1"}),
    ]},
    {"name": "review_discard", "setup": [*REVIEW_SETUP, {
        "op": "manual_review", "ordinal": 0, "attempt": "a1", "error": "外部结果未知", "evidence": None}],
     "requests": [
        req("POST", REVIEW + "/discard", {}),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:0>", "reason": LONG_REASON, "x": 1}),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:0>", "reason": None}),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:1>"}),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:0>"}, user="viewer"),
        req("POST", REVIEW + "/discard", {"operation_id": " <op:0> ", "reason": " 放弃 "}),
        req("GET", REVIEW),
        req("POST", REVIEW + "/discard", {"operation_id": "<op:0>"}),
        req("GET", REVIEWS),
    ]},
    {"name": "review_isolated", "setup": [{"op": "isolate", "error": "意外异常：boom"}], "requests": [
        req("GET", REVIEWS),
        req("POST", REVIEW, {"operation_id": "<review_op>", "decision": "applied", "result_payload": {}}),
        req("POST", REVIEW, {"operation_id": "<review_op>", "decision": "not_applied", "reason": "未执行"}),
        req("GET", REVIEWS, query={"state": "retry_wait"}),
    ]},
    {"name": "manual_history", "history": [
        _history("/downloads/a/A.mkv", "/media/A/A.mkv", mode="move", status=True),
        _history("/downloads/b/B.mkv", "/media/B/B.mkv", mode="copy", status=True),
        _history("/downloads/c/C.mkv", None, mode="copy", status=False),
        _history("/downloads/d/D.mkv", "/media/D/D.mkv", mode="copy", status=True, src_item=False),
    ], "requests": [
        req("POST", HISTORY, {}),
        req("POST", HISTORY, {"logid": 1}),
        req("POST", HISTORY, {"logid": "2"}),
        req("POST", HISTORY, {"logids": [1, 2]}),
        req("POST", HISTORY, {"logids": [2, 99]}),
        req("POST", HISTORY, {"logid": 4}),
        req("POST", HISTORY, {"logid": 3}),
        req("POST", HISTORY, {"logid": 0, "fileitem": _fileitem("/downloads", "dir")}),
        req("POST", HISTORY, {"fileitems": [{"path": "/downloads/b/B.mkv", "type": "file"},
                                            _fileitem("/downloads/b/B.mkv"), {"path": ""}],
                              "fileitem": _fileitem("/downloads/a/A.mkv")}),
        req("POST", HISTORY, {"fileitems": [], "fileitem": _fileitem("/media", "dir")}),
        req("POST", HISTORY, {"fileitem": _fileitem("/media/A/A.mkv")}),
        req("POST", HISTORY, {"fileitem": _fileitem("/media/B/B.mkv")}),
        req("POST", HISTORY, {"logids": [], "logid": 2}),
        req("POST", HISTORY, {"logids": "x", "logid": "y", "fileitem": 1, "fileitems": [None, 2, {"size": "z"}],
                              "season": "s", "scrape": "maybe", "skip_success": None, "target_path": 5,
                              "media_source": "nowhere", "unknown": 1}),
        req("POST", HISTORY, {"media_source": "themoviedb"}),
        req("POST", HISTORY, {"media_source": "themoviedb", "media_id": "0"}),
        req("POST", HISTORY, {"source": "themoviedb", "media_id": "100", "logid": 2}),
        req("POST", HISTORY, {"source": "nowhere", "media_id": "100", "logid": 2}),
        req("POST", HISTORY, {"logid": 1}, user="viewer"),
        req("POST", HISTORY, raw="[1]"),
    ]},
]

# ---------------------------------------------------------------------------
# 规范化（Rust 端实现同一规则）
# ---------------------------------------------------------------------------
HEX64 = re.compile(r"[0-9a-f]{64}")
STAGE = re.compile(r"(\.?mp-(?:stage|backup)-)[0-9a-f]{24}")
VOLATILE_KEYS = {"modify_time", "modify_time_ns", "change_time_ns", "fileid"}


def normalize(document: Any, root: str) -> Any:
    """
    按排序后的键深度优先遍历：根目录写为 ``<ROOT>``，暂存名哈希写为 ``<hash>``，64 位十六进制按首次出现
    顺序编号，易变文件身份与尝试令牌写为占位符（等于固定源文件修改时间的 ``modify_time`` 保留原值）。
    """
    mapping: dict[str, str] = {}

    def text(value: str) -> str:
        value = STAGE.sub(lambda m: m.group(1) + "<hash>", value.replace(root, ROOT))

        def label(match: re.Match[str]) -> str:
            return mapping.setdefault(match.group(0), f"<sha:{len(mapping)}>")

        return HEX64.sub(label, value)

    def walk(value: Any) -> Any:
        if isinstance(value, dict):
            out = {}
            for key in sorted(value):
                item = value[key]
                if key in VOLATILE_KEYS and item is not None and item != SOURCE_MTIME:
                    out[key] = MASK
                elif key == "attempt_token" and item is not None:
                    out[key] = "<attempt>"
                else:
                    out[key] = walk(item)
            return out
        if isinstance(value, list):
            return [walk(item) for item in value]
        if isinstance(value, str):
            return text(value)
        return value

    return walk(document)


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> None:
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()


def _fixed_clocks() -> tuple[Any, Any, Any]:
    import datetime as dt  # noqa: PLC0415

    utc = dt.datetime.fromisoformat(FIXED_UTC)
    local = dt.datetime.strptime(FIXED_LOCAL, "%Y-%m-%d %H:%M:%S")

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: D102
            return utc.astimezone(tz) if tz is not None else local

    return FixedDatetime, (lambda: local), (lambda: utc)


def _source_item(path: str, size: int = 1024) -> dict[str, Any]:
    name = path.rsplit("/", 1)[-1]
    stem, _, ext = name.rpartition(".")
    return {"storage": "local", "path": path, "type": "file", "name": name, "basename": stem or name,
            "extension": ext if stem else "", "size": size, "modify_time": float(SOURCE_MTIME)}


def _error(error: BaseException) -> dict[str, Any]:
    return {"class": type(error).__name__, "message": str(error)}


def _engine(pg_url: str) -> Any:
    from sqlalchemy import create_engine  # noqa: PLC0415

    return create_engine(pg_url.replace("postgresql://", "postgresql+psycopg://", 1))


def _reset(factory: Any) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with factory() as session:
        for table in TABLES:
            session.execute(text(f"DELETE FROM {table}"))
            session.execute(text(f"ALTER SEQUENCE {table}_id_seq RESTART WITH 1"))
        session.commit()


def _tables(factory: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with factory() as session:
        for table in TABLES:
            order = "t.ordinal" if table == "transferexecutionstep" else "t.id"
            raw = session.execute(text(
                f"SELECT coalesce(json_agg(t ORDER BY {order}), '[]')::text FROM {table} t")).scalar_one()
            out[table] = json.loads(raw)
    return out


def _insert_pending(factory: Any, *, task_id: str, planning_input: Any, checkpoint: Any, lease: str,
                    retry_count: int = 0) -> None:
    from app.db.models.transferpending import TransferPending  # noqa: PLC0415

    with factory() as session:
        session.add(TransferPending(
            task_id=task_id, storage="local", src_path=planning_input.source_fileitem["path"],
            created_at="2026-08-27 09:00:00", updated_at="2026-08-27 09:00:00", state="planned",
            input_version=planning_input.schema_version, planning_input=planning_input.to_payload(),
            input_fingerprint=planning_input.fingerprint,
            checkpoint_version=checkpoint.schema_version, checkpoint_payload=checkpoint.to_payload(),
            planned_at="2026-08-27 09:00:00", lease_owner="worker", lease_token=lease,
            lease_expires_at=LEASE_EXPIRES, heartbeat_at="2026-08-27 01:00:00.000000",
            attempt_count=1, execution_state="not_started", retry_generation=0,
            retry_count=retry_count, settlement_revision=0,
        ))
        session.commit()


def _claim(factory: Any, task_id: str, lease: str) -> None:
    """``claim_task`` 的效果：取得新租约，执行状态不变。"""
    from sqlalchemy import text  # noqa: PLC0415

    with factory() as session:
        session.execute(text(
            "UPDATE transferpending SET lease_owner = 'worker', lease_token = :lease, lease_expires_at = :expires, "
            "heartbeat_at = :now, attempt_count = attempt_count + 1, updated_at = :local WHERE task_id = :task_id"),
            {"lease": lease, "expires": LEASE_EXPIRES, "now": LEASE_NOW, "local": FIXED_LOCAL, "task_id": task_id})
        session.commit()


# ---------------------------------------------------------------------------
# units
# ---------------------------------------------------------------------------
def child_units(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    _bootstrap(payload["python_repo"])
    from pydantic_core import to_jsonable_python  # noqa: PLC0415

    from app.application.classification.reference import apply_persisted_classification_snapshot  # noqa: PLC0415
    from app.application.transfer import checkpoint as checkpoint_codec  # noqa: PLC0415
    from app.application.transfer.execution import (  # noqa: PLC0415
        TransferExecutionCheckpoint,
        TransferExecutionConflictError,
        TransferStepIntent,
        build_transfer_overwrite_paths,
    )
    from app.application.transfer.history import failure_fields, success_fields  # noqa: PLC0415
    from app.application.transfer.workflow import TransferTask  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.chain.transfer.settlement import _build_transfer_result_settlement  # noqa: PLC0415
    from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.transfer import TransferInfo  # noqa: PLC0415

    intents = []
    for case in INTENT_CASES:
        intent = TransferStepIntent.create(**case)
        intents.append({"input": case, "operation_id": intent.operation_id,
                        "canonical": checkpoint_codec.canonical_json(dict(intent.payload))})
    checkpoints = []
    for case in CHECKPOINT_CASES:
        checkpoint = TransferExecutionCheckpoint.create(payload=case["payload"],
                                                        operation_ids=tuple(case["operation_ids"]),
                                                        skip_reason=case["skip_reason"])
        checkpoints.append({"input": case, "fingerprint": checkpoint.fingerprint,
                            "payload": checkpoint.to_payload()})
    overwrite = []
    for case in OVERWRITE_PATH_CASES:
        stage, backup = build_transfer_overwrite_paths(**case)
        overwrite.append({"input": case, "stage": stage, "backup": backup})

    source = _source_item("/downloads/Movie.2026.mkv")
    settlements = []
    for case in SETTLEMENT_CASES:
        fileitem = FileItem.model_validate(source)
        info = TransferInfo(fileitem=fileitem, transfer_type="copy", fail_list=[source["path"]],
                            **case["transferinfo"])
        frozen = info.model_dump(mode="json")
        outcome = "overwrite_skipped" if info.overwrite_skipped else "succeeded" if info.success else "failed"
        if case["checkpoint"] == "changed":
            frozen = {**frozen, "message": "被修改"}
        elif case["checkpoint"] == "failed_outcome":
            outcome, frozen = "failed", {**frozen, "success": False}
        elif case["checkpoint"] == "legacy":
            for key in ("failure_stage", "recovery_action", "cleanup_status", "cleanup_error"):
                frozen.pop(key, None)
            frozen["fileitem"] = {key: value for key, value in frozen["fileitem"].items()
                                  if key not in ("modify_time_ns", "change_time_ns")}
        checkpoint_payload: dict[str, Any] = {"outcome": outcome}
        if case["checkpoint"] != "without_transferinfo":
            checkpoint_payload["transferinfo"] = frozen
        checkpoint = TransferExecutionCheckpoint.create(payload=checkpoint_payload, operation_ids=("9" * 64,))
        task = TransferTask(fileitem=fileitem)
        task.bind_admission_task_id("task-unit")
        task.bind_execution_lease(owner_id="worker", lease_token="lease-unit")
        task.bind_execution_checkpoint(checkpoint)
        try:
            command = _build_transfer_result_settlement(task, info, overwrite_declined=case["overwrite_declined"])
            result: dict[str, Any] = {"ok": {"task_id": command.task_id, "lease_token": command.lease_token,
                                             "execution_fingerprint": command.execution_fingerprint,
                                             "outcome": command.outcome, "error": command.error}}
        except (TransferExecutionConflictError, ValueError) as error:
            result = {"error": _error(error)}
        settlements.append({"name": case["name"], "transferinfo": info.model_dump(mode="json"),
                            "overwrite_declined": case["overwrite_declined"],
                            "checkpoint": checkpoint.to_payload(), "fingerprint": checkpoint.fingerprint,
                            "result": result})

    restore_meta = TransferChain._TransferChain__restore_meta_snapshot  # noqa: SLF001
    restore_media = TransferChain._TransferChain__restore_mediainfo_snapshot  # noqa: SLF001
    target = FileItem(storage="local", path="/library/x.mkv", type="file", name="x.mkv", basename="x",
                      extension="mkv", size=1024)
    success_info = TransferInfo(success=True, fileitem=FileItem.model_validate(source), target_item=target,
                                transfer_type="copy", file_list=[source["path"]], file_list_new=["/library/x.mkv"])
    failure_info = TransferInfo(success=False, fileitem=FileItem.model_validate(source), transfer_type="copy",
                                message="目标路径不可写", fail_list=[source["path"]])
    facts = []
    for title in META_TITLES:
        meta_object = MetaInfoPath(Path(title))
        meta_payload = to_jsonable_python(meta_object, serialize_unknown=True)
        for media_case in MEDIA_CASES:
            snapshot = checkpoint_codec.read_classification_snapshot(media_case["classification"],
                                                                     require_all_fields=True)
            media = apply_persisted_classification_snapshot(restore_media(media_case["media"], "MediaInfo"), snapshot)
            meta = restore_meta(meta_payload, type(meta_object).__name__)
            fileitem = FileItem.model_validate(source)
            ok = success_fields(fileitem=fileitem, mode="copy", meta=meta, mediainfo=media,
                                transferinfo=success_info, downloader="qb", download_hash="hash")
            failed = failure_fields(fileitem=fileitem, mode="copy", meta=meta, mediainfo=media,
                                    transferinfo=failure_info, retry_count=2, auto_paused=False)
            meta_only = failure_fields(fileitem=fileitem, mode="move", meta=meta, retry_count=1)
            facts.append({"meta_path": title, "meta_kind": type(meta_object).__name__, "meta": meta_payload,
                          "media_case": media_case["name"], "media": media_case["media"],
                          "classification": media_case["classification"],
                          "success": to_jsonable_python(ok), "failure": to_jsonable_python(failed),
                          "meta_only": to_jsonable_python(meta_only)})
    return {"intents": intents, "checkpoints": checkpoints, "overwrite_paths": overwrite,
            "settlements": settlements, "history_facts": facts,
            "history_context": {"source": source, "success_transferinfo": success_info.model_dump(mode="json"),
                                "failure_transferinfo": failure_info.model_dump(mode="json")}}


# ---------------------------------------------------------------------------
# repository
# ---------------------------------------------------------------------------
def child_repository(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    from sqlalchemy import text  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app.application.transfer.execution import (  # noqa: PLC0415
        TransferExecutionCheckpoint,
        TransferExecutionState,
        TransferManualReviewDecision,
        TransferStepIntent,
        TransferStepResult,
    )
    from app.application.transfer.workflow import TransferPlanCheckpoint, TransferPlanningInput  # noqa: PLC0415
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415

    _, local_clock, utc_clock = _fixed_clocks()
    engine = _engine(payload["db_url"])
    factory = sessionmaker(bind=engine, expire_on_commit=False)

    def step_dict(step: Any) -> Any:
        return {"operation_id": step.operation_id, "ordinal": step.ordinal, "state": step.state.value,
                "attempt_token": step.attempt_token, "attempt_count": step.attempt_count,
                "result": dict(step.result.payload) if step.result is not None else None,
                "last_error": step.last_error}

    def snapshot_dict(snapshot: Any) -> Any:
        if snapshot is None:
            return None
        return {"state": snapshot.state.value, "retry_generation": snapshot.retry_generation,
                "retry_count": snapshot.retry_count, "retry_due_at": snapshot.retry_due_at,
                "settlement_revision": snapshot.settlement_revision,
                "terminal_history_id": snapshot.terminal_history_id, "last_error": snapshot.last_error,
                "checkpoint": snapshot.checkpoint.to_payload() if snapshot.checkpoint else None,
                "steps": [step_dict(step) for step in snapshot.steps]}

    def review_dict(view: Any) -> Any:
        if view is None:
            return None
        return {"task_id": view.task_id, "source": {"storage": view.source.storage, "path": view.source.path},
                "state": view.state.value, "review_revision": view.review_revision,
                "step": {"operation_id": view.step.operation_id, "kind": view.step.kind, "intent": view.step.intent,
                         "evidence": view.step.evidence, "error": view.step.error}}

    sequences = []
    try:
        for index, sequence in enumerate(REPOSITORY_SEQUENCES):
            _reset(factory)
            task_id = f"repo-{index}"
            source = _source_item(f"/downloads/{sequence['name']}.mkv")
            planning_input = TransferPlanningInput(source_fileitem=source, requested_transfer_type="copy")
            checkpoint = TransferPlanCheckpoint(
                planning_input=planning_input, target_storage="local", root_target_path=source["path"],
                final_target_path=source["path"], resolved_transfer_type="copy", items=(),
                rejection_error="未识别到媒体信息")
            _insert_pending(factory, task_id=task_id, planning_input=planning_input, checkpoint=checkpoint,
                            lease=LEASE)
            seed = _tables(factory)
            repository = TransactionalTransferExecutionRepository(factory, local_clock=local_clock,
                                                                  lease_clock=utc_clock)

            def operation(ordinal: int, task_id: str = task_id, fingerprint: str = checkpoint.fingerprint) -> str:
                return TransferStepIntent.create(task_id=task_id, checkpoint_fingerprint=fingerprint, ordinal=ordinal,
                                                 phase="planning", kind="reject",
                                                 payload={"error": "未识别到媒体信息"}).operation_id

            def evidence(op: dict[str, Any], key: str = "evidence") -> Any:
                value = op.get(key)
                return TransferStepResult(payload=value) if value is not None else None

            results = []
            for op in sequence["ops"]:
                lease = op.get("lease", LEASE)
                name = op["op"]
                try:
                    if name == "prepare":
                        value: Any = step_dict(repository.prepare_step(
                            task_id=task_id, lease_token=lease,
                            intent=TransferStepIntent.create(
                                task_id=task_id, checkpoint_fingerprint=checkpoint.fingerprint,
                                ordinal=op["ordinal"], phase="planning", kind="reject",
                                payload={"error": "未识别到媒体信息"})))
                    elif name == "start":
                        value = step_dict(repository.start_step(task_id=task_id, lease_token=lease,
                                                                operation_id=operation(op["ordinal"]),
                                                                attempt_token=op["attempt"]))
                    elif name == "complete":
                        value = step_dict(repository.complete_step(
                            task_id=task_id, lease_token=lease, operation_id=operation(op["ordinal"]),
                            attempt_token=op["attempt"], result=evidence(op, "result")))
                    elif name == "resume":
                        value = step_dict(repository.resume_failed_step(
                            task_id=task_id, lease_token=lease, operation_id=operation(op["ordinal"]),
                            attempt_token=op["attempt"]))
                    elif name == "defer":
                        value = snapshot_dict(repository.defer_step(
                            task_id=task_id, lease_token=lease, operation_id=operation(op["ordinal"]),
                            attempt_token=op["attempt"], error=op["error"],
                            retry_due_at="2026-08-27 01:30:30.000000", evidence=evidence(op)))
                    elif name == "exhaust":
                        value = snapshot_dict(repository.exhaust_step(
                            task_id=task_id, lease_token=lease, operation_id=operation(op["ordinal"]),
                            attempt_token=op["attempt"], error=op["error"], evidence=evidence(op)))
                    elif name == "manual_review":
                        value = snapshot_dict(repository.mark_manual_review(
                            task_id=task_id, lease_token=lease, operation_id=operation(op["ordinal"]),
                            error=op["error"], evidence=evidence(op), attempt_token=op.get("attempt")))
                    elif name == "checkpoint":
                        value = snapshot_dict(repository.checkpoint_execution(
                            task_id=task_id, lease_token=lease,
                            checkpoint=TransferExecutionCheckpoint.create(
                                payload={"outcome": op["outcome"], "error": "未识别到媒体信息"},
                                operation_ids=tuple(operation(o) for o in op["ordinals"]))))
                    elif name == "request_retry":
                        res = repository.request_retry(task_id=task_id, reason=op["reason"], requested_by=op["by"])
                        value = {"accepted": res.accepted, "state": res.state.value,
                                 "retry_generation": res.retry_generation, "message": res.message}
                    elif name == "resolve":
                        res = repository.resolve_manual_review(
                            task_id=task_id, operation_id=operation(op["ordinal"]),
                            decision=TransferManualReviewDecision(op["decision"]), actor=op["actor"],
                            reason=op["reason"], result=evidence(op, "result"))
                        value = {"task_id": res.task_id, "operation_id": res.operation_id,
                                 "decision": res.decision.value, "state": res.state.value,
                                 "review_revision": res.review_revision}
                    elif name == "discard":
                        res = repository.discard_manual_review(task_id=task_id, operation_id=operation(op["ordinal"]),
                                                               actor="admin", reason="放弃")
                        value = {"task_id": res.task_id, "operation_id": res.operation_id,
                                 "discarded": res.discarded, "message": res.message}
                    elif name == "isolate":
                        value = repository.isolate_unhandled_failure(task_id=task_id, lease_token=lease,
                                                                     error=op["error"])
                    elif name == "list":
                        page = repository.list_manual_reviews(state=TransferExecutionState(op["state"]),
                                                              page=op["page"], page_size=op["page_size"])
                        value = {"items": [review_dict(item) for item in page.items], "total": page.total,
                                 "page": page.page, "page_size": page.page_size}
                    elif name == "get_review":
                        value = review_dict(repository.get_manual_review(task_id=task_id))
                    elif name == "snapshot":
                        value = snapshot_dict(repository.get_snapshot(task_id=task_id))
                    elif name == "claim":
                        _claim(factory, task_id, op["lease"])
                        value = None
                    elif name == "expire":
                        with factory() as session:
                            session.execute(text("UPDATE transferpending SET lease_expires_at = "
                                                 "'2000-01-01 00:00:00.000000' WHERE task_id = :t"), {"t": task_id})
                            session.commit()
                        value = None
                    else:
                        raise SystemExit(f"未知操作 {name}")
                    results.append({"op": op, "ok": value})
                except Exception as error:  # noqa: BLE001
                    results.append({"op": op, "error": _error(error)})
            sequences.append({"name": sequence["name"], "task_id": task_id,
                              "planning_input": planning_input.to_payload(), "checkpoint": checkpoint.to_payload(),
                              "seed": seed, "results": results, "tables": _tables(factory)})
    finally:
        engine.dispose()
    return {"sequences": sequences}


# ---------------------------------------------------------------------------
# scenarios
# ---------------------------------------------------------------------------
def _write_tree(root: Path, files: dict[str, str]) -> None:
    for relative, content in files.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        os.utime(path, (SOURCE_MTIME, SOURCE_MTIME))


def _tree(root: Path) -> list[dict[str, Any]]:
    entries = []
    inodes: dict[int, str] = {}
    for path in sorted(root.rglob("*"), key=lambda p: p.relative_to(root).as_posix()):
        relative = path.relative_to(root).as_posix()
        if path.is_symlink():
            entries.append({"path": relative, "kind": "symlink",
                            "target": os.readlink(path).replace(root.as_posix(), ROOT)})
        elif path.is_dir():
            entries.append({"path": relative, "kind": "dir"})
        else:
            stat = path.stat()
            entry: dict[str, Any] = {"path": relative, "kind": "file", "content": path.read_text(encoding="utf-8"),
                                     "nlink": stat.st_nlink}
            if stat.st_nlink > 1:
                entry["same_inode_as"] = inodes.setdefault(stat.st_ino, relative)
            entries.append(entry)
    return entries


def _build_plan(spec: dict[str, Any], root: str) -> tuple[Any, Any]:
    from pydantic_core import to_jsonable_python  # noqa: PLC0415

    from app.application.classification.reference import persisted_classification_snapshot  # noqa: PLC0415
    from app.application.transfer.workflow import (  # noqa: PLC0415
        TransferPlanCheckpoint,
        TransferPlanItem,
        TransferPlanningInput,
    )
    from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415

    plan = json.loads(json.dumps(spec["plan"]).replace("{root}", root))
    local = object.__new__(LocalStorage)

    def snapshot(path: str, kind: str) -> dict[str, Any]:
        item = local.get_item_strict(Path(path))
        assert item is not None, path
        data = item.model_dump(mode="json")
        data.update({"fileid": None, "modify_time_ns": None, "change_time_ns": None})
        if kind == "dir":
            data["modify_time"] = None
        return data

    source = snapshot(plan["source"], plan["kind"])
    meta_object = MetaInfoPath(Path(plan["meta_path"]))
    meta = to_jsonable_python(meta_object, serialize_unknown=True)
    options = {"scrape": None, "library_type_folder": None, "library_category_folder": None, "manual": False,
               "background": True, "username": None, "downloader": None, "download_hash": None,
               "cleanup_dest_fileitem": None, "_meta_kind": type(meta_object).__name__,
               "_mediainfo_kind": "MediaInfo", **plan.get("options", {})}
    media = plan["media"]
    planning_input = TransferPlanningInput(
        source_fileitem=source, meta=meta, mediainfo=media, target_storage="local",
        requested_transfer_type=plan["transfer_type"], need_notify=True, overwrite_mode=plan["overwrite_mode"],
        options=options)
    classification = plan.get("classification") or {}
    checkpoint = TransferPlanCheckpoint(
        planning_input=planning_input, target_storage="local", root_target_path=plan["root_target_path"],
        final_target_path=plan["final_target_path"], resolved_transfer_type=plan["transfer_type"],
        items=tuple(TransferPlanItem(sequence=index, source_fileitem=snapshot(item["source"], "file"),
                                     target_storage="local", target_path=item["target"])
                    for index, item in enumerate(plan["items"])),
        classification_snapshot=persisted_classification_snapshot(
            category_id=classification.get("category_id"), category_path=classification.get("category_path"),
            rule_id=classification.get("rule_id"), policy_revision=classification.get("policy_revision"),
            source=classification.get("source")),
        resolved_meta=None if plan.get("drop_meta") else meta, resolved_meta_kind=type(meta_object).__name__,
        resolved_mediainfo=media, resolved_mediainfo_kind="MediaInfo", need_notify=True,
        overwrite_mode=plan["overwrite_mode"], skip_reason=plan.get("skip_reason"),
        rejection_error=plan.get("rejection_error"))
    return planning_input, checkpoint


class _Python:
    """场景子进程中用到的 Python 版对象（导入一次）。"""

    def __init__(self) -> None:
        import app.chain.transfer.execution as execution  # noqa: PLC0415
        import app.db.adapters.chain as chain_adapter  # noqa: PLC0415
        import app.db.oper.transferhistory as history_oper  # noqa: PLC0415
        import app.modules.filemanager.transhandler as transhandler  # noqa: PLC0415
        from app.application import history  # noqa: PLC0415
        from app.application.history import retry  # noqa: PLC0415
        from app.application.transfer import execution as app_execution  # noqa: PLC0415
        from app.application.transfer import workflow  # noqa: PLC0415
        from app.application.transfer.recovery import TransferRecoveryCommand  # noqa: PLC0415
        from app.chain.transfer.checkpoint import restore_planned_task  # noqa: PLC0415
        from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
        from app.chain.transfer.settlement import _build_transfer_result_settlement  # noqa: PLC0415
        from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
        from app.db.oper.transferhistory import TransferHistoryOper  # noqa: PLC0415
        from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
        from app.schemas.file import FileItem  # noqa: PLC0415
        from app.schemas.transfer import TransferInfo  # noqa: PLC0415

        self.execution = execution
        self.chain_adapter = chain_adapter
        self.history = history
        self.retry = retry
        self.app_execution = app_execution
        self.workflow = workflow
        self.recovery = TransferRecoveryCommand
        self.restore_planned_task = restore_planned_task
        self.restore_meta = TransferChain._TransferChain__restore_meta_snapshot  # noqa: SLF001
        self.restore_media = TransferChain._TransferChain__restore_mediainfo_snapshot  # noqa: SLF001
        self.build_settlement = _build_transfer_result_settlement
        self.repository_cls = TransactionalTransferExecutionRepository
        self.history_oper = TransferHistoryOper
        self.local = LocalStorage
        self.handler = transhandler.TransHandler
        self.file_item = FileItem
        self.transfer_info = TransferInfo

        from app.runtime.config import settings  # noqa: PLC0415
        from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

        # 文件系统代理关闭：本地存储直接调用（Rust 端同样不经代理）。
        overrides = {"FS_PROXY_ENABLED": False}
        configure_runtime_setting_provider(
            lambda key, *default: overrides[key] if key in overrides else getattr(settings, key))
        fixed_datetime, self.local_clock, self.utc_clock = _fixed_clocks()
        execution.datetime = fixed_datetime  # type: ignore[attr-defined]
        chain_adapter.datetime = fixed_datetime  # type: ignore[attr-defined]

        class FixedTime:
            """整理历史 ``date`` 列取 ``time.strftime(..., time.localtime())``。"""

            @staticmethod
            def localtime(*_args: Any) -> Any:
                import time  # noqa: PLC0415

                return time.strptime(FIXED_LOCAL, "%Y-%m-%d %H:%M:%S")

            @staticmethod
            def strftime(fmt: str, value: Any) -> str:
                import time  # noqa: PLC0415

                return time.strftime(fmt, value)

        history_oper.time = FixedTime  # type: ignore[attr-defined]
        # 无插件：拦截与覆盖检查事件都没有处理器；整理进度不展示。
        transhandler.TransHandler._TransHandler__intercept_transfer = (  # noqa: SLF001
            lambda *_args, **_kwargs: (True, ""))
        transhandler.eventmanager.send_event = lambda *_args, **_kwargs: None
        LocalStorage._LocalStorage__should_show_progress = lambda *_args: False  # noqa: SLF001
        from app.application.configuration import (  # noqa: PLC0415
            TransferRetryConfig,
            configure_transfer_retry_config,
        )

        configure_transfer_retry_config(lambda: TransferRetryConfig(max_failed_retries=MAX_FAILED_RETRIES))


def _run_task(py: _Python, *, factory: Any, repository: Any, lease: str,  # noqa: C901, PLR0912, PLR0915
              interrupt: bool) -> dict[str, Any]:
    """
    ``__handle_planned_transfer`` + ``__default_callback`` 的持久部分 + ``__handle_transfer_execution_error``。
    """
    from sqlalchemy import text  # noqa: PLC0415

    from app.db.adapters.chain import TransactionalChainDurableEventWriter, _StagingTransferHistoryRepository  # noqa: PLC0415

    with factory() as session:
        row = session.execute(text("SELECT checkpoint_payload::text FROM transferpending WHERE task_id = :t"),
                              {"t": TASK_ID}).scalar_one()
    checkpoint = py.workflow.TransferPlanCheckpoint.from_payload(json.loads(row))
    fileitem = py.file_item.model_validate(checkpoint.planning_input.source_fileitem)
    task = py.workflow.TransferTask(fileitem=fileitem)
    task.bind_admission_task_id(TASK_ID)
    task.bind_execution_lease(owner_id="worker", lease_token=lease)
    info_cls = py.transfer_info
    terminal_settled = False

    def failure(message: str) -> Any:
        return info_cls(success=False, message=message, fileitem=fileitem, fail_list=[fileitem.path],
                        transfer_type=checkpoint.resolved_transfer_type, need_notify=checkpoint.need_notify)

    try:
        task.bind_planning_input(checkpoint.planning_input)
        task.bind_plan_checkpoint(checkpoint)
        py.restore_planned_task(task, restore_meta=py.restore_meta, restore_media=py.restore_media)
        meta, media = task.meta, task.mediainfo
        snapshot = repository.get_snapshot(task_id=TASK_ID)
        if snapshot is not None and snapshot.state is py.app_execution.TransferExecutionState.SETTLING:
            frozen = snapshot.checkpoint.payload.get("transferinfo")
            info = (info_cls.model_validate(frozen) if isinstance(frozen, dict)
                    else failure(str(snapshot.checkpoint.payload.get("error") or "整理失败")))
            task.bind_execution_checkpoint(snapshot.checkpoint)
        else:
            runner = py.execution._DurableTransferStepRunner(  # noqa: SLF001
                task_id=TASK_ID, lease_token=lease, checkpoint_fingerprint=checkpoint.fingerprint,
                repository=repository)
            if checkpoint.rejection_error:
                evidence = py.app_execution.TransferStepResult(payload={"error": checkpoint.rejection_error})
                runner.run(phase="planning", kind="reject", payload={"error": checkpoint.rejection_error},
                           execute=lambda: evidence,
                           observe=lambda: py.app_execution.TransferOperationObservation(
                               state=py.app_execution.TransferOperationObservationState.APPLIED,
                               evidence=evidence))
                info = failure(checkpoint.rejection_error)
                task.bind_execution_checkpoint(runner.checkpoint(info))
            else:
                local = object.__new__(py.local)
                try:
                    info = py.handler().execute_transfer_plan(checkpoint, meta=meta, mediainfo=media,
                                                              source_oper=local, target_oper=local,
                                                              step_runner=runner)
                    task.bind_execution_checkpoint(runner.checkpoint(info))
                except py.execution._TransferRetryExhausted as error:  # noqa: SLF001
                    task.bind_execution_checkpoint(error.snapshot.checkpoint)
                    info = failure("整理操作多次失败，请稍后重试")
        executed_steps = _tables(factory)["transferexecutionstep"]
        # __default_callback 的持久部分（结果事件与通知属于 #48，这里 topic 为空）。
        with factory() as session:
            transferhis = _StagingTransferHistoryRepository(py.history_oper(session))
            overwrite_declined = False
            if not info.success and info.overwrite_skipped and fileitem.path:
                try:
                    found = py.retry.resolve_history(fileitem.path, storage=fileitem.storage,
                                                     transfer_history_oper=transferhis)
                    overwrite_declined = bool(found and found.status)
                except Exception:  # noqa: BLE001
                    overwrite_declined = False
            settlement = py.build_settlement(task, info, overwrite_declined=overwrite_declined)
            previous = (transferhis.get_by_src(fileitem.path, fileitem.storage)
                        if not info.success and not overwrite_declined else None)
        if interrupt:
            raise RuntimeError("模拟结算中断")
        writer = TransactionalChainDurableEventWriter(factory)
        mode = info.transfer_type or ""
        downloader = checkpoint.planning_input.options.get("downloader")
        download_hash = checkpoint.planning_input.options.get("download_hash")
        failure_count = 0
        if not info.success and overwrite_declined:
            stage = lambda staging: staging.get_success_by_src(fileitem.path, fileitem.storage)  # noqa: E731
        elif not info.success:
            failure_count = py.retry.next_failed_retry_count(
                previous, src_path=fileitem.path, storage=fileitem.storage, file_size=fileitem.size,
                file_modify_time=fileitem.modify_time, fileid=fileitem.fileid)
            stage = lambda staging: py.history.add_transfer_fail(  # noqa: E731
                fileitem=fileitem, mode=mode, downloader=downloader, download_hash=download_hash, meta=meta,
                mediainfo=media, transferinfo=info, retry_count=failure_count,
                auto_paused=failure_count >= MAX_FAILED_RETRIES, transfer_history_oper=staging)
        else:
            stage = lambda staging: py.history.add_transfer_success(  # noqa: E731
                fileitem=fileitem, mode=mode, downloader=downloader, download_hash=download_hash, meta=meta,
                mediainfo=media, transferinfo=info, transfer_history_oper=staging)
        result = writer.transfer_result(topic=None, stage_history=stage, event_payload={}, publish=None,
                                        settlement=settlement)
        terminal_settled = True
        if info.success:
            py.retry.clear_transfer_failures(fileitem.path, fileitem.storage)
        elif not overwrite_declined:
            py.retry.record_transfer_failure(fileitem.path, fileitem.storage, file_size=fileitem.size,
                                             file_modify_time=fileitem.modify_time, fileid=fileitem.fileid)
        return {"status": bool(info.success), "message": "" if info.success else (info.message or ""),
                "settlement": {"history_id": result.history_id, "settlement_revision": result.settlement_revision,
                               "pending_deleted": result.pending_deleted, "already_settled": result.already_settled},
                "overwrite_declined": overwrite_declined, "retry_count": failure_count, "steps": executed_steps,
                "transferinfo": info.model_dump(mode="json")}
    except Exception as error:  # noqa: BLE001
        excluded = (py.workflow.TransferAdmissionConflictError, py.workflow.TransferLeaseLostError,
                    py.app_execution.TransferExecutionConflictError,
                    py.app_execution.TransferExecutionLeaseLostError,
                    py.execution._TransferRetryDeferred, py.execution._TransferRetryExhausted,  # noqa: SLF001
                    py.execution._TransferManualReviewRequired)  # noqa: SLF001
        if not terminal_settled and not isinstance(error, excluded) and repository.isolate_unhandled_failure(
                task_id=TASK_ID, lease_token=lease, error=str(error)):
            error = py.execution._TransferManualReviewRequired(str(error))  # noqa: SLF001
        manual = isinstance(error, py.execution._TransferManualReviewRequired)  # noqa: SLF001
        py.recovery(repository).discard_conflict(task_id=TASK_ID, lease_token=lease, error=error)
        return {"status": False,
                "message": "整理任务已转入人工复核，请打开整理队列查看详情" if manual else "整理任务处理失败，请稍后重试",
                "error": _error(error), "manual_review": manual}


def child_scenarios(payload: dict[str, Any]) -> dict[str, Any]:
    _bootstrap(payload["python_repo"])
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app.db.models.transferhistory import TransferHistory  # noqa: PLC0415

    py = _Python()
    base = Path(tempfile.mkdtemp(prefix="mp47-"))
    engine = _engine(payload["db_url"])
    factory = sessionmaker(bind=engine, expire_on_commit=False)
    scenarios = []
    try:
        for spec in SCENARIOS:
            py.retry._failed_retry_counts.clear()  # noqa: SLF001
            _reset(factory)
            root = base / spec["name"]
            root.mkdir()
            _write_tree(root, spec.get("snapshot_tree") or spec["tree"])
            planning_input, checkpoint = _build_plan(spec, root.as_posix())
            if spec.get("snapshot_tree") is not None:
                shutil.rmtree(root)
                root.mkdir()
                _write_tree(root, spec["tree"])
            _insert_pending(factory, task_id=TASK_ID, planning_input=planning_input, checkpoint=checkpoint,
                            lease=LEASE, retry_count=spec.get("retry_count", 0))
            source = planning_input.source_fileitem
            for history in spec.get("history", []):
                with factory() as session:
                    session.add(TransferHistory(
                        src=source["path"], src_storage="local", src_fileitem=source, mode="copy", type="电影",
                        title="Movie", year="2026", status=history["status"], retry_count=history.get("retry_count"),
                        date="2026-08-26 10:00:00", dest=root.as_posix() + "/library/old.mkv", dest_storage="local",
                        errmsg=None if history["status"] else "旧失败"))
                    session.commit()
            seed = _tables(factory)
            repository = py.repository_cls(factory, local_clock=py.local_clock, lease_clock=py.utc_clock)
            lease = LEASE
            rounds = []
            for round_spec in spec["rounds"]:
                if round_spec["op"] == "write":
                    _write_tree(root, round_spec["files"])
                    rounds.append({"op": "write"})
                elif round_spec["op"] == "request_retry":
                    res = repository.request_retry(task_id=TASK_ID, reason="用户重试", requested_by="admin")
                    rounds.append({"op": "request_retry", "accepted": res.accepted, "state": res.state.value,
                                   "retry_generation": res.retry_generation, "message": res.message})
                elif round_spec["op"] == "claim":
                    lease = round_spec["lease"]
                    _claim(factory, TASK_ID, lease)
                    rounds.append({"op": "claim"})
                else:
                    outcome = _run_task(py, factory=factory, repository=repository,
                                        lease=round_spec.get("lease", lease),
                                        interrupt=round_spec.get("interrupt_settlement", False))
                    rounds.append({"op": "run", **outcome})
            scenarios.append(normalize({
                "name": spec["name"], "spec": spec, "planning_input": planning_input.to_payload(),
                "checkpoint": checkpoint.to_payload(), "seed": seed, "rounds": rounds, "files": _tree(root),
                "tables": _tables(factory),
            }, root.as_posix()))
    finally:
        engine.dispose()
        shutil.rmtree(base)
    return {"scenarios": scenarios}


# ---------------------------------------------------------------------------
# api
# ---------------------------------------------------------------------------
def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api import context as api_context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import transfer as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application import configuration  # noqa: PLC0415
    from app.application.security import user as user_module  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415
    from app.application.transfer.execution import TransferStepIntent, TransferStepResult  # noqa: PLC0415
    from app.application.transfer.workflow import TransferPlanCheckpoint, TransferPlanningInput  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
    from app.db.models.transferhistory import TransferHistory  # noqa: PLC0415
    from app.db.session import SessionFactory, async_session_scope  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415
    from app.schemas.types import SystemConfigKey  # noqa: PLC0415

    _, local_clock, utc_clock = _fixed_clocks()
    engine = _engine(payload["db_url"])
    factory = sessionmaker(bind=engine, expire_on_commit=False)

    class MemoryRepository:
        """系统配置的内存实现。"""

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

    configuration.configure_system_config(StorageAwareSystemConfigService(
        repository=MemoryRepository({"Storages": STORAGES}), async_executor=SyncExecutor()))
    configuration.configure_transfer_retry_config(
        lambda: configuration.TransferRetryConfig(max_failed_retries=MAX_FAILED_RETRIES))

    transfer_repository = TransactionalTransferHistoryRepository(sync_session=SessionFactory,
                                                                 async_session=async_session_scope)
    repository = TransactionalTransferExecutionRepository(factory, local_clock=local_clock, lease_clock=utc_clock)
    host = SimpleNamespace(history=SimpleNamespace(transfer_repository=transfer_repository,
                                                   transfer_execution_repository=repository))
    chain = TransferChain.__new__(TransferChain)
    chain.transfer_history_repository = transfer_repository
    endpoint.TransferChain = lambda: chain  # type: ignore[attr-defined]

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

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

    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/transfer")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[access.verify_token] = token
    app.dependency_overrides[endpoint.verify_token] = token
    app.dependency_overrides[api_context.get_host_runtime] = lambda: host
    client = TestClient(app, raise_server_exceptions=False)

    source = _source_item("/downloads/review.mkv")
    planning_input = TransferPlanningInput(source_fileitem=source, requested_transfer_type="copy")
    checkpoint = TransferPlanCheckpoint(
        planning_input=planning_input, target_storage="local", root_target_path=source["path"],
        final_target_path=source["path"], resolved_transfer_type="copy", items=(), rejection_error="未识别到媒体信息")

    def operation(ordinal: int) -> str:
        return TransferStepIntent.create(task_id=TASK_ID, checkpoint_fingerprint=checkpoint.fingerprint,
                                         ordinal=ordinal, phase="planning", kind="reject",
                                         payload={"error": "未识别到媒体信息"}).operation_id

    def setup(op: dict[str, Any]) -> None:
        name = op["op"]
        if name == "prepare":
            repository.prepare_step(task_id=TASK_ID, lease_token=LEASE, intent=TransferStepIntent.create(
                task_id=TASK_ID, checkpoint_fingerprint=checkpoint.fingerprint, ordinal=op["ordinal"],
                phase="planning", kind="reject", payload={"error": "未识别到媒体信息"}))
        elif name == "start":
            repository.start_step(task_id=TASK_ID, lease_token=LEASE, operation_id=operation(op["ordinal"]),
                                  attempt_token=op["attempt"])
        elif name == "manual_review":
            evidence = TransferStepResult(payload=op["evidence"]) if op["evidence"] is not None else None
            repository.mark_manual_review(task_id=TASK_ID, lease_token=LEASE, operation_id=operation(op["ordinal"]),
                                          error=op["error"], evidence=evidence, attempt_token=op["attempt"])
        elif name == "isolate":
            repository.isolate_unhandled_failure(task_id=TASK_ID, lease_token=LEASE, error=op["error"])
        else:
            raise SystemExit(f"未知准备操作 {name}")

    scenarios = []
    try:
        for scenario in API_SCENARIOS:
            _reset(factory)
            if scenario.get("setup"):
                _insert_pending(factory, task_id=TASK_ID, planning_input=planning_input, checkpoint=checkpoint,
                                lease=LEASE)
                for op in scenario["setup"]:
                    setup(op)
            with factory() as session:
                for row in scenario.get("history", []):
                    session.add(TransferHistory(**row))
                session.commit()
            seed = _tables(factory)
            review = repository.get_manual_review(task_id=TASK_ID)
            substitutions = {"<op:0>": operation(0), "<op:1>": operation(1),
                             "<review_op>": review.step.operation_id if review else "<none>"}

            def substitute(text: str, substitutions: dict[str, str] = substitutions) -> str:
                for key, value in substitutions.items():
                    text = text.replace(key, value)
                return text

            exchanges = []
            for spec in scenario["requests"]:
                request = json.loads(substitute(json.dumps(spec, ensure_ascii=False)))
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
                exchanges.append({"request": request,
                                  "response": {"status": response.status_code, "json": response.json()}})
            scenarios.append({"name": scenario["name"], "seed": seed, "exchanges": exchanges,
                              "tables": _tables(factory)})
    finally:
        engine.dispose()
    return {"principals": PRINCIPALS, "storages": STORAGES, "scenarios": scenarios}


CHILDREN = {"units": child_units, "repository": child_repository, "scenarios": child_scenarios,
            "api": child_api}


def _pg_env(pg_url: str, database: str) -> dict[str, str]:
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": database}


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除。"""
    import psycopg  # noqa: PLC0415

    name = f"{prefix}_{os.getpid()}_{secrets.token_hex(4)}"
    with psycopg.connect(pg_url, autocommit=True) as conn:
        conn.execute(f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
        with psycopg.connect(target, autocommit=True) as conn:
            conn.execute(baseline)
        return func(target, _pg_env(pg_url, name))
    finally:
        with psycopg.connect(pg_url, autocommit=True) as conn:
            conn.execute(f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


def _run_child(mode: str, python_repo: str, extra: dict[str, Any] | None = None,
               extra_env: dict[str, str] | None = None) -> Any:
    tmp = tempfile.mkdtemp(prefix="mp47c-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **(extra_env or {})}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo, **(extra or {})}), env=env, cwd=tmp,
            capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-8000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {"sha": _git(python_repo, "rev-parse", "HEAD"),
                "dirty": bool(_git(python_repo, "status", "--porcelain"))},
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in ("pydantic", "sqlalchemy")},
        "clock": {"utc": FIXED_UTC, "local": FIXED_LOCAL, "timezone": TIMEZONE},
        "max_failed_retries": MAX_FAILED_RETRIES,
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1, sort_keys=True) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t47")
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
    units = _run_child("units", python_repo)
    repository = _with_database(args.pg_url, args.pg_prefix,
                                lambda url, env: _run_child("repository", python_repo, {"db_url": url}, env))
    scenarios = _with_database(args.pg_url, args.pg_prefix,
                               lambda url, env: _run_child("scenarios", python_repo, {"db_url": url}, env))
    _write(output / "units.json", {"meta": _meta(python_repo, {
        "intents": len(units["intents"]), "checkpoints": len(units["checkpoints"]),
        "overwrite_paths": len(units["overwrite_paths"]), "settlements": len(units["settlements"]),
        "history_facts": len(units["history_facts"])}), **units})
    operations = sum(len(sequence["results"]) for sequence in repository["sequences"])
    _write(output / "repository.json", {"meta": _meta(python_repo, {
        "sequences": len(repository["sequences"]), "operations": operations}), **repository})
    api = _with_database(args.pg_url, args.pg_prefix,
                         lambda url, env: _run_child("api", python_repo, {"db_url": url}, env))
    rounds = sum(len(scenario["rounds"]) for scenario in scenarios["scenarios"])
    _write(output / "scenarios.json", {"meta": _meta(python_repo, {
        "scenarios": len(scenarios["scenarios"]), "rounds": rounds}), **scenarios})
    exchanges = sum(len(scenario["exchanges"]) for scenario in api["scenarios"])
    _write(output / "api.json", {"meta": _meta(python_repo, {
        "scenarios": len(api["scenarios"]), "exchanges": exchanges}), **api})
    print(f"单元 {len(units['intents'])}+{len(units['checkpoints'])}+{len(units['overwrite_paths'])}+"
          f"{len(units['settlements'])}+{len(units['history_facts'])} 例，仓储 {len(repository['sequences'])} 组"
          f"（{operations} 步），场景 {len(scenarios['scenarios'])} 个（{rounds} 轮），"
          f"接口 {len(api['scenarios'])} 组（{exchanges} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
