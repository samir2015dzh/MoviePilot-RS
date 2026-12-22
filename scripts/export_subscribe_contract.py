#!/usr/bin/env python3
"""
从 Python 版导出订阅仓储、写命令、规则与订阅接口契约（工单 #72）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``rules.json``：``priority.py`` 全部规则（固定样例加固定种子生成的快照，每个快照逐函数求值）、分类引用解析与写入
  载荷规范化、公开视图 ``Subscribe.model_validate``、定时搜索到期、媒体类型归一、识别元数据、唯一身份键与事件键。
- ``repository.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上执行真实的订阅、历史、活动
  仓储与查询服务，以及新增、修改、状态、重置、删除、按身份删除、完成、历史删除命令。每个场景先清空四张表（含
  ``outboxmessage``）并写种子行，再依次执行操作，记录每步结果或异常、发布的事件（键顺序保留的 JSON 文本），最后记录
  四张表全部列的 ``::text`` 原文。
- ``api.json``：用 ``TestClient`` 调用订阅接口：``x-contract-user`` 指定主体，身份投影换成按表返回的替身，执行状态换成
  按表返回的替身。记录状态码、集合响应头、响应体、提交后发布的事件与执行后的四张表。

墙上时钟固定为 2026-12-10T08:00:00Z（Asia/Shanghai 16:00）。随机标识（32 位十六进制）按它在场景结束时各表中首次出现的
次序写成 ``<hex:n>``，不在表里的写成 ``<hex>``。每个子任务在独立子进程中运行（``-I`` 隔离），一次性库名随机、用完即删。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import random
import re
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_contract.py"
SCRIPTS = Path(__file__).resolve().parent
FIXED_UTC = "2026-12-10T08:00:00+00:00"
FIXED_EPOCH = 1796889600
TABLES = ("subscribe", "subscribehistory", "subscribeactivity", "outboxmessage")
MOVIE, TV = "电影", "电视剧"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


site = _load("export_site_contract")
transfer = site.transfer
op = site.op


# ---------------------------------------------------------------------------
# 样例：规则
# ---------------------------------------------------------------------------
def snapshot_cases() -> list[dict[str, Any]]:
    """规则样例快照（只写非空字段）。"""
    tv = {"type": TV, "season": 1, "media_source": "themoviedb", "media_id": "100"}
    fixed = [
        {}, {"type": MOVIE}, {"type": MOVIE, "best_version": 1}, {"type": MOVIE, "best_version": 1, "current_priority": 100},
        {"type": MOVIE, "best_version": 1, "current_priority": 80, "note": [1]}, {**tv},
        {**tv, "total_episode": 12, "lack_episode": 5}, {**tv, "total_episode": 3, "start_episode": 5, "best_version": 1},
        {**tv, "total_episode": 6, "best_version": 1, "note": [1, "2", 3.0, True, None, "x", 99]},
        {**tv, "total_episode": 6, "best_version": 1, "note": "[1, 2]"},
        {**tv, "total_episode": 6, "best_version": 1, "note": {"3": 1, "a": 2}},
        {**tv, "total_episode": 6, "best_version": 1, "current_priority": 90},
        {**tv, "total_episode": 6, "best_version": 1, "current_priority": 0},
        {**tv, "total_episode": 6, "best_version": 1, "current_priority": 100},
        {**tv, "total_episode": 6, "best_version": 1, "best_version_full": 1, "current_priority": 100},
        {**tv, "total_episode": 6, "best_version": 1, "best_version_full": 1, "current_priority": 60, "episode_priority": {"1": 100}},
        {**tv, "total_episode": 4, "best_version": 1, "episode_priority": {"1": 100, "02": 90, " 3 ": "80", "x": 1, "4": None}},
        {**tv, "total_episode": 4, "best_version": 1, "episode_priority": {"1": 100, "2": 100, "3": 100, "4": 100, "5": 10}},
        {**tv, "total_episode": 4, "best_version": 1, "episode_priority": {"-1": 100, "2": 99.9, "3": True}},
        {**tv, "total_episode": 4, "best_version": 1, "episode_priority": {}, "current_priority": 70, "start_episode": 2},
        {**tv, "total_episode": 4, "best_version": 1, "episode_priority": {"9": 50}, "current_priority": 70},
        {**tv, "total_episode": None, "best_version": 1, "current_priority": 100},
        {**tv, "best_version_full": 1, "total_episode": 4}, {**tv, "season": None, "total_episode": 4, "best_version": 1},
        {**tv, "total_episode": 4, "episode_priority": {"1": 0}}, {**tv, "total_episode": 4, "episode_priority": {"1": 1}},
        {**tv, "total_episode": 4, "note": []}, {**tv, "total_episode": 4, "note": [2]},
        {"type": TV, "season": 1, "media_source": "themoviedb", "media_id": "0", "total_episode": 4},
        {"type": TV, "season": 1, "media_source": "douban", "media_id": " 77 ", "total_episode": 4},
        {"type": TV, "season": 1, "media_source": "plugin.demo", "media_id": "abc", "total_episode": 4},
    ]
    rng = random.Random(72)
    cases = list(fixed)
    for _ in range(150):
        item: dict[str, Any] = {"type": rng.choice([TV, TV, TV, TV, MOVIE, "未知"]), "season": rng.choice([1, 2, None, 0]),
                                "media_source": rng.choice(["themoviedb", "douban", "bangumi"]),
                                "media_id": rng.choice(["100", "200"])}
        for key, values in (
            ("total_episode", [None, 0, 1, 3, 8, 12]), ("start_episode", [None, 0, 1, 2, 5]), ("lack_episode", [None, 0, 2, 8]),
            ("best_version", [None, 0, 1, 1, 1]), ("best_version_full", [None, 0, 0, 1]),
            ("current_priority", [None, 0, 50, 90, 100]),
        ):
            item[key] = rng.choice(values)
        item["note"] = rng.choice([None, [], [1], [1, 2, 3], ["2", 7], [20]])
        item["episode_priority"] = rng.choice([None, {}, {
            str(episode): rng.choice([0, 50, 90, 100, 100]) for episode in range(1, rng.choice([2, 4, 9]))}])
        cases.append({k: v for k, v in item.items() if v is not None})
    return [{"id": index + 1, **case} for index, case in enumerate(cases)]


NO_EXISTS = [
    None, {},
    {"tmdb:100": {1: {"season": 1, "episodes": [2, 3], "total_episode": 6, "start_episode": 1}}},
    {"tmdb:100": {1: {"season": 1, "episodes": [], "total_episode": 4, "start_episode": 0}}},
    {"100": {1: {"season": 1, "episodes": [1, 2, 3, 4], "total_episode": 4, "start_episode": 1}}},
    {"douban:100": {2: {"season": 2, "episodes": [], "total_episode": 8, "start_episode": 2},
                    1: {"season": 1, "episodes": [1], "total_episode": 3, "start_episode": 1}}},
    {"tmdb:100": {}, "100": {1: {"season": 1, "episodes": [5], "total_episode": 6, "start_episode": 1}}},
    {"tmdb:100": {0: {"season": 0, "episodes": [], "total_episode": None, "start_episode": None}}},
]
TITLES = ["Show S01E01 1080p", "Show S01E02-E04 2160p", "Show S01 1080p", "Show S02", "Show S01-S02", "Show 2024 1080p",
          "Show S01E01-E12", "Show S00E01"]
PRIORITIES = [0, 50, 90, 95, 100, 101]
SELECTED = [None, [], [1], [3, 1, 2, 2], [40]]

POLICY = {"revision": 7, "categories": [
    {"id": "tv.anime", "media_type": TV, "name": "动漫", "path": ["动漫", "日番"]},
    {"id": "movie.cn", "media_type": MOVIE, "name": "华语", "path": ["华语电影"]},
    {"id": "tv.off", "media_type": TV, "name": "停用", "path": ["停用"], "enabled": False},
    {"id": "tv.bad", "media_type": TV, "name": "坏路径", "path": ["a", ".."]},
]}
REFERENCES = [
    (cid, path, mtype)
    for cid in (None, "", "  ", "tv.anime", " tv.anime ", "movie.cn", "tv.off", "tv.bad", "none")
    for path in (None, "", "/", "动漫/日番", " 动漫 / 日番 /", "a/../b", "a//b", ["动漫", " x "], [], "con", "x" * 65)
    for mtype in (TV, MOVIE, None)
]
REFERENCE_PAYLOADS = [
    {}, {"name": "x"}, {"media_category_id": None}, {"media_category_id": "", "media_category": "动漫"},
    {"media_category_id": "tv.anime"}, {"media_category": "旧/路径", "media_category_id": "tv.anime", "name": "x"},
    {"media_category": "旧/路径"}, {"media_category": " a / b "}, {"media_category": None}, {"media_category": ""},
    {"media_category": "../x"}, {"media_category_id": "movie.cn"}, {"media_category_id": "none", "media_category": "x"},
    {"media_category_id": "none", "media_category": "../x"}, {"media_category_id": "tv.off"}, {"media_category_id": "tv.bad"},
]

VIEW_CASES = [
    {}, {"id": 1, "name": "", "state": "", "year": "", "keyword": "", "media_source": "", "media_id": "", "filter": ""},
    {"media_source": "themoviedb", "media_id": " 12 "}, {"media_source": "TMDB", "media_id": "12"},
    {"media_source": "themoviedb"}, {"media_source": "themoviedb", "media_id": "0"}, {"media_source": None, "media_id": None},
    {"media_source": "themoviedb", "media_id": None}, {"media_source": None, "media_id": "12"},
    {"media_source": "plugin.demo", "media_id": "a"}, {"media_source": "bad source!", "media_id": "a"},
    {"note": "[1, 2, \"3\", true]"}, {"note": "\"[1, 2]\""}, {"note": "{\"a\": 1}"}, {"note": "bad"}, {"note": ""},
    {"note": [1, "2", 3.0]}, {"note": ["x"]}, {"note": {"a": 1}}, {"sites": None, "filter_groups": None},
    {"sites": ["1", 2], "filter_groups": ["a"]}, {"sites": ["x"]}, {"filter_groups": [1]}, {"vote": None}, {"vote": 8},
    {"vote": 8.25}, {"search_interval": 0}, {"search_interval": 24}, {"search_interval": 8761}, {"total_episode": None},
    {"type": MOVIE, "total_episode": 4}, {"type": TV, "total_episode": 12, "lack_episode": 5},
    {"type": TV, "total_episode": 12, "lack_episode": 15}, {"type": TV, "total_episode": 12, "completed_episode": 3},
    {"type": TV, "total_episode": 12, "start_episode": 5, "best_version": 1, "episode_priority": {"5": 100, "6": 90, "4": 100}},
    {"type": TV, "total_episode": 12, "start_episode": 5, "best_version": 1, "current_priority": 100},
    {"type": TV, "total_episode": 12, "start_episode": 5, "best_version": 1, "current_priority": 90},
    {"type": TV, "total_episode": 12, "start_episode": 5, "best_version": 1, "best_version_full": 1, "current_priority": 100},
    {"type": TV, "total_episode": 12, "start_episode": 15, "best_version": 1, "best_version_full": 1, "current_priority": 100},
    {"type": TV, "total_episode": 12, "start_episode": 15, "best_version": 1, "current_priority": 100},
    {"type": TV, "total_episode": 3, "best_version": 1, "episode_priority": {"1": "100", "2": 99, "x": 100, "7": 100}},
    {"episode_priority": {"1": "x"}}, {"manual_total_episode": 1, "activity_key": "k", "best_version": True},
    {"classification_rule_id": "r", "classification_policy_revision": 3, "classification_source": "rule", "last_search": "x"},
]

DUE_CASES = [
    {"state": state, "last_search": last, "date": date, "search_interval": interval, "default": default}
    for state in ("R", "P", "N")
    for last, date in ((None, None), ("", ""), ("2026-12-09T08:00:00+00:00", "2020-01-01 00:00:00"),
                       ("2026-12-09T09:30:00.123456+00:00", None), (None, "2026-12-09 16:00:00"),
                       (None, "2026-12-09 16:00:01"), (None, "bad"), ("2026-12-09T17:00:00+09:00", None),
                       (None, "2026-12-09T16:00:00"), (None, "2026-12-09"))
    for interval, default in ((None, 24), (0, 24), (12, 24), (48, 24))
]

IDENTITY_CASES = [
    {"username": u, "type": t, "media_source": s, "media_id": m, "season": n, "episode_group": g}
    for u in (None, "", "admin", "用户\"甲")
    for t, s, m, n, g in ((TV, "themoviedb", "1", 1, None), (TV, "themoviedb", "1", 1, "组"), (MOVIE, "douban", "2", None, ""),
                          (None, "douban", "2", None, None), (TV, None, "2", None, None), (TV, "douban", "", 0, None))
]


# ---------------------------------------------------------------------------
# 样例：仓储与命令
# ---------------------------------------------------------------------------
def subscribe(sid: int, name: str, mtype: str, source: str | None, mid: str | None, username: str | None, **cols: Any) -> dict[str, Any]:
    base = {"id": sid, "activity_key": f"key-{sid}", "identity_key": f"ident-{sid}", "name": name, "year": "2024", "type": mtype,
            "media_source": source, "media_id": mid, "season": 1 if mtype == TV else None, "total_episode": 12 if mtype == TV else None,
            "start_episode": None, "lack_episode": 5 if mtype == TV else None, "note": [1, 2] if mtype == TV else None, "state": "R",
            "last_update": "2026-12-08 10:00:00", "date": "2026-12-05 10:00:00", "username": username, "sites": [1, 2],
            "best_version": 0, "best_version_full": 0, "search_imdbid": 0, "manual_total_episode": 0, "filter_groups": []}
    return {**base, **cols}


def history(hid: int, name: str, mtype: str, source: str | None, mid: str | None, username: str | None, date: str, **cols: Any) -> dict[str, Any]:
    base = {"id": hid, "activity_key": f"hist-{hid}", "name": name, "year": "2023", "type": mtype, "media_source": source, "media_id": mid,
            "season": 1 if mtype == TV else None, "total_episode": 12 if mtype == TV else None, "date": date, "username": username,
            "sites": [3], "best_version": 0, "best_version_full": 0, "search_imdbid": 0, "filter_groups": ["组"]}
    return {**base, **cols}


def activity(aid: int, key: str, kind: str = "search", started: str = "2026-12-09T01:00:00.000+00:00", **cols: Any) -> dict[str, Any]:
    base = {"id": aid, "activity_key": key, "event_id": f"evt-{aid}", "kind": kind, "source": "system", "status": "completed",
            "started_at": started, "finished_at": started, "counts": {"n": aid}, "details": {"d": ["中"]}, "tracking": {}}
    return {**base, **cols}


SUBSCRIBES = [
    subscribe(1, "剧甲", TV, "themoviedb", "100", "admin"),
    subscribe(2, "剧甲", TV, "themoviedb", "100", "user", season=2, state="P", episode_priority={"1": 100, "2": 90}, best_version=1,
              current_priority=90, date="2026-12-01 10:00:00"),
    subscribe(3, "影乙", MOVIE, "douban", "200", "user", state="N", vote=8.5, keyword="乙", date="2026-12-09 23:00:00"),
    subscribe(4, "影乙", MOVIE, "themoviedb", "201", "admin", year=None, state="S"),
    subscribe(5, "旧记录", TV, None, None, None, identity_key=None, note="[3, 4]", year="", state="R", sites=None),
    subscribe(6, "剧甲", TV, "bangumi", "300", "user", episode_group="组一", year="2025"),
    subscribe(7, "空用户", TV, "themoviedb", "700", "", identity_key=None),
]
HISTORIES = [
    history(1, "完成剧", TV, "themoviedb", "100", "user", "2026-11-01 10:00:00", episode_priority={"1": 100}),
    history(2, "完成影", MOVIE, "themoviedb", "50", "admin", "2026-11-02 10:00:00"),
    history(3, "完成剧二", TV, "douban", "9", "admin", "2026-11-03 10:00:00", best_version=1, best_version_full=1, current_priority=100,
            classification_rule_id="r1", classification_policy_revision=4, classification_source="rule"),
    history(4, "旧完成", TV, None, None, None, "2026-10-01 10:00:00", activity_key=None),
    history(5, "共键", TV, "themoviedb", "101", "user", "2026-10-02 10:00:00", activity_key="key-1", episode_group="组"),
]
ACTIVITIES = [
    activity(1, "key-1"), activity(2, "key-1", "updated", "2026-12-09T02:00:00.000+00:00"),
    activity(3, "key-1", "search", "2026-12-09T03:00:00.000+00:00"), activity(4, "key-2"), activity(5, "hist-1"),
    activity(6, "hist-1", "completed", "2026-12-09T05:00:00.000+00:00"), activity(7, "key-3"),
]
ORPHANS = [activity(20 + i, f"orphan-{i // 2}", started=f"2026-12-0{i + 1}T00:00:00.000+00:00") for i in range(6)]


def seed(subscribes: Any = SUBSCRIBES, histories: Any = HISTORIES, activities: Any = ACTIVITIES) -> list[str]:
    return (site._rows_sql("subscribe", subscribes) + site._rows_sql("subscribehistory", histories)  # noqa: SLF001
            + site._rows_sql("subscribeactivity", activities))  # noqa: SLF001


def ident(source: str, mid: str, mtype: str | None = None, season: int | None = None, group: str | None = None) -> dict[str, Any]:
    return {"media_source": source, "media_id": mid, "type": mtype, "season": season, "episode_group": group}


def new_payload(**cols: Any) -> dict[str, Any]:
    base = {"name": "新剧", "year": "2026", "type": TV, "media_source": "themoviedb", "media_id": "900", "season": 1, "poster": "p",
            "backdrop": "", "vote": 7.1, "description": "简介", "total_episode": 10, "lack_episode": 10, "username": "admin",
            "best_version": False, "sites": [1], "state": "N"}
    return {**base, **cols}


ADMIN, USER, OTHER = "admin", "user", "other"
MESSAGE = {"title": "标题", "text": "正文", "mtype": "订阅", "userid": None}
CLASSIFICATION = {"category_id": "tv.anime", "category_path": ["动漫", "日番"], "rule_id": "r9", "policy_revision": 7, "source": "rule"}


def repository_scenarios() -> list[dict[str, Any]]:
    full = seed()
    return [
        {"name": "queries", "seed": full, "steps": [
            op("get", id=1), op("get", id=5), op("get", id=99), op("list"), op("list", state="R"), op("list", state="N,P"),
            op("list", page=2, count=3), op("list", state="R", page=1, count=2), op("list", page=1), op("list", state=""),
            op("list_by_username", username="user"), op("list_by_username", username="user", state="N"),
            op("list_by_username", username="user", state="N,P"), op("list_by_username", username="user", mtype=TV, page=2, count=1),
            op("list_by_username", username=""), op("count"), op("count", state="R,S"), op("count", username="user"),
            op("count", username=""), op("count", username="user", mtype=MOVIE),
            op("list_by_media_identity", source="themoviedb", id="100"), op("list_by_media_identity", source="themoviedb", id=" 100 "),
            op("list_by_media_identity", source="douban", id="100"), op("list_by_title", title="剧甲"),
            op("list_by_title", title="剧甲", season=1), op("list_by_title", title="无"), op("list_by_type", mtype=TV, days=7),
            op("list_by_type", mtype=MOVIE, days=1), op("list_by_type", mtype=TV, days=30),
            op("get_by", identity=ident("themoviedb", "100", TV, 2)), op("get_by", identity=ident("themoviedb", "100", MOVIE)),
            op("get_by", identity=ident("bangumi", "300", TV, 1)), op("get_by", identity=ident("bangumi", "300", TV, 1, "组一")),
            op("get_by", identity=ident("douban", "200", MOVIE)),
            op("exists", identity=ident("themoviedb", "100")), op("exists", identity=ident("themoviedb", "100", TV, 9)),
            op("exists", identity=ident("themoviedb", " ", TV)), op("exists", identity=ident("bangumi", "300", TV)),
            op("search_ids", username=None, state="R,P"), op("search_ids", username=None, state="R", mtype=TV),
            op("search_ids", username="user", state="P"), op("search_ids", username="user", state="R,P"),
            op("reference_rewrite"),
        ]},
        {"name": "history_queries", "seed": full, "steps": [
            op("history_get", id=1), op("history_get", id=3), op("history_get", id=99), op("history_list", mtype=TV),
            op("history_list", mtype=TV, page=2, count=2), op("history_list", mtype=TV, username="user"),
            op("history_list", mtype=MOVIE, username="user"), op("history_list", mtype=TV, username=""),
            op("history_count", mtype=TV), op("history_count", mtype=TV, username="user"), op("history_count", mtype=TV, username=""),
            op("history_exists", identity=ident("themoviedb", "100")), op("history_exists", identity=ident("themoviedb", "100", None, 2)),
            op("history_exists", identity=ident("themoviedb", "101")), op("history_exists", identity=ident("themoviedb", "101", None, 1, "组")),
            op("history_exists", identity=ident("themoviedb", "")),
        ]},
        {"name": "activity", "seed": seed(activities=ACTIVITIES + ORPHANS), "steps": [
            op("activity_get", key="key-1", event="evt-2"), op("activity_get", key="key-2", event="evt-2"),
            op("activity_event", event="evt-5"), op("activity_event", event="none"),
            op("activity_page", key="key-1", limit=2), op("activity_page", key="key-1", limit=9, kind="search"),
            op("activity_page", key="key-1", limit=9, since="2026-12-09T02:00:00", until="2026-12-09T03:00:00.000+00:00"),
            op("activity_page", key="key-1", limit=9, before="evt-3"), op("activity_page", key="key-1", limit=9, before="evt-5"),
            op("activity_list", id=1, user=ADMIN, limit=2), op("activity_list", id=1, user=ADMIN, limit=3),
            op("activity_list", id=1, user=USER, limit=3), op("activity_list", id=1, user=USER, limit=3, history=True),
            op("activity_list", id=4, user=ADMIN, limit=3, history=True), op("activity_list", id=99, user=ADMIN, limit=3),
            op("activity_list", id=2, user=USER, limit=3, before="evt-4"),
            op("activity_one", id=1, user=ADMIN, event="evt-1"), op("activity_one", id=1, user=USER, event="evt-1"),
            op("activity_one", id=2, user=USER, event="evt-1"), op("activity_one", id=1, user=USER, event="evt-5", history=True),
            op("activity_save", event=activity(0, "key-1", event_id="evt-1", status="failed", finished_at=None)),
            op("activity_save", event=activity(0, "key-2", event_id="evt-1", status="stolen")),
            op("activity_save", event=activity(0, "nobody", event_id="evt-new")),
            op("activity_save", event=activity(0, "hist-3", event_id="evt-new", counts={}, tracking={"t": 1.5})),
            op("reclaim_orphans", limit=0), op("reclaim_orphans", limit=1), op("reclaim_orphans", limit=3),
            op("reclaim_orphans", limit=100), op("reclaim_orphans", limit=100),
        ]},
        {"name": "query_service", "seed": full, "steps": [
            op("public_list"), op("public_list", username="user"), op("public_list", username="user", page=2, count=2),
            op("public_list", username=""), op("public_count"), op("public_count", username="user"), op("public_get", id=2),
            op("public_get", id=99), op("public_by_identity", source="themoviedb", id="100"),
            op("projected", identity=ident("themoviedb", "300", TV, 1, "组一")), op("projected", identity=ident("themoviedb", "201", MOVIE)),
            op("projected", identity=ident("themoviedb", "201", MOVIE), username="user"),
            op("projected", identity=ident("themoviedb", "201", MOVIE), username="admin"),
            op("projected", identity=ident("themoviedb", "201", MOVIE), username=""),
            op("projected", identity=ident("themoviedb", "201", "未知")), op("projected", identity=ident("imdb", "tt9", MOVIE)),
            op("projected", identity=ident("anilist", "5", TV)), op("projected", identity=ident("anilist", "5", TV, 2)),
            op("projected", identity=ident("anilist", "6", TV, 2)), op("projected", identity=ident("anilist", "bad", TV)),
            op("by_metadata", title="剧甲", year="2024", mtype=TV), op("by_metadata", title="剧甲", year=" 2025 ", mtype=TV),
            op("by_metadata", title="影乙", year="2024", mtype=MOVIE), op("by_metadata", title="影乙", year=None, mtype=MOVIE),
            op("by_metadata", title="剧甲", year="2024", mtype=TV, season=2), op("by_metadata", title="剧甲", year="2024", mtype="系列"),
            op("public_history", mtype=TV), op("public_history", mtype=TV, username="user"),
            op("public_history", mtype=MOVIE, page=1, count=1), op("public_history_count", mtype=TV),
            op("public_history_count", mtype=TV, username="user"), op("public_history_count", mtype=TV, username=""),
            op("media_exists", media={"type": TV, "media_source": "themoviedb", "media_id": "100"}, season=2),
            op("media_exists", media={"type": TV, "media_source": "themoviedb", "media_id": "100"}, season=5),
            op("media_exists", media={"type": TV, "media_source": "themoviedb", "media_id": "100"}),
            op("media_exists", media={"type": TV}),
            op("by_source", keyword=None), op("by_source", keyword={"type": TV, "season": 2, "media_source": "themoviedb", "media_id": "100"}),
            op("by_source", keyword={"type": TV, "season": 1, "tmdbid": 100}), op("by_source", keyword={"type": MOVIE, "doubanid": "200"}),
            op("by_source", keyword={"type": MOVIE, "tmdbid": "0", "doubanid": "200", "x": 1}), op("by_source", keyword={"tmdbid": 100}),
            op("by_source", keyword={"type": TV, "media_source": "themoviedb", "media_id": 700, "season": "9"}),
            op("by_source", keyword={"type": TV, "bangumiid": 300, "episode_group": "组一"}),
        ]},
        {"name": "create", "seed": full, "steps": [
            op("add", identity=ident("themoviedb", "900", TV, 1), payload=new_payload(), username=None, effect="ok"),
            op("add", identity=ident("themoviedb", "900", TV, 1), payload=new_payload(), username=None, effect="ok"),
            op("add", identity=ident("themoviedb", "900", TV, 1), payload=new_payload(username="user"), username="user", effect="ok",
               notification=MESSAGE),
            op("add", identity=ident("themoviedb", "901", TV, 1), payload=new_payload(media_id="901"), username="admin", effect="none",
               notification=MESSAGE),
            op("add", identity=ident("themoviedb", "902", TV, 1), payload=new_payload(media_id="902"), username=None, effect="fail",
               notification=MESSAGE),
            op("add", identity=ident("themoviedb", "903", None, 1), payload=new_payload(media_id="903"), username="", effect="ok"),
            op("add", identity=ident("themoviedb", "903", None, 1), payload=new_payload(media_id="903", username=""), username="", effect="none"),
            op("add", identity=ident("themoviedb", "903", None, 1), payload=new_payload(media_id="903", username=""), username="", effect="none"),
            op("add", identity=ident("themoviedb", "904", TV, 1),
               payload=new_payload(media_id="904", state=None, sites=None, filter_groups=None, best_version=True, search_imdbid=True,
                                   year="2020", date="忽略", episode_priority=None, note=[1, "x"], custom_words="a\nb"),
               username=None, effect="none", occurrence="occ1"),
            op("add", identity=ident("themoviedb", "909", TV, 1),
               payload=new_payload(media_id="909", sites=None, filter_groups=None, best_version=True, search_imdbid=True, year="2020",
                                   date="忽略", episode_priority=None, note=[1, "x"], custom_words="a\nb", episode_group="组"),
               username=None, effect="none", occurrence="occ1"),
            op("add", identity=ident("themoviedb", "905", TV, 1), payload={"name": "极简", "type": TV, "media_source": "themoviedb",
                                                                          "media_id": "905"}, username=None, effect="none"),
            op("add", identity=ident("themoviedb", "906", TV, 1), payload=new_payload(media_id="906", bogus=1, zz=2), username=None,
               effect="none"),
            op("add", identity=ident("themoviedb", "907", TV, 1), payload=new_payload(media_id="907", name=None), username=None, effect="none"),
            op("add", identity=ident("themoviedb", "908", TV, 1), payload=new_payload(media_id=None), username=None, effect="none"),
            op("add", identity=ident("themoviedb", "100", TV, 1), payload=new_payload(media_id="100", username="other"), username="other",
               effect="none"),
            op("add", identity=ident("themoviedb", "100", TV, 1, "新组"), payload=new_payload(media_id="100", episode_group="新组"),
               username=None, effect="none"),
        ]},
        {"name": "translate", "seed": full, "steps": [
            op("add_media", media={"title": "识别名", "year": "2025", "type": TV, "media_source": "themoviedb", "media_id": "910",
                                   "poster_path": "https://img/original/p.jpg", "backdrop_path": "https://img/original/b.jpg",
                                   "vote_average": 6.6, "overview": "概述"},
               settings={"name": "忽略", "season": 1, "quality": "BluRay", "resolution": "4K", "effect": "自定义", "username": "admin",
                         "media_category_id": "tv.anime", "best_version": 1}),
            op("add_media", media={"title": "识别名", "year": None, "type": TV, "media_source": "themoviedb", "media_id": "910"},
               settings={"season": 1, "username": "user", "owner_scope": True}),
            op("add_media", media={"title": "识别名", "type": TV, "media_source": "themoviedb", "media_id": "910"},
               settings={"season": 1, "username": "user"}),
            op("add_media", media={"title": "显式身份", "type": MOVIE, "media_source": "themoviedb", "media_id": "911"},
               settings={"media_source": "douban", "media_id": "77", "username": "user", "media_category": "电影/其他"}),
            op("add_media", media={"title": "半对", "type": MOVIE, "media_source": "themoviedb", "media_id": "911"},
               settings={"media_source": "douban", "username": "user"}),
            op("add_media", media={"title": "无身份", "type": MOVIE}, settings={"username": "user"}),
            op("add_media", media={"title": "坏分类", "type": MOVIE, "media_source": "themoviedb", "media_id": "912"},
               settings={"media_category_id": "tv.anime"}),
            op("add_media", media={"title": "未知字段", "type": MOVIE, "media_source": "themoviedb", "media_id": "913"},
               settings={"foo": 1}),
        ]},
        {"name": "update", "seed": full, "steps": [
            op("update", id=1, payload={"keyword": "新词", "sites": [1, 2], "quality": "BluRay", "best_version": True}, user=ADMIN),
            op("update", id=1, payload={"note": [1, 2]}, user=ADMIN), op("update", id=1, payload={}, user=ADMIN),
            op("update", id=1, payload={"state": "S"}, user=ADMIN), op("update", id=1, payload={"keyword": "x"}, user=USER),
            op("update", id=99, payload={"keyword": "x"}, user=ADMIN), op("update", id=5, payload={"keyword": "x"}, user=USER),
            op("update", id=5, payload={"keyword": "x", "year": "2020"}, user=ADMIN),
            op("update", id=2, payload={"season": 3, "total_episode": 20}, user=USER),
            op("update", id=2, payload={"media_source": "themoviedb", "media_id": "100", "season": 1, "username": "admin"}, user=ADMIN),
            op("update", id=3, payload={"media_source": None, "media_id": None}, user=USER),
            op("update", id=6, payload={"episode_group": None, "effect": "", "resolution": None}, user=USER, publish="fail"),
            op("update", id=6, payload={"media_category_id": "tv.anime"}, user=USER, scene="agent_update"),
            op("update", id=6, payload={"media_category_id": "movie.cn"}, user=USER),
            op("update", id=6, payload={"media_category": "a/b"}, user=USER),
            op("update", id=6, payload={"media_category_id": ""}, user=USER), op("update", id=6, payload={"bad": 1}, user=USER),
            op("update", id=6, payload={"media_id": "0"}, user=USER), op("update", id=7, payload={"name": "改"}, user=ADMIN),
            op("status", id=1, state="P", user=ADMIN), op("status", id=1, state="P", user=ADMIN), op("status", id=1, state="S", user=OTHER),
            op("reset", id=2, user=USER), op("reset", id=2, user=ADMIN), op("reset", id=2, user=OTHER), op("reset", id=99, user=ADMIN), op("reset", id=4, user=ADMIN),
        ]},
        {"name": "identity_conflict", "seed": [], "steps": [
            op("add", identity=ident("themoviedb", "900", TV, 1), payload=new_payload(), username="admin", effect="none"),
            op("add", identity=ident("themoviedb", "900", TV, 2), payload=new_payload(season=2, current_priority=80, note=[1],
                                                                                     episode_priority={"1": 80}, best_version=1),
               username="admin", effect="none"),
            op("update", id=2, payload={"season": 1, "keyword": "x"}, user=ADMIN),
            op("update", id=2, payload={"season": 2, "keyword": "同身份"}, user=ADMIN),
            op("update", id=2, payload={"season": 3, "total_episode": 24}, user=ADMIN),
            op("update", id=2, payload={"media_source": "douban", "media_id": "8", "season": None, "total_episode": None}, user=ADMIN),
            op("update", id=1, payload={"season": 2}, user=ADMIN),
            op("update", id=2, payload={"media_source": None, "media_id": None}, user=ADMIN),
        ]},
        {"name": "delete", "seed": full, "steps": [
            op("delete", id=99, user=ADMIN), op("delete", id=1, user=USER), op("delete", id=5, user=USER), op("delete", id=1, user=ADMIN),
            op("delete", id=2, user=USER, publish="fail"), op("delete", id=2, user=USER), op("delete", id=5, user=ADMIN),
            op("delete_history", id=99, user=ADMIN), op("delete_history", id=1, user=OTHER), op("delete_history", id=5, user=USER),
            op("delete_history", id=1, user=USER), op("delete_history", id=4, user=USER), op("delete_history", id=4, user=ADMIN),
        ]},
        {"name": "delete_by_identity", "seed": full, "steps": [
            op("delete_identity", source="themoviedb", id="100", season=9, user=ADMIN),
            op("delete_identity", source="themoviedb", id="100", season=None, user=USER),
            op("delete_identity", source="themoviedb", id="100", season=None, user=OTHER),
            op("delete_identity", source="themoviedb", id="100", season=1, user=ADMIN, publish="fail"),
            op("delete_identity", source="bangumi", id="300", season=None, user=ADMIN),
            op("delete_identity", source="themoviedb", id="none", season=None, user=ADMIN),
        ]},
        {"name": "complete", "seed": full, "steps": [
            op("complete", id=1, media={"title": "剧甲"}, notification=MESSAGE, classification=CLASSIFICATION),
            op("complete", id=2, media={}, notification=None), op("complete", id=3, media={"id": 1}, notification=MESSAGE, notify="fail"),
            op("complete", id=4, media={}, notification=None, notify="fail"), op("complete", id=6, media={}, notification=MESSAGE, publish="fail"),
            op("complete", id=5, media={}, notification=None), op("complete", id=7, media={}, notification=None, override={"activity_key": "stale"}),
            op("complete", id=7, media={}, notification=None, override={"activity_key": None}),
            op("complete", id=7, media={}, notification=None, override={"media_source": "themoviedb", "media_id": None, "filter_groups": None,
                                                                       "sites": None, "best_version": None}),
            op("complete", id=7, media={}, notification=None, snapshot=subscribe(7, "空用户", TV, "themoviedb", "700", "")),
            op("history_list", mtype=TV), op("history_list", mtype=MOVIE),
        ]},
    ]


PRINCIPALS = {name: {"id": i, "name": name, "is_superuser": name == ADMIN, "permissions": {}}
              for i, name in enumerate((ADMIN, USER, OTHER), 1)}


def _status(state: str, phase: str, **cols: Any) -> dict[str, Any]:
    return {"state": state, "phase": phase, "updated_at": "2026-12-10T07:59:00.000+00:00", "source": None, "batch_id": None,
            "task_id": None, "current_site_id": None, "next_run_at": None, "error": None, "can_cancel": False,
            "submitted_count": 0, **cols}


EXECUTION_STATUSES = {
    "1": _status("running", "searching", source="manual", batch_id="b1", task_id="t1", current_site_id=3, can_cancel=True),
    "3": _status("waiting", "queued", next_run_at="2026-12-10T09:00:00.000+00:00", error="站点繁忙", submitted_count=2),
}


def req(method: str, path: str, user: str = ADMIN, **extra: Any) -> dict[str, Any]:
    return {"method": method, "path": "/subscribe" + path, "user": user, **extra}


def edit(body: Any, user: str = ADMIN) -> dict[str, Any]:
    return req("PUT", "/", user, body=body)


def media(mid: str, user: str = ADMIN, method: str = "GET", source: str | None = "themoviedb", **query: str) -> dict[str, Any]:
    return req(method, f"/media/{mid}", user, query={**({"media_source": source} if source else {}), **query})


#: 请求体形状错误（全部 422，或只作归一后成功）
INVALID_BODIES = [
    {}, None, [], "x", {"id": None}, {"id": "x"}, {"id": 1.5}, {"id": [1]}, {"id": "1", "name": 5}, {"id": 1, "vote": "x"},
    {"id": 1, "vote": [1]}, {"id": 1, "sites": "1"}, {"id": 1, "sites": [1, "x", None]}, {"id": 1, "filter_groups": [1, "a"]},
    {"id": 1, "episode_priority": [1]}, {"id": 1, "episode_priority": {"1": "x", "2": None}}, {"id": 1, "search_interval": 0},
    {"id": 1, "search_interval": 8761}, {"id": 1, "search_interval": "x"}, {"id": 1, "note": [1, "x"]}, {"id": 1, "note": {"a": 1}},
    {"id": 1, "media_source": "themoviedb"}, {"id": 1, "media_id": "5"}, {"id": 1, "media_source": "Bad Source", "media_id": "5"},
    {"id": 1, "media_source": "themoviedb", "media_id": 5}, {"id": 1, "media_source": "themoviedb", "media_id": " 0 "},
    {"id": 1, "media_source": "themoviedb", "media_id": "  "}, {"id": 1, "media_source": None, "media_id": "5"},
    {"id": 1, "media_source": "", "media_id": "5"}, {"id": 1, "source": "douban"}, {"id": 1, "source": "douban", "media_id": "0"},
    {"id": 1, "source": "bad source", "media_id": "5"}, {"id": 1, "execution_status": 1}, {"id": 1, "execution_status": {}},
    {"id": 1, "execution_status": {"state": 1, "phase": "p", "updated_at": "u", "source": 2, "current_site_id": "x",
                                   "can_cancel": None, "submitted_count": None}},
    {"id": 1, "execution_status": {"state": "s", "phase": "p", "updated_at": "u", "can_cancel": "x", "submitted_count": 1.5}},
    {"id": 1, "name": 1, "season": "x", "total_episode": "y", "username": 3},
]


def api_scenarios() -> list[dict[str, Any]]:
    broken = [subscribe(1, "坏周期", TV, "themoviedb", "100", "admin", search_interval=0)]
    twin = [*SUBSCRIBES, subscribe(8, "剧甲", TV, "themoviedb", "100", "other", season=4, identity_key=None)]
    return [
        {"name": "list", "seed": seed(), "requests": [
            *(req("GET", "/", u) for u in (ADMIN, USER, OTHER)),
            *(req("GET", "/", ADMIN, query=q) for q in (
                {"page": "1"}, {"page": "2", "count": "3"}, {"count": "2"}, {"page": "9", "count": "3"}, {"page": "0"}, {"count": "0"},
                {"page": "x", "count": "201"})),
            req("GET", "/", USER, query={"page": "2", "count": "2"}),
            req("GET", "/list", OTHER), req("GET", "/list", OTHER, query={"page": "2", "count": "4"}),
            req("GET", "/list", OTHER, query={"count": "x"}),
            *(req("GET", f"/user/{name}", u) for name, u in (
                ("user", ADMIN), ("user", USER), ("admin", USER), ("nobody", ADMIN), ("other", OTHER))),
            req("GET", "/user/user", ADMIN, query={"page": "1", "count": "2"}),
            req("GET", "/user/admin", USER, query={"page": "2", "count": "2"}), req("GET", "/user/user", USER, query={"page": "0"}),
        ]},
        {"name": "list_empty", "seed": [], "requests": [req("GET", "/"), req("GET", "/list"), req("GET", "/history/电影")]},
        {"name": "list_broken_row", "seed": seed(broken, [], []), "requests": [req("GET", "/"), req("GET", "/1"), req("GET", "/1", USER)]},
        {"name": "detail", "seed": seed(), "requests": [
            *(req("GET", f"/{sid}", u) for u in (ADMIN, USER) for sid in range(1, 8)),
            *(req("GET", f"/{sid}") for sid in ("0", "99", "-1", "abc", "1.5", "1.0", "%201%20")),
        ]},
        {"name": "history", "seed": seed(), "requests": [
            *(req("GET", f"/history/{t}", u) for t in ("电视剧", "电影", "未知") for u in (ADMIN, USER, OTHER)),
            *(req("GET", "/history/电视剧", ADMIN, query=q) for q in (
                {"page": "1", "count": "2"}, {"page": "2", "count": "2"}, {"page": "9"}, {"count": "500"}, {"page": "0", "count": "0"},
                {"page": "x"})),
            *(req("DELETE", f"/history/{h}", u) for h, u in (
                ("99", ADMIN), ("2", USER), ("4", USER), ("1", USER), ("1", USER), ("2", ADMIN), ("4", ADMIN), ("x", ADMIN), ("0", ADMIN))),
            req("GET", "/history/电视剧"),
        ]},
        {"name": "media_native", "seed": seed(), "requests": [
            *(media("100", u) for u in (ADMIN, USER, OTHER)), media("100", season="2"), media("100", USER, season="1"),
            media("100", mtype="电影"), media("100", mtype="电视剧", season="1"), media("300", USER, source="bangumi", episode_group="组一"),
            media("300", USER, source="bangumi", episode_group="组二"), media("300", USER, source="bangumi", episode_group=""),
            media("100", title="剧甲 S02E03"), media("100", title="剧甲 S02E03", season="1"), media("100", title=""),
            media("700", USER), media("700", ADMIN), media("0"), media("%20100%20"), media("100", source=None), media("100", source="tmdb"),
            media("100", source="bad source"), media("100", season="x", mtype="剧"), media("100", mtype="tv"), media("999"),
        ]},
        {"name": "media_projected", "seed": seed(), "requests": [
            media("5", source="anilist", mtype="电视剧"), media("5", source="anilist", mtype="电视剧", season="2"),
            media("5", USER, source="anilist", mtype="电视剧"), media("5", source="anilist"),
            media("201", ADMIN, mtype="电影"), media("300", mtype="电视剧"), media("300", USER, mtype="电视剧"),
            media("300", USER, mtype="电视剧", episode_group="组一"), media("300", USER, mtype="电视剧", episode_group="组二"),
            media("tt9", source="imdb", mtype="电视剧"), media("tt9", source="imdb", mtype="未知"),
            media("bad", source="imdb", mtype="电视剧", title="剧甲", year="2024"),
        ]},
        {"name": "media_title", "seed": seed(), "requests": [
            media("1", mtype="电视剧", title="剧甲"), media("1", USER, mtype="电视剧", title="剧甲", year="2024"),
            media("1", USER, mtype="电视剧", title="剧甲", year="2025"), media("1", mtype="电视剧", title="剧甲 S02", year="2024"),
            media("1", USER, mtype="电视剧", title="剧甲", episode_group="组一"), media("1", mtype="电影", title="影乙"),
            media("1", USER, mtype="电影", title="影乙", year="2024"), media("1", mtype="电影", title="影乙", year="1999"),
            media("1", title="剧甲"), media("1", OTHER, mtype="电视剧", title="剧甲"), media("1", mtype="电视剧", title="没有"),
        ]},
        {"name": "update_invalid", "seed": seed(), "requests": [
            *(edit(body) for body in INVALID_BODIES), req("PUT", "/"), req("PUT", "/", raw="{bad"), req("PUT", "/", raw=""),
        ]},
        {"name": "update_access", "seed": seed(), "requests": [
            edit({"id": 99, "name": "x"}), edit({"id": 0, "name": "x"}), edit({"name": "x"}), edit({"id": 1, "name": "x"}, USER),
            edit({"id": 5, "name": "x"}, USER), edit({"id": 2, "name": "改名", "username": "admin"}, USER),
            edit({"id": 2, "username": "admin"}), edit({"id": 7, "keyword": "k"}, USER), edit({"id": 1, "type": "坏"}, USER),
        ]},
        {"name": "update_fields", "seed": seed(), "requests": [
            edit({"id": 1}), edit({"id": 1, "name": "  "}), edit({"id": 1, "name": ""}), edit({"id": 1, "name": None}),
            edit({"id": 1, "name": " 新名 "}), edit({"id": 1, "type": "movie"}), edit({"id": 1, "type": " TV "}),
            edit({"id": 1, "type": ""}), edit({"id": 1, "type": "  "}), edit({"id": 1, "type": None}),
            edit({"id": 1, "type": " 动画 "}), edit({"id": 1, "type": "未知"}), edit({"id": 1, "type": "动画", "media_source": None, "media_id": None}),
            edit({"id": 1, "keyword": "", "filter": "", "quality": "", "resolution": "", "effect": "", "include": "a", "exclude": "",
                  "custom_words": "", "save_path": "", "episode_group": "", "downloader": "", "poster": "", "year": ""}),
            edit({"id": 1, "sites": ["3", 4.0, True], "filter_groups": ["组"], "episode_priority": {"1": "90"}, "vote": "8.5",
                  "best_version": True, "search_interval": "24", "season": "3"}),
            edit({"id": 1, "sites": None, "filter_groups": None, "episode_priority": None, "vote": None, "best_version": None}),
            edit({"id": 1, "sites": []}), edit({"id": 1, "note": "[5, 6]"}), edit({"id": 1, "note": "坏"}), edit({"id": 1, "note": None}),
            edit({"id": 1, "lack_episode": 2, "state": "S", "date": "2020-01-01 00:00:00", "last_update": "x", "last_search": "x",
                  "completed_episode": 9, "current_priority": 50, "activity_key": "k", "identity_key": "i", "manual_total_episode": 1,
                  "execution_status": _status("s", "p"), "unknown": 1}),
            edit({"id": "2", "best_version": 0}), edit({"id": 3, "vote": 9, "description": "说明"}, USER),
        ]},
        {"name": "update_total", "seed": seed(), "requests": [
            edit({"id": 1, "total_episode": 12}), edit({"id": 1, "total_episode": 15}), edit({"id": 1, "total_episode": 15}),
            edit({"id": 1, "total_episode": 10}), edit({"id": 1, "total_episode": 0}), edit({"id": 1, "total_episode": None}),
            edit({"id": 2, "total_episode": 14, "lack_episode": 1}), edit({"id": 3, "total_episode": 3}),
            edit({"id": 6, "total_episode": 20, "start_episode": 5}), edit({"id": 4, "total_episode": None}),
        ]},
        {"name": "update_identity", "seed": seed(twin), "requests": [
            edit({"id": 1, "media_source": "themoviedb", "media_id": " 555 "}), edit({"id": 1, "source": "douban", "media_id": "556"}),
            edit({"id": 1, "media_source": "plugin.demo", "media_id": "a"}), edit({"id": 1, "media_source": "", "media_id": ""}),
            edit({"id": 2, "media_source": None, "media_id": None}), edit({"id": 4, "media_source": "douban", "media_id": "200"}),
            edit({"id": 8, "season": 4}), edit({"id": 6, "media_source": "themoviedb", "media_id": "100", "season": 4, "episode_group": ""}),
            edit({"id": 6, "episode_group": "组二"}), edit({"id": 8, "media_source": "bangumi", "media_id": "300", "season": 1,
                                                           "episode_group": "组二"}, OTHER),
            edit({"id": 2, "media_source": "themoviedb", "media_id": "100", "season": 4, "episode_group": "组二", "name": "冲突"}, USER),
        ]},
        {"name": "update_category", "seed": seed(), "requests": [
            edit({"id": 1, "media_category_id": "tv.anime"}), edit({"id": 1, "media_category": "动漫/日番", "media_category_id": ""}),
            edit({"id": 1, "media_category": "动漫/日番", "media_category_id": None}), edit({"id": 1, "media_category": "", "media_category_id": ""}),
            edit({"id": 1, "media_category": "自定/目录"}), edit({"id": 1, "media_category_id": "movie.cn"}),
            edit({"id": 1, "media_category_id": "none"}), edit({"id": 1, "media_category": "../x"}), edit({"id": 1, "media_category": None}),
            edit({"id": 1, "media_category_id": "tv.anime", "media_category": "动漫/日番", "type": "movie"}),
        ]},
        {"name": "status", "seed": seed(), "requests": [
            *(req("PUT", f"/status/{sid}", u, query={"state": state}) for sid, u, state in (
                ("1", ADMIN, "P"), ("1", ADMIN, "P"), ("1", ADMIN, "S"), ("1", ADMIN, "R"), ("1", ADMIN, "N"), ("1", ADMIN, ""),
                ("1", ADMIN, "r"), ("1", USER, "S"), ("2", USER, "R"), ("5", USER, "S"), ("99", ADMIN, "S"), ("99", ADMIN, "X"),
                ("x", ADMIN, "S"), ("0", ADMIN, "S"))),
            req("PUT", "/status/1"), req("PUT", "/status/x"),
        ]},
        {"name": "reset", "seed": seed(), "requests": [
            req("POST", "/reset/2", USER), req("GET", "/reset/2", ADMIN), req("GET", "/reset/1", USER), req("POST", "/reset/99"),
            req("POST", "/reset/3", ADMIN), req("POST", "/reset/x"), req("GET", "/reset/0"), req("POST", "/reset/5"),
        ]},
        {"name": "delete", "seed": seed(), "requests": [
            *(req("DELETE", f"/{sid}", u) for sid, u in (
                ("99", ADMIN), ("0", ADMIN), ("x", ADMIN), ("1", USER), ("5", USER), ("2", USER), ("2", USER), ("1", ADMIN), ("5", ADMIN))),
            req("GET", "/"),
        ]},
        {"name": "delete_media", "seed": seed(twin), "requests": [
            media("100", OTHER, "DELETE", season="1"), media("100", USER, "DELETE", season="2"), media("999", ADMIN, "DELETE"),
            media("0", ADMIN, "DELETE"), media("100", ADMIN, "DELETE", source=None), media("100", ADMIN, "DELETE", source="x y", season="z"),
            media("100", ADMIN, "DELETE"), media("200", OTHER, "DELETE", source="douban"), media("300", USER, "DELETE", source="bangumi"),
            req("GET", "/"),
        ]},
    ]


PROJECTIONS = {
    "bangumi:300": {"id": 300}, "douban:200": {"id": 201, "season": None}, "anilist:5": {"id": "100"},
    "anilist:6": {"id": 300, "season": 4}, "imdb:tt9": None,
}


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
HEX = re.compile(r"(?<![0-9a-f])[0-9a-f]{32}(?![0-9a-f])")


def _error(err: BaseException) -> dict[str, Any]:
    from sqlalchemy.exc import SQLAlchemyError  # noqa: PLC0415

    if isinstance(err, SQLAlchemyError):
        return {"error": "DatabaseError"}
    return {"error": type(err).__name__, "message": str(err)}


def _setup(python_repo: str) -> None:
    """导入运行时、固定墙上时钟并装配分类解析器。"""
    import time  # noqa: PLC0415

    site._setup(python_repo, {})  # noqa: SLF001
    import app.api.dependencies.subscription  # noqa: F401, PLC0415
    from app.application.classification.reference import (  # noqa: PLC0415
        ClassificationCategoryResolver,
        configure_classification_category_resolver,
    )
    from app.schemas.category import ClassificationCategory, ClassificationPolicy  # noqa: PLC0415

    categories = [ClassificationCategory.model_construct(
        id=c["id"], media_type=c["media_type"], name=c["name"], path=c["path"], enabled=c.get("enabled", True), labels=[])
        for c in POLICY["categories"]]
    policy = ClassificationPolicy.model_construct(revision=POLICY["revision"], categories=categories)
    configure_classification_category_resolver(ClassificationCategoryResolver(lambda: policy))

    import importlib  # noqa: PLC0415

    # 先载入会读墙上时钟的模块，再统一替换（函数内的延迟导入否则会绕过替换）。
    for name in ("application.outbox", "db.adapters.outbox", "db.adapters.subscription", "db.adapters.subscriptionactivity",
                 "db.oper.subscribe", "db.oper.subscribehistory", "db.oper.subscribeactivity", "db.models.subscribe",
                 *(f"application.subscription.{m}" for m in ("activity", "complete", "contract", "delete", "identity", "lookup",
                                                             "mutation", "priority", "query", "write"))):
        importlib.import_module(f"app.{name}")

    real_strftime, real_localtime, real_time = time.strftime, time.localtime, time.time
    fixed = real_localtime(FIXED_EPOCH)

    class FixedTime:
        """只替换订阅表模型与仓储读取的墙上时钟。"""

        def __getattr__(self, name: str) -> Any:
            return getattr(time, name)

        def time(self) -> float:
            return float(FIXED_EPOCH)

        def localtime(self, secs: float | None = None) -> Any:
            return fixed if secs is None else real_localtime(secs)

        def strftime(self, fmt: str, value: Any = None) -> str:
            return real_strftime(fmt, value or fixed)

    assert real_time() > 0
    import datetime as dt  # noqa: PLC0415

    class FixedDateTime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return dt.datetime.fromtimestamp(FIXED_EPOCH, tz)

    for name, module in list(sys.modules.items()):
        if not name.startswith(("app.application.subscription", "app.application.outbox", "app.db.")) or module is None:
            continue
        if getattr(module, "time", None) is time:
            module.time = FixedTime()
        if getattr(module, "datetime", None) is dt.datetime:
            module.datetime = FixedDateTime


def _sorted(value: Any) -> Any:
    """按契约文件里的键顺序（排序后）重建输入，使 Python 与 Rust 看到相同的键顺序。"""
    return json.loads(json.dumps(value, ensure_ascii=False, sort_keys=True))


def _tables(engine: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with engine.connect() as conn:
        for table in TABLES:
            cols = [r[0] for r in conn.execute(text(
                "SELECT column_name FROM information_schema.columns WHERE table_name = :t ORDER BY ordinal_position"),
                {"t": table})]
            select = ", ".join(f"{c}::text" for c in cols)
            rows = conn.execute(text(f"SELECT {select} FROM {table} ORDER BY id")).all()
            out[table] = {"columns": cols, "rows": [list(row) for row in rows]}
    return out


def _mask(value: Any, tables: dict[str, Any]) -> tuple[Any, dict[str, Any]]:
    """随机标识按其在各表中首次出现的次序编号。"""
    order: dict[str, str] = {}
    for table in TABLES:
        for row in tables[table]["rows"]:
            for cell in row:
                for found in HEX.findall(cell or ""):
                    order.setdefault(found, f"<hex:{len(order) + 1}>")

    def walk(item: Any) -> Any:
        if isinstance(item, str):
            return HEX.sub(lambda m: order.get(m.group(), "<hex>"), item)
        if isinstance(item, dict):
            return {k: walk(v) for k, v in item.items()}
        if isinstance(item, (list, tuple)):
            return [walk(v) for v in item]
        return item

    return walk(value), walk(tables)


def _reset(engine: Any, statements: list[str]) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in TABLES:
            conn.execute(text(f"TRUNCATE {table} RESTART IDENTITY"))
        for statement in statements:
            conn.execute(text(statement.replace(":", "\\:")))


# ---------------------------------------------------------------------------
# 子进程：规则
# ---------------------------------------------------------------------------
def child_rules(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _setup(payload_["python_repo"])
    import dataclasses  # noqa: PLC0415
    import datetime as dt  # noqa: PLC0415

    from app.application.classification import reference  # noqa: PLC0415
    from app.application.subscription import complete, contract, priority  # noqa: PLC0415
    from app.application.subscription.query import subscription_search_due  # noqa: PLC0415
    from app.db.models.subscribe import subscription_identity_key  # noqa: PLC0415
    from app.domain.context import Context  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.schemas.mediaserver import NotExistMediaInfo  # noqa: PLC0415
    from app.schemas.subscribe import Subscribe  # noqa: PLC0415

    fields = [f.name for f in dataclasses.fields(contract.SubscriptionSnapshot)]

    def snapshot(data: dict[str, Any]) -> Any:
        values = {**{name: None for name in fields}, "id": 1, "name": "名", "state": "R", **data}
        return contract.SubscriptionSnapshot(**{k: v for k, v in values.items() if k in fields})

    def no_exists(raw: Any) -> Any:
        if raw is None:
            return None
        return {key: {season: NotExistMediaInfo.model_construct(require_complete_coverage=False, **info)
                      for season, info in seasons.items()} for key, seasons in raw.items()}

    def plain_no_exists(value: Any) -> Any:
        if value is None:
            return None
        return {key: [info.model_dump() for info in seasons.values()] for key, seasons in value.items()}

    metas = [MetaInfo(title) for title in TITLES]

    def context(title: int, selected: Any) -> Any:
        ctx = Context(meta_info=metas[title])
        ctx.selected_episodes = selected
        return ctx

    cases = []
    for index, data in enumerate(snapshot_cases()):
        data = _sorted(data)
        sub = snapshot(data)
        rng = random.Random(1000 + index)
        totals = [None, 0, rng.choice([1, 2, 6]), 10]
        out: dict[str, Any] = {
            "full_enabled": priority.is_full_best_version_enabled(sub),
            "episode_priority": priority.get_episode_priority(sub),
            "targets": [priority.get_best_version_target_episodes(sub, t) for t in totals],
            "downloaded": [priority.get_downloaded_best_version_episodes(sub, t) for t in totals],
            "pending": [priority.get_pending_best_version_episodes(sub, t) for t in totals],
            "pending_with": priority.get_pending_best_version_episodes_with_priority(sub, {"1": 100, "2": 50}),
            "lack": [priority.compute_lack_episode(sub, no_exists(n)) for n in NO_EXISTS],
            "current": priority.get_best_version_current_priority(sub),
            "current_with": priority.get_best_version_current_priority(sub, {"1": 80, "2": 90}),
            "progress": priority.prepare_subscribe_progress_fields(sub),
            "progress_touch": priority.prepare_subscribe_progress_fields(sub, no_exists(NO_EXISTS[2]), touch_last_update=True),
            "expansion": priority.prepare_best_version_total_expansion_fields(sub, 14),
            "total_change": [priority.prepare_total_episode_change_fields(sub, new, old) for new, old in ((14, 12), (2, 6), (5, 5), (0, 3))],
            "complete": priority.is_best_version_complete(sub),
            "complete_with": [priority.is_best_version_complete_with_priority(sub, p)
                              for p in (None, {str(e): 100 for e in range(1, 13)}, {"1": 100})],
            "completed_episodes": priority.get_best_version_completed_episodes(sub),
            "interested": [], "candidate": [],
            "full_season": [priority.is_full_season_resource(m, sub) for m in metas],
            "full_season_best": [priority.is_full_season_best_version_resource(m, sub) for m in metas],
            "prefer_full_episode": [priority.should_prefer_full_pack_for_episode_best_version(sub, p) for p in PRIORITIES],
            "prefer_full_initial": [priority.should_prefer_full_pack_for_initial_download(sub, key, no_exists(n))
                                    for n in NO_EXISTS for key in ("tmdb:100", "100")],
            "full_pack_first": [plain_no_exists(priority.build_full_pack_first_no_exists(sub, key, no_exists(n)))
                                for n in NO_EXISTS for key in ("tmdb:100", "100")],
            "annotate": [], "media_keys": contract.subscribe_media_keys(sub), "media_key": contract.subscribe_media_key(sub),
        }
        contexts = [(rng.randrange(len(TITLES)), rng.choice(SELECTED), rng.choice(PRIORITIES)) for _ in range(6)]
        for title, selected, value in contexts:
            ctx = context(title, selected)
            out["interested"].append(priority.get_best_version_interested_episodes(sub, ctx, value))
            accepted = priority.prepare_best_version_tv_candidate(sub, ctx, value)
            allowed = ctx.allowed_episodes
            out["candidate"].append([accepted, sorted(allowed) if allowed is not None else None])
            priority.annotate_subscription_download(sub, ctx)
            out["annotate"].append(ctx.subscription_download)
        cases.append({"snapshot": data, "totals": totals, "contexts": contexts, "expected": out})
    downloads = [[context(t, s) for t, s in group] for group in (((0, None), (1, None)), ((1, [9]), (2, None)), ((5, []),))]

    references = []
    resolver = reference.classification_category_resolver_snapshot()
    for cid, path, mtype in REFERENCES:
        r = resolver.resolve(category_id=cid, path_snapshot=path, media_type=mtype)
        references.append({"id": cid, "path": path, "type": mtype, "expected": {
            "category_id": r.category_id, "path": list(r.path), "state": r.state, "policy_revision": r.policy_revision,
            "message": r.message, "requested": r.requested, "stable": r.stable}})
    unavailable = reference.ClassificationCategoryResolver(lambda: None).resolve(category_id="x", path_snapshot="a/b", media_type=TV)

    def attempt(func: Any) -> Any:
        try:
            return {"value": func()}
        except Exception as err:  # noqa: BLE001
            return _error(err)

    payloads = [{"payload": p, "type": t, "expected": attempt(lambda p=p, t=t: json.dumps(  # type: ignore[misc]
        reference.normalize_classification_reference_payload(_sorted(p), media_type=t), ensure_ascii=False))}
        for p in REFERENCE_PAYLOADS for t in (TV, MOVIE)]
    views = []
    for data in VIEW_CASES:
        try:
            expected: Any = {"value": Subscribe.model_validate(_sorted(data)).model_dump_json()}
        except ValueError:
            expected = {"error": True}
        views.append({"info": data, "expected": expected})
    now = dt.datetime.fromisoformat(FIXED_UTC)
    due = [{**case, "expected": subscription_search_due(snapshot(case), case["default"], now)} for case in DUE_CASES]
    types = [{"input": raw, "expected": getattr(contract.resolve_subscribe_media_type(raw), "value", None)}
             for raw in (None, "", " ", "movie", " TV ", TV, " 电影 ", "系列", "合集", "未知", "Movie", "x")]

    def meta_view(data: dict[str, Any]) -> Any:
        meta = contract.build_subscribe_meta(snapshot(data))
        return {"name": meta.name, "year": meta.year, "begin_season": meta.begin_season, "type": meta.type.value,
                "media_source": meta.media_source, "media_id": meta.media_id}

    meta_cases = [{"snapshot": data, "expected": attempt(lambda data=data: meta_view(data))} for data in (  # type: ignore[misc]
        {"name": "剧甲 第二季", "type": TV, "year": "2024", "season": 1, "media_source": "themoviedb", "media_id": "1"},
        {"name": "剧甲 第二季", "type": "tv", "season": None}, {"name": "影", "type": "", "year": None}, {"id": 5, "name": "影", "type": "坏"},
        {"name": "影 2020", "type": None})]
    keys = [{"info": info, "added": contract.subscription_added_event_key(7, info, occurrence_id="occ"),
             "completed": complete.completion_event_key(7, info, occurrence_id="occ")}
            for info in ({}, {"media_source": "douban", "media_id": "1"}, {"media_source": None, "media_id": ""})]
    return {"titles": TITLES, "no_exists": [None if n is None else {k: list(v.values()) for k, v in n.items()} for n in NO_EXISTS],
            "priorities": PRIORITIES, "priority": cases,
            "downloaded_episodes": [priority.get_downloaded_episodes(group) for group in downloads],
            "policy": POLICY, "references": references,
            "reference_unavailable": {"state": unavailable.state, "message": unavailable.message, "path": list(unavailable.path)},
            "reference_payloads": payloads, "views": views, "search_due": due, "media_types": types, "metas": meta_cases,
            "identity_keys": [{"values": v, "expected": subscription_identity_key(v)} for v in IDENTITY_CASES], "event_keys": keys}


# ---------------------------------------------------------------------------
# 子进程：仓储与命令
# ---------------------------------------------------------------------------
class Runtime:
    """一次性库上的真实订阅仓储、命令与发布替身。"""

    def __init__(self, db_url: str) -> None:
        from app.application.outbox import SyncUnitOfWork  # noqa: F401, PLC0415

        self.engine, self.factory, self.aengine, self.afactory = site._engines(db_url)  # noqa: SLF001
        self.events: list[dict[str, Any]] = []
        self.publish_fail = False

    def run(self, coroutine: Any) -> Any:
        return site.LOOP.run_until_complete(coroutine)

    def record(self, topic: str, payload: dict[str, Any]) -> None:
        if self.publish_fail:
            raise RuntimeError("事件总线故障")
        self.events.append({"event": topic, "data": json.dumps(payload, ensure_ascii=False)})

    def publisher(self, topic: str) -> Any:
        async def publish(payload: dict[str, Any]) -> None:
            self.record(topic, payload)
        return publish

    async def project(self, *, target_source: Any, media_source: Any, media_id: str, mtype: Any, season: Any) -> Any:  # noqa: ARG002
        key = f"{media_source}:{media_id}"
        if media_id == "bad":
            raise RuntimeError("投影失败")
        return PROJECTIONS.get(key)

    def mutation(self, session: Any) -> Any:
        from app.application.subscription.mutation import SubscriptionMutationService  # noqa: PLC0415
        from app.db.adapters.outbox import SqlAlchemyAsyncOutboxDispatchStore, SqlAlchemyAsyncOutboxStager  # noqa: PLC0415
        from app.db.adapters.subscription import SessionSubscriptionHistoryRepository, SessionSubscriptionRepository  # noqa: PLC0415
        from app.db.uow import SqlAlchemyAsyncUnitOfWork  # noqa: PLC0415

        return SubscriptionMutationService(
            repository=SessionSubscriptionRepository(session), unit_of_work=SqlAlchemyAsyncUnitOfWork(session),
            outbox=SqlAlchemyAsyncOutboxStager(session), dispatch_store=SqlAlchemyAsyncOutboxDispatchStore(self.afactory),
            publish_modified=self.publisher("subscribe.modified"),
            history_repository=SessionSubscriptionHistoryRepository(session))

    def deletion(self, session: Any) -> Any:
        from app.application.subscription.delete import DeleteSubscribeCommand  # noqa: PLC0415
        from app.db.adapters.outbox import SqlAlchemyAsyncOutboxDispatchStore, SqlAlchemyAsyncOutboxStager  # noqa: PLC0415
        from app.db.adapters.subscription import SessionSubscriptionRepository  # noqa: PLC0415
        from app.db.uow import SqlAlchemyAsyncUnitOfWork  # noqa: PLC0415

        return DeleteSubscribeCommand(
            repository=SessionSubscriptionRepository(session), unit_of_work=SqlAlchemyAsyncUnitOfWork(session),
            publish_deleted=self.publisher("subscribe.deleted"), outbox=SqlAlchemyAsyncOutboxStager(session),
            dispatch_store=SqlAlchemyAsyncOutboxDispatchStore(self.afactory))

    def deletion_by_identity(self, session: Any) -> Any:
        from app.application.subscription.identity import DeleteSubscriptionsByIdentityCommand  # noqa: PLC0415
        from app.db.adapters.outbox import SqlAlchemyAsyncOutboxDispatchStore, SqlAlchemyAsyncOutboxStager  # noqa: PLC0415
        from app.db.adapters.subscription import SessionSubscriptionRepository  # noqa: PLC0415
        from app.db.uow import SqlAlchemyAsyncUnitOfWork  # noqa: PLC0415

        return DeleteSubscriptionsByIdentityCommand(
            repository=SessionSubscriptionRepository(session), unit_of_work=SqlAlchemyAsyncUnitOfWork(session),
            publish_deleted=self.publisher("subscribe.deleted"), handle_event_error=lambda *_: None,
            outbox=SqlAlchemyAsyncOutboxStager(session), dispatch_store=SqlAlchemyAsyncOutboxDispatchStore(self.afactory))

    def queries(self, session: Any) -> Any:
        from app.application.subscription.lookup import SubscriptionIdentityLookup  # noqa: PLC0415
        from app.application.subscription.query import SubscriptionQueryService  # noqa: PLC0415
        from app.db.adapters.subscription import SessionSubscriptionHistoryRepository, SessionSubscriptionRepository  # noqa: PLC0415

        repository = SessionSubscriptionRepository(session)
        return SubscriptionQueryService(
            repository=repository, async_repository=repository, history_repository=SessionSubscriptionHistoryRepository(session),
            identity_lookup=SubscriptionIdentityLookup(lambda **_: None, self.project))

    def close(self) -> None:
        self.engine.dispose()
        self.run(self.aengine.dispose())


def child_repository(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _setup(payload_["python_repo"])
    import dataclasses  # noqa: PLC0415

    from app.application.classification.reference import EffectiveClassificationSnapshot  # noqa: PLC0415
    from app.application.subscription.activity import SubscriptionActivity  # noqa: PLC0415
    from app.application.subscription.complete import CompleteSubscriptionCommand  # noqa: PLC0415
    from app.application.subscription.contract import SubscriptionIdentity, SubscriptionPatch  # noqa: PLC0415
    from app.application.subscription.delete import SubscribeDeletionActor  # noqa: PLC0415
    from app.application.subscription.mutation import SubscriptionActor  # noqa: PLC0415
    from app.application.subscription.query import SubscriptionQueryService  # noqa: PLC0415
    from app.application.subscription.write import add_subscribe  # noqa: PLC0415
    from app.db.adapters.outbox import SqlAlchemyOutboxDispatchStore, SqlAlchemyOutboxStager  # noqa: PLC0415
    from app.db.adapters.subscription import (  # noqa: PLC0415
        SessionSubscriptionHistoryRepository,
        SessionSubscriptionRepository,
        TransactionalSubscriptionRepository,
        _project_subscription,
    )
    from app.db.adapters.subscriptionactivity import (  # noqa: PLC0415
        TransactionalSubscriptionActivityRepository,
        project_activity,
    )
    from app.db.oper.subscribe import SubscribeOper  # noqa: PLC0415
    from app.db.oper.subscribeactivity import SubscribeActivityOper  # noqa: PLC0415
    from app.db.oper.subscribehistory import SubscribeHistoryOper  # noqa: PLC0415
    from app.db.uow import SqlAlchemyUnitOfWork  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    rt = Runtime(payload_["db_url"])
    activities = TransactionalSubscriptionActivityRepository(rt.factory, rt.afactory)
    writer = TransactionalSubscriptionRepository(sync_session=rt.factory, async_session=rt.afactory)

    def dump(value: Any) -> Any:
        if value is None or isinstance(value, (bool, int, float, str)):
            return value
        if isinstance(value, (list, tuple)):
            return [dump(v) for v in value]
        if hasattr(value, "to_dict") and dataclasses.is_dataclass(value):
            return value.to_dict()
        if dataclasses.is_dataclass(value):
            return {f.name: getattr(value, f.name) for f in dataclasses.fields(value)}
        if hasattr(value, "model_dump"):
            return value.model_dump(mode="json")
        return value

    def in_session(fn: Any, repository: Any = SessionSubscriptionRepository) -> Any:
        async def inner() -> Any:
            async with rt.afactory() as session:
                return await fn(repository(session))
        return rt.run(inner())

    def in_history(fn: Any) -> Any:
        return in_session(fn, SessionSubscriptionHistoryRepository)

    def identity(raw: dict[str, Any]) -> Any:
        return SubscriptionIdentity(**{**raw, "media_source": MediaSource(raw["media_source"])})

    def window(args: dict[str, Any], *names: str) -> dict[str, Any]:
        return {k: args[k] for k in ("page", "count", *names) if k in args}

    def actor(name: str) -> dict[str, Any]:
        return {"is_superuser": name == ADMIN, "name": name}

    def deletion_actor(name: str) -> Any:
        return SubscribeDeletionActor(username=name, is_superuser=name == ADMIN)

    def execute(name: str, args: dict[str, Any]) -> Any:  # noqa: C901, PLR0911, PLR0912, PLR0915
        if name == "get":
            return in_session(lambda r: r.async_get(args["id"]))
        if name == "list":
            return in_session(lambda r: r.async_list(**window(args, "state")))
        if name == "list_by_username":
            return in_session(lambda r: r.async_list_by_username(**window(args, "username", "state", "mtype")))
        if name == "count":
            return in_session(lambda r: r.async_count(**window(args, "username", "state", "mtype")))
        if name == "list_by_media_identity":
            return sorted(dump(in_session(lambda r: r.async_list_by_media_identity(
                media_source=MediaSource(args["source"]), media_id=args["id"]))), key=lambda s: s["id"])
        if name == "list_by_title":
            return sorted(dump(in_session(lambda r: r.async_list_by_title(args["title"], args.get("season")))), key=lambda s: s["id"])
        if name == "list_by_type":
            with rt.factory() as session:
                return sorted(dump([_project_subscription(s) for s in SubscribeOper(session).list_by_type(args["mtype"], args["days"])]),
                              key=lambda s: s["id"])
        if name in ("get_by", "exists"):
            with rt.factory() as session:
                repository = SessionSubscriptionRepository(session)
                value = getattr(repository, name)(identity(args["identity"]))
                return value if name == "get_by" else bool(value)
        if name == "search_ids":
            return in_session(lambda r: r.list_search_ids(args["username"], args["state"], args.get("mtype")))
        if name == "reference_rewrite":
            return in_session(lambda r: r.async_list_for_reference_rewrite())
        if name == "history_get":
            return in_history(lambda r: r.async_get(args["id"]))
        if name == "history_list":
            if "username" in args:
                return in_history(lambda r: r.async_list_by_type_and_username(args["mtype"], args["username"], **window(args)))
            return in_history(lambda r: r.async_list_by_type(args["mtype"], **window(args)))
        if name == "history_count":
            if "username" in args:
                return in_history(lambda r: r.async_count_by_type_and_username(args["mtype"], args["username"]))
            return in_history(lambda r: r.async_count_by_type(args["mtype"]))
        if name == "history_exists":
            raw = args["identity"]
            with rt.factory() as session:
                return bool(SubscribeHistoryOper(session).exists(MediaSource(raw["media_source"]), raw["media_id"], raw["season"],
                                                                 raw["episode_group"]))
        if name == "activity_get":
            return activities.get(args["key"], args["event"])
        if name == "activity_event":
            with rt.factory() as session:
                row = SubscribeActivityOper(session).get_event(args["event"])
                return project_activity(row) if row else None
        if name == "activity_page":
            async def page() -> Any:
                async with rt.afactory() as session:
                    rows = await SubscribeActivityOper(session).page(
                        args["key"], kind=args.get("kind"), since=args.get("since"), until=args.get("until"),
                        before=args.get("before"), limit=args["limit"])
                    return [project_activity(row) for row in rows]
            return rt.run(page())
        if name == "activity_list":
            return rt.run(activities.list_accessible(
                args["id"], args["user"], args["user"] == ADMIN, history=args.get("history", False), kind=args.get("kind"),
                since=None, before=args.get("before"), limit=args["limit"]))
        if name == "activity_one":
            return rt.run(activities.get_accessible(args["id"], args["event"], args["user"], args["user"] == ADMIN,
                                                    history=args.get("history", False)))
        if name == "activity_save":
            return activities.save(SubscriptionActivity(**{k: v for k, v in args["event"].items() if k != "id"}))
        if name == "reclaim_orphans":
            with rt.factory() as session:
                deleted = SubscribeActivityOper.reclaim_orphans(session, args["limit"])
                session.commit()
                return deleted
        if name in QUERY_OPS:
            async def query() -> Any:
                async with rt.afactory() as session:
                    return await QUERY_OPS[name](rt.queries(session), args, MediaSource, MediaType, identity)
            return rt.run(query())
        if name in ("media_exists", "by_source"):
            with rt.factory() as session:
                service = SubscriptionQueryService(repository=SessionSubscriptionRepository(session))
                if name == "by_source":
                    return service.get_by_source(args["keyword"])
                from types import SimpleNamespace  # noqa: PLC0415

                meta = SimpleNamespace(begin_season=args["season"]) if "season" in args else None
                return service.exists(media_info(args["media"]), meta)
        if name == "add":
            return list(writer.add(identity(args["identity"]), SubscriptionPatch(args["payload"]), args["username"], effect(args["effect"]),
                                   args.get("notification"), args.get("occurrence")))
        if name == "add_media":
            return list(add_subscribe(media_info(args["media"]), writer, None, None, None, **args["settings"]))
        if name in ("update", "status", "reset", "delete_history"):
            async def mutate() -> Any:
                async with rt.afactory() as session:
                    service = rt.mutation(session)
                    subject = SubscriptionActor(**actor(args["user"]))
                    if name == "update":
                        result = await service.update(args["id"], args["payload"], subject, scene=args.get("scene", "update"))
                    elif name == "status":
                        result = await service.update_status(args["id"], args["state"], subject)
                    elif name == "reset":
                        result = await service.reset(args["id"], subject)
                    else:
                        return await service.delete_history_with_status(args["id"], subject)
                    if result is None:
                        return None
                    return {"snapshot": result.snapshot.to_dict(), "old": result.old, "new": result.new,
                            "event_published": result.event_published, "pending_effects": list(result.pending_effects)}
            return rt.run(mutate())
        if name == "delete":
            async def delete() -> Any:
                async with rt.afactory() as session:
                    return await rt.deletion(session).execute_with_status(args["id"], deletion_actor(args["user"]))
            return rt.run(delete())
        if name == "delete_identity":
            async def delete_identity() -> Any:
                async with rt.afactory() as session:
                    return await rt.deletion_by_identity(session).execute(
                        MediaSource(args["source"]), args["id"], args["season"], deletion_actor(args["user"]))
            return rt.run(delete_identity())
        if name == "complete":
            return complete(args)
        raise ValueError(name)

    def media_info(raw: dict[str, Any]) -> Any:
        media = MediaInfo()
        media.from_dict({**raw, "type": MediaType(raw["type"])})
        return media

    def effect(kind: str) -> Any:
        if kind == "none":
            return None

        def run(subscribe_id: int) -> None:
            if kind == "fail":
                raise RuntimeError("提交后编排失败")
            rt.events.append({"event": "after_commit", "data": str(subscribe_id)})
        return run

    def complete(args: dict[str, Any]) -> Any:
        info = args.get("snapshot")
        if info is None:
            info = in_session(lambda r: r.async_get(args["id"])).to_dict()
        info = {**info, **args.get("override", {})}
        classification = None
        if raw := args.get("classification"):
            classification = EffectiveClassificationSnapshot(**{**raw, "category_path": tuple(raw["category_path"])})

        def notify() -> None:
            if args.get("notify") == "fail":
                raise RuntimeError("通知失败")
            rt.events.append({"event": "notify", "data": ""})

        with rt.factory() as session:
            CompleteSubscriptionCommand(
                repository=SessionSubscriptionRepository(session), unit_of_work=SqlAlchemyUnitOfWork(session),
                outbox=SqlAlchemyOutboxStager(session), dispatch_store=SqlAlchemyOutboxDispatchStore(rt.factory),
                publish=lambda payload: rt.record("subscribe.complete", payload),
            ).execute(args["id"], info, args["media"], notify, args.get("notification"), classification)
        return None

    scenarios = []
    for scenario in repository_scenarios():
        _reset(rt.engine, scenario["seed"])
        steps = []
        for raw in scenario["steps"]:
            step = _sorted(raw)
            rt.events = []
            rt.publish_fail = step["args"].get("publish") == "fail"
            try:
                result: Any = {"value": dump(execute(step["op"], step["args"]))}
            except Exception as err:  # noqa: BLE001
                result = _error(err)
            steps.append({**step, "result": json.loads(json.dumps(result, ensure_ascii=False)), "events": rt.events})
        masked, tables = _mask(steps, _tables(rt.engine))
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "steps": masked, "tables": tables})
    rt.close()
    return {"scenarios": scenarios, "projections": PROJECTIONS, "policy": POLICY}


def _window(args: dict[str, Any], *names: str) -> dict[str, Any]:
    return {k: args[k] for k in ("page", "count", *names) if k in args}


# ---------------------------------------------------------------------------
# 子进程：接口
# ---------------------------------------------------------------------------
def child_api(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    _setup(payload_["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import subscription as deps  # noqa: PLC0415
    from app.api.endpoints import subscribe as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415

    rt = Runtime(payload_["db_url"])

    def per_request(factory: Any) -> Any:
        async def dependency():  # type: ignore[no-untyped-def]  # noqa: ANN202
            async with rt.afactory() as session:
                yield factory(session)
        return dependency

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}

    class Statuses:
        async def for_subscriptions(self, ids: tuple[int, ...]) -> dict[int, Any]:
            return {i: EXECUTION_STATUSES[str(i)] for i in ids if str(i) in EXECUTION_STATUSES}

    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user: principal, auth_deps.get_current_active_user_async: principal,
        access.verify_apitoken: lambda: "contract", deps.get_subscription_query_service: per_request(rt.queries),
        deps.get_subscription_mutation_service: per_request(rt.mutation), deps.get_delete_subscribe_command: per_request(rt.deletion),
        deps.get_delete_subscriptions_by_identity_command: per_request(rt.deletion_by_identity),
        deps.get_subscription_execution_status_service: Statuses})
    client = TestClient(app, raise_server_exceptions=False)

    headers_of_interest = ("x-total-count", "x-result-count", "x-page", "x-page-size")
    scenarios = []
    for scenario in api_scenarios():
        _reset(rt.engine, scenario["seed"])
        exchanges = []
        for raw in scenario["requests"]:
            request = _sorted(raw)
            rt.events = []
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "raw" in request or "body" in request:
                content = request["raw"] if "raw" in request else json.dumps(request["body"], ensure_ascii=False)
                kwargs["content"] = content.encode()
                kwargs["headers"]["content-type"] = "application/json"
            if "query" in request:
                kwargs["params"] = request["query"]
            response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
            exchanges.append({"request": request, "response": {
                "status": response.status_code,
                "headers": {h: response.headers[h] for h in headers_of_interest if h in response.headers},
                "json": response.json()}, "events": rt.events})
        exchanges, tables = _mask(exchanges, _tables(rt.engine))
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "exchanges": exchanges, "tables": tables})
    rt.close()
    return {"principals": PRINCIPALS, "projections": PROJECTIONS, "execution_statuses": EXECUTION_STATUSES, "policy": POLICY,
            "scenarios": scenarios}


QUERY_OPS: dict[str, Any] = {
    "public_list": lambda q, a, _s, _t, _i: q.list_public(**_window(a, "username")),
    "public_count": lambda q, a, _s, _t, _i: q.count_public(a.get("username")),
    "public_get": lambda q, a, _s, _t, _i: q.get_public(a["id"]),
    "public_by_identity": lambda q, a, s, _t, _i: q.list_by_media_identity(s(a["source"]), a["id"]),
    "projected": lambda q, a, _s, _t, i: q.list_by_projected_identity(i(a["identity"]), a.get("username")),
    "by_metadata": lambda q, a, _s, t, _i: q.list_by_video_metadata(title=a["title"], year=a["year"], media_type=t(a["mtype"]),
                                                                    season=a.get("season")),
    "public_history": lambda q, a, _s, _t, _i: q.list_history(a["mtype"], **_window(a, "username")),
    "public_history_count": lambda q, a, _s, _t, _i: q.count_history(a["mtype"], username=a.get("username")),
}

CHILDREN = {"rules": child_rules, "repository": child_repository, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t72")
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
        return transfer._meta(python_repo, {"generator": GENERATOR, "fixed_utc": FIXED_UTC, **extra})  # noqa: SLF001

    def run(mode: str) -> Any:
        return site._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))

    rules = transfer._run_child("rules", python_repo)  # noqa: SLF001
    transfer._write(output / "rules.json", {"meta": meta({  # noqa: SLF001
        "snapshots": len(rules["priority"]), "references": len(rules["references"]) + len(rules["reference_payloads"]),
        "views": len(rules["views"])}), **rules})
    normalization = {"hex": "随机标识按在场景结束时各表中首次出现的次序写成 <hex:n>，不在表里的写成 <hex>"}
    repository = run("repository")
    steps = sum(len(s["steps"]) for s in repository["scenarios"])
    transfer._write(output / "repository.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(repository["scenarios"]), "steps": steps, "normalization": normalization}), **repository})
    api = run("api")
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(api["scenarios"]), "exchanges": exchanges, "normalization": normalization}), **api})
    print(f"rules {len(rules['priority'])} 个快照，repository {steps} 步，api {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
