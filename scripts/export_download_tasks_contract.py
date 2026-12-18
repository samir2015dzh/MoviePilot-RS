#!/usr/bin/env python3
"""
从 Python 版导出下载任务管理接口契约（工单 #52：下载器运行时与任务管理接口）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_tasks_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_tasks \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t52

输出 ``api.json``：用 ``TestClient`` 调用 ``app/api/endpoints/download.py`` 的查询、启停、删除、高级修改、
识别归类、可用下载器与下载路径接口，以及 ``GET /dashboard/downloader``。下载器为真实的
``QbittorrentModule``（连 ``scripts/export_qbittorrent_contract.py`` 的脚本化 WebUI 模拟服务），按 4.x、5.0
与 5.2 三个画像各跑一遍全部场景；每组场景重新启动模拟服务、重新装配模块并按 ``history`` 写回下载记录。
记录每个接口请求与响应、识别调用（不含元数据对象）以及模拟服务收到的全部请求与应答（``step`` 为接口
请求序号，装配阶段为 -1）。下载记录表在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）中。

下载器配置带路径映射（本地 ``<root>/downloads`` 对应下载器 ``/downloads``），因此模拟服务的往来报文不含
临时根目录；接口响应中的临时根目录写为 ``<root>``，端口写为 ``<port>``。仪表盘剩余空间随机器变化，
写为 ``<free_space>``。识别替身按来源与编号返回固定结果，按元数据识别为空；分类策略为空。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_download_tasks_contract.py"
SCRIPTS = Path(__file__).resolve().parent
R = "<root>"
FREE_SPACE = "<free_space>"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


qbmock = _load("export_qbittorrent_contract")
transfer = _load("export_transfer_api_contract")

HA = "a" * 40
HB = "b" * 40
HC = "c" * 40
HD = "d" * 40
HX = "e" * 40
H64 = "f" * 64

STORAGES = [{"type": "local", "name": "本地存储"}, {"type": "rclone", "name": "RClone"}]


def _torrents(v5: bool) -> list[dict[str, Any]]:
    """模拟服务中的任务（下载器侧路径）。"""
    t = qbmock._torrent  # noqa: SLF001
    return [
        t(HA, "Movie.2026.1080p.WEB-DL", "stoppedDL" if v5 else "downloading", progress=0.5, amount_left=536870912,
          completed=536870912, dlspeed=1048576, upspeed=2048, v5=v5, save_path="/downloads/movies",
          content_path="/downloads/movies/Movie.2026.1080p.WEB-DL"),
        t(HB, "Show.S01.1080p.WEB-DL", "downloading", progress=0.25, amount_left=805306368, completed=268435456,
          v5=v5, save_path="/downloads/tv/", content_path="/downloads/tv/Show.S01.1080p.WEB-DL"),
        t(HC, "Single.2025.1080p.mkv", "stalledUP" if not v5 else "stoppedUP", v5=v5, save_path="/downloads/movies",
          content_path="/downloads/movies/Single.2025.1080p.mkv"),
        t(HD, "Untracked.2024.1080p", "downloading", progress=0.1, amount_left=966367641, completed=107374183,
          v5=v5, save_path="/downloads", tags=""),
    ]


FILES = {
    HB: [
        {"availability": 1, "index": 0, "is_seed": False, "name": "Show.S01.1080p.WEB-DL/S01E01.mkv",
         "piece_range": [0, 63], "priority": 1, "progress": 0.5, "size": 536870912},
        {"availability": 1, "index": 1, "is_seed": False, "name": "Show.S01.1080p.WEB-DL/S01E02.mkv",
         "piece_range": [64, 127], "priority": 1, "progress": 0, "size": 536870912},
    ],
    HC: [
        {"availability": 1, "index": 0, "is_seed": True, "name": "Single.2025.1080p.mkv",
         "piece_range": [0, 63], "priority": 1, "progress": 1, "size": 1073741824},
    ],
}


def _profile(base: dict[str, Any], v5: bool) -> dict[str, Any]:
    keys = ("app_version", "api_version", "cookie_name", "login_fail")
    return {**{k: base[k] for k in keys if k in base}, "torrents": _torrents(v5), "files": FILES,
            "preferences": {"incomplete_files_ext": False}}


PROFILES = {
    "v4": _profile(qbmock.PROFILE_V4, False),
    "v50": _profile(qbmock.PROFILE_V50, True),
    "v52": _profile(qbmock.PROFILE_V52, True),
}

DOWNLOADERS = [
    {"name": "qb", "type": "qbittorrent", "enabled": True, "default": True,
     "config": {"host": "http://127.0.0.1:<port>", "username": qbmock.USERNAME, "password": qbmock.PASSWORD},
     "path_mapping": [[f"{R}/downloads", "/downloads"]]},
    {"name": "tr", "type": "transmission", "enabled": False, "default": False, "config": {}},
    {"name": "qb2", "type": "qbittorrent", "enabled": 1, "default": False, "config": {}},
]


def _directories() -> list[dict[str, Any]]:
    base = {"media_category": "", "download_type_folder": False, "download_category_folder": False,
            "overwrite_mode": "never", "renaming": True, "notify": False, "monitor_type": "downloader",
            "transfer_type": "copy", "library_storage": "local", "scraping": False,
            "library_type_folder": False, "library_category_folder": False}
    return [
        {**base, "name": "电影下载", "storage": "local", "download_path": f"{R}/downloads/movies", "priority": 0,
         "media_type": "电影", "download_category_folder": True, "library_path": f"{R}/library/movies"},
        {**base, "name": "剧集下载", "storage": "local", "download_path": f"{R}/downloads/tv", "priority": 1,
         "media_type": "电视剧", "library_path": f"{R}/library/tv"},
        {**base, "name": "通用下载", "storage": "local", "download_path": f"{R}/downloads", "priority": 2,
         "media_type": "", "download_type_folder": True, "download_category_folder": True,
         "library_path": f"{R}/library"},
        {**base, "name": "网盘", "storage": "rclone", "download_path": "/remote/dl", "priority": 3,
         "media_type": "电视剧", "media_category": "国产剧", "library_path": "/remote/lib",
         "library_storage": "rclone"},
        {**base, "name": "只整理", "storage": "local", "download_path": "", "priority": 4, "media_type": "",
         "library_path": f"{R}/library2"},
    ]


# 本地目录树：电影任务有独立顶层目录（存在于本地），剧集任务的目录不在本地（经下载器文件清单确认）。
TREE = [
    "downloads/movies/Movie.2026.1080p.WEB-DL/Movie.2026.1080p.WEB-DL.mkv",
    "downloads/movies/Single.2025.1080p.mkv",
    "downloads/other/keep.txt",
]

RECOGNIZED: dict[str, dict[str, Any]] = {
    "100": {"type": "电影", "title": "测试电影", "year": "2026", "tmdb_id": 100, "media_source": "themoviedb",
            "media_id": "100", "original_title": "Test Movie", "category": "华语电影"},
    "200": {"type": "电视剧", "title": "测试剧集", "year": "2025", "tmdb_id": 200, "media_source": "themoviedb",
            "media_id": "200", "original_title": "Test Show", "category": "国产剧"},
    "300": {"type": "电影", "title": "Bad/Name: 2", "year": "2024", "tmdb_id": 300, "media_source": "themoviedb",
            "media_id": "300", "original_title": "Bad", "category": "外语电影"},
}

_HISTORY_BASE = {"year": None, "media_source": None, "media_id": None, "seasons": None, "episodes": None,
                 "image": None, "poster": None, "torrent_description": None, "torrent_site": None,
                 "userid": None, "channel": None, "note": None, "media_category_id": None,
                 "media_category": None, "episode_group": None}

HISTORY = [
    {**_HISTORY_BASE, "path": f"{R}/downloads/movies/Movie.2026.1080p.WEB-DL", "type": "电影", "title": "测试电影",
     "year": "2026", "media_source": "themoviedb", "media_id": "100", "image": "/backdrop.jpg",
     "poster": "/poster.jpg", "downloader": "qb", "download_hash": HA, "torrent_name": "Movie.2026.1080p.WEB-DL",
     "torrent_site": "测试站", "userid": "2", "username": "manager", "date": "2026-08-27 09:00:00",
     "media_category": "华语电影"},
    {**_HISTORY_BASE, "path": f"{R}/downloads/tv/Show.S01.1080p.WEB-DL", "type": "电视剧", "title": "测试剧集",
     "year": "2025", "media_source": "themoviedb", "media_id": "200", "seasons": "S01", "episodes": "E01-E02",
     "downloader": "qb", "download_hash": HB, "torrent_name": "Show.S01.1080p.WEB-DL", "userid": "3",
     "username": "viewer", "date": "2026-08-27 09:10:00", "episode_group": "group-1"},
    {**_HISTORY_BASE, "path": f"{R}/downloads/movies/Single.2025.1080p.mkv", "type": "电影", "title": "单文件",
     "downloader": None, "download_hash": HC, "torrent_name": "Single.2025.1080p.mkv",
     "torrent_description": "单文件电影", "username": "admin", "date": "2026-08-27 09:20:00"},
    {**_HISTORY_BASE, "path": "/elsewhere/Gone", "type": "电影", "title": "已删除", "downloader": "qb",
     "download_hash": HX, "torrent_name": "Gone.2020", "username": "admin", "date": "2026-08-27 09:30:00"},
]

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "manager": {"id": 2, "name": "manager", "is_superuser": False, "permissions": {"manage": True}},
    "viewer": {"id": 3, "name": "viewer", "is_superuser": False, "permissions": {"search": True}},
    "nobody": {"id": 4, "name": "nobody", "is_superuser": False, "permissions": {"discovery": True}},
}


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


D = "/download"
MOVIE_TARGET = f"{R}/downloads/movies/华语电影"
EXPECT_MOVIE = {"expected_current_path": f"{R}/downloads/movies", "expected_target_path": MOVIE_TARGET,
                "expected_content_path": f"{R}/downloads/movies/Movie.2026.1080p.WEB-DL",
                "expected_root_name": "测试电影 (2026)"}

SCENARIOS: list[dict[str, Any]] = [
    {"name": "query", "requests": [
        req("GET", f"{D}/", user="admin"),
        req("GET", f"{D}/", user="manager", query={"name": "qb"}),
        req("GET", f"{D}/", user="viewer"),
        req("GET", f"{D}/", user="nobody"),
        req("GET", f"{D}/", user="admin", query={"name": "missing"}),
        req("GET", f"{D}/", user="admin", query={"page": "1", "count": "1"}),
        req("GET", f"{D}/clients", user="viewer"),
        req("GET", f"{D}/paths", user="viewer"),
        req("GET", f"{D}/paths", user="viewer", query={"page": "2", "count": "1"}),
        req("GET", "/dashboard/downloader", user="admin"),
        req("GET", "/dashboard/downloader", user="admin", query={"name": "qb"}),
        req("GET", "/dashboard/downloader", user="admin", query={"name": "missing"}),
        req("GET", "/dashboard/downloader", user="manager"),
    ]},
    {"name": "control", "requests": [
        req("GET", f"{D}/start/{HA}"),
        req("GET", f"{D}/stop/{HA}", query={"name": "qb"}),
        req("GET", f"{D}/stop/{HA}", query={"name": "missing"}),
        req("GET", f"{D}/start/{HA}", user="viewer"),
        req("DELETE", f"{D}/{HC}"),
        req("DELETE", f"{D}/{HC}", query={"name": "qb"}),
        req("DELETE", f"{D}/{HC}", user="viewer"),
    ]},
    {"name": "update", "requests": [
        req("PATCH", f"{D}/{HA}", {}),
        req("PATCH", f"{D}/{HA}", {"tags": [" ", ""], "trackers": []}),
        req("PATCH", f"{D}/xyz", {"action": "start"}),
        req("PATCH", f"{D}/{HA}", {"action": "pause"}),
        req("PATCH", f"{D}/{HA}", {"tags": [1]}),
        req("PATCH", f"{D}/{HA}", {"tags": "电影"}),
        req("PATCH", f"{D}/{HA}", raw="{"),
        req("PATCH", f"{D}/{HA}", {"download_limit": "fast"}),
        req("PATCH", f"{D}/{HA}", {"seeding_time_limit": 1.5}),
        req("PATCH", f"{D}/{HA}", {"action": "start"}, user="viewer"),
        req("PATCH", f"{D}/{HA}", {"tags": ["电影", " 4K ", ""], "action": "start"}),
        req("PATCH", f"{D}/{HA}", {"action": "stop", "downloader": "qb"}),
        req("PATCH", f"{D}/{HA}", {"download_limit": 1024, "upload_limit": "0", "trackers": ["https://t.test/a", " "],
                                   "category": "movie", "ratio_limit": 2, "seeding_time_limit": 60,
                                   "downloader": "qb"}),
        req("PATCH", f"{D}/{HA}", {"save_path": f"{R}/downloads/other"}),
        req("PATCH", f"{D}/{HA}", {"save_path": "relative/path"}),
        req("PATCH", f"{D}/{HA}", {"save_path": f"{R}/downloads/../etc"}),
        req("PATCH", f"{D}/{HX}", {"tags": ["电影"]}),
        req("PATCH", f"{D}/{HX}", {"tags": ["电影"], "downloader": "missing"}),
        req("PATCH", f"{D}/{H64}", {"action": "start"}),
    ]},
    {"name": "classify_errors", "requests": [
        req("POST", f"{D}/{HD}/classify-source", {}),
        req("POST", f"{D}/xyz/classify-source", {}),
        req("POST", f"{D}/{HX}/classify-source", {}),
        req("POST", f"{D}/{HA}/classify-source", {"mode": "manual"}),
        req("POST", f"{D}/{HA}/classify-source", {"mode": "manual", "target_path": "  "}),
        req("POST", f"{D}/{HA}/classify-source", {"media_id": "100"}),
        req("POST", f"{D}/{HA}/classify-source", {"type_name": "动漫"}),
        req("POST", f"{D}/{HA}/classify-source", {"mode": "auto"}),
        req("POST", f"{D}/{HA}/classify-source", {"execute": None}),
        req("POST", f"{D}/{HA}/classify-source", {"media_source": "unknown"}),
        req("POST", f"{D}/{HA}/classify-source", {}, user="viewer"),
        req("POST", f"{D}/{HC}/classify-source", {}),
        req("POST", f"{D}/{HC}/classify-source", {"media_source": "themoviedb", "media_id": "100"}),
        req("POST", f"{D}/{HA}/classify-source", {"media_category": "不存在/分类"}),
        req("POST", f"{D}/{HA}/classify-source", {"media_source": "themoviedb", "media_id": "999"}),
        req("POST", f"{D}/{HA}/classify-source", {"mode": "manual", "target_path": "relative"}),
        req("POST", f"{D}/{HA}/classify-source", {"downloader": "missing"}),
        req("POST", f"{D}/{HA}/classify-source", {"execute": True}),
    ]},
    {"name": "classify_preview", "requests": [
        req("POST", f"{D}/{HA}/classify-source", {}),
        req("POST", f"{D}/{HA}/classify-source", {"smart_rename": False}),
        req("POST", f"{D}/{HA}/classify-source", {"media_source": "themoviedb", "media_id": "300"}),
        req("POST", f"{D}/{HB}/classify-source", {}),
        req("POST", f"{D}/{HB}/classify-source", {"smart_rename": False, "episode_group": "group-2"}),
        req("POST", f"{D}/{HB}/classify-source", {"type_name": "电影", "media_source": "themoviedb",
                                                  "media_id": "100"}),
        req("POST", f"{D}/{HC}/classify-source", {"mode": "manual", "target_path": f"{R}/downloads/other",
                                                  "smart_rename": False}),
        req("POST", f"{D}/{HC}/classify-source", {"mode": "manual", "target_path": f"{R}/downloads/movies",
                                                  "smart_rename": False, "type_name": "电视剧"}),
        req("POST", f"{D}/{HB}/classify-source", {"mode": "manual", "target_path": f"{R}/downloads/tv/"}),
    ]},
    {"name": "classify_execute", "requests": [
        req("POST", f"{D}/{HA}/classify-source", {"execute": True, **EXPECT_MOVIE}),
        req("POST", f"{D}/{HA}/classify-source", {"execute": True, **EXPECT_MOVIE,
                                                  "expected_root_name": "其他"}),
        req("POST", f"{D}/{HA}/classify-source", {"execute": True, "smart_rename": False, "mode": "manual",
                                                  "target_path": f"{R}/downloads/other",
                                                  "expected_current_path": f"{R}/downloads/movies",
                                                  "expected_target_path": f"{R}/downloads/other",
                                                  "expected_content_path":
                                                      f"{R}/downloads/movies/Movie.2026.1080p.WEB-DL",
                                                  "expected_root_name": "Movie.2026.1080p.WEB-DL"}),
        req("POST", f"{D}/{HB}/classify-source", {"execute": True, "mode": "manual",
                                                  "target_path": f"{R}/downloads/tv",
                                                  "expected_current_path": f"{R}/downloads/tv",
                                                  "expected_target_path": f"{R}/downloads/tv",
                                                  "expected_content_path": f"{R}/downloads/tv/Show.S01.1080p.WEB-DL",
                                                  "expected_root_name": "测试剧集 (2025)"}),
        req("POST", f"{D}/{HB}/classify-source", {"execute": True, "smart_rename": False,
                                                  "expected_current_path": f"{R}/downloads/tv"}),
    ]},
]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class FakeMediaChain:
    """识别替身：按来源与编号返回固定结果，按元数据识别为空；记录调用参数（不含元数据对象）。"""

    calls: list[dict[str, Any]] = []

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        pass

    @staticmethod
    def _record(method: str, kwargs: dict[str, Any]) -> None:
        FakeMediaChain.calls.append({"method": method, **{
            key: getattr(value, "value", value) for key, value in kwargs.items() if key != "meta"}})

    def recognize_media(self, **kwargs: Any) -> Any:  # noqa: D102
        self._record("recognize_media", kwargs)
        spec = RECOGNIZED.get(str(kwargs.get("media_id")))
        return transfer._media(spec) if spec else None  # noqa: SLF001

    def recognize_by_meta(self, meta: Any, **kwargs: Any) -> Any:  # noqa: D102, ARG002
        self._record("recognize_by_meta", kwargs)
        return None


def _normalize(value: Any, root: str, port: int, closed: int) -> Any:
    """临时根目录写成 ``<root>``，端口写成 ``<port>``。"""
    if isinstance(value, dict):
        return {key: _normalize(item, root, port, closed) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_normalize(item, root, port, closed) for item in value]
    if isinstance(value, str):
        return qbmock._normalize(value.replace(root, R), port, closed)  # noqa: SLF001
    return value


def _denormalize(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {key: _denormalize(item, root) for key, item in value.items()}
    if isinstance(value, list):
        return [_denormalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(R, root)
    return value


def _seed(engine: Any, root: str) -> list[dict[str, Any]]:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        conn.execute(text("DELETE FROM downloadhistory"))
        conn.execute(text("ALTER SEQUENCE downloadhistory_id_seq RESTART WITH 1"))
        for row in _denormalize(HISTORY, root):
            columns = list(row)
            conn.execute(text(
                f"INSERT INTO downloadhistory ({', '.join(columns)}) VALUES "
                f"({', '.join(':' + c for c in columns)})"), {**row, "note": None})
        raw = conn.execute(text(
            "SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM downloadhistory t")).scalar_one()
    return json.loads(raw)


def _driver() -> str:
    """优先 psycopg 3，没有时用 psycopg2（两者都只用于连一次性库）。"""
    try:
        import psycopg  # noqa: F401, PLC0415
    except ImportError:
        return "psycopg2"
    return "psycopg"


def _execute(url: str, sql: str) -> None:
    if _driver() == "psycopg":
        import psycopg  # noqa: PLC0415

        with psycopg.connect(url, autocommit=True) as conn:
            conn.execute(sql)
        return
    import psycopg2  # noqa: PLC0415

    conn = psycopg2.connect(url)
    try:
        conn.autocommit = True
        with conn.cursor() as cursor:
            cursor.execute(sql)
    finally:
        conn.close()


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除（同 #51 导出脚本）。"""
    import secrets  # noqa: PLC0415
    from urllib.parse import urlsplit, urlunsplit  # noqa: PLC0415

    name = f"{prefix}_{os.getpid()}_{secrets.token_hex(4)}"
    _execute(pg_url, f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        _execute(target, (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8"))
        return func(target, transfer._pg_env(pg_url, name))  # noqa: SLF001
    finally:
        _execute(pg_url, f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    root = tempfile.mkdtemp(prefix="mp52a-")
    try:
        for rel in TREE:
            path = Path(root) / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"x")
        system_config: dict[str, Any] = {"Storages": STORAGES, "Directories": _denormalize(_directories(), root)}
        transfer._bootstrap(payload["python_repo"], system_config)  # noqa: SLF001
        from types import SimpleNamespace  # noqa: PLC0415

        from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
        from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
        from fastapi.testclient import TestClient  # noqa: PLC0415
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app import factory as app_factory  # noqa: PLC0415
        from app.adapters.web.security import access  # noqa: PLC0415
        from app.api import context as api_context  # noqa: PLC0415
        from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
        from app.api.dependencies import dashboard as dashboard_deps  # noqa: PLC0415
        from app.api.endpoints import dashboard as dashboard_endpoint  # noqa: PLC0415
        from app.api.endpoints import download as endpoint  # noqa: PLC0415
        from app.api.response import ResponseAPIRoute  # noqa: PLC0415
        from app.chain.dashboard import DashboardChain  # noqa: PLC0415
        from app.chain.download import DownloadChain  # noqa: PLC0415
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
        from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415
        from app.schemas.token import TokenPayload  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", f"postgresql+{_driver()}://", 1))
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        history_repository = TransactionalDownloadHistoryRepository(sync_session=factory, async_session=None)
        state: dict[str, Any] = {}

        def new_chain(cls: Any = DownloadChain) -> Any:
            chain = object.__new__(cls)
            chain.download_history_repository = history_repository
            chain._module_dispatcher = transfer.LocalModuleDispatcher(state["module"])  # noqa: SLF001
            chain.modulemanager = SimpleNamespace(get_running_module=lambda _name: state["module"])
            chain.eventmanager = transfer.SilentEventManager()
            return chain

        endpoint.DownloadChain = lambda: new_chain()  # type: ignore[attr-defined]
        endpoint.MediaChain = FakeMediaChain  # type: ignore[attr-defined]
        dashboard_deps.DashboardChain = lambda: new_chain(DashboardChain)  # type: ignore[attr-defined]

        def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
            data = PRINCIPALS[request.headers["x-contract-user"]]
            return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

        principal.__annotations__ = {"request": Request}

        def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
            data = PRINCIPALS[request.headers["x-contract-user"]]
            return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                                purpose="authentication")

        token.__annotations__ = {"request": Request}

        app = FastAPI()
        app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
        app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
        app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
        app.router.route_class = ResponseAPIRoute
        app.include_router(endpoint.router, prefix="/api/v1/download")
        app.include_router(dashboard_endpoint.router, prefix="/api/v1/dashboard")
        app.dependency_overrides[auth_deps.get_current_active_user] = principal
        app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
        app.dependency_overrides[access.verify_token] = token
        # 仪表盘的接口配置快照取组合根登记的配置（同 #51 导出脚本的登记方式）。
        app.dependency_overrides[api_context.get_api_runtime_config] = api_context.get_api_runtime_config_snapshot
        client = TestClient(app, raise_server_exceptions=False)

        profiles = []
        for profile_name, profile in PROFILES.items():
            scenarios = []
            for scenario in SCENARIOS:
                recorder = qbmock._Recorder()  # noqa: SLF001
                sleeps: list[float] = []
                qbmock._patch_sleep(sleeps)  # noqa: SLF001
                server, port = qbmock._start_mock(profile, recorder)  # noqa: SLF001
                closed = qbmock._closed_port()  # noqa: SLF001
                try:
                    downloaders = qbmock._substitute(_denormalize(DOWNLOADERS, root), port, closed)  # noqa: SLF001
                    system_config["Downloaders"] = downloaders
                    configure_service_config_reader(lambda _key, _configs=downloaders: _configs)
                    module = QbittorrentModule()
                    module.init_module()
                    state["module"] = module
                    history = _normalize(_seed(engine, root), root, port, closed)
                    exchanges = []
                    for index, spec in enumerate(scenario["requests"]):
                        recorder.step = index
                        FakeMediaChain.calls = []
                        request = _denormalize(spec, root)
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
                        body = response.json()
                        data = body.get("data") if isinstance(body, dict) else None
                        if request["path"].startswith("/dashboard/") and isinstance(data, dict) \
                                and data.get("free_space"):
                            data["free_space"] = FREE_SPACE
                        exchanges.append({"request": spec, "response": _normalize(
                            {"status": response.status_code, "json": body}, root, port, closed),
                            "recognize_calls": _normalize(FakeMediaChain.calls, root, port, closed)})
                        recorder.step = -2
                    module.stop()
                    scenarios.append({"name": scenario["name"], "history": history, "exchanges": exchanges,
                                      "qbittorrent": _normalize(recorder.exchanges, root, port, closed),
                                      "sleeps": sleeps})
                finally:
                    server.shutdown()
                    server.server_close()
            profiles.append({"name": profile_name,
                             "profile": {k: v for k, v in profile.items()
                                         if k in ("app_version", "api_version", "cookie_name")},
                             "scenarios": scenarios})
        engine.dispose()
        return {"principals": PRINCIPALS, "tree": TREE, "downloaders": DOWNLOADERS,
                "system_config": {"Storages": STORAGES, "Directories": _directories()},
                "recognized": RECOGNIZED, "torrents": {k: v["torrents"] for k, v in PROFILES.items()},
                "files": FILES, "profiles": profiles}
    finally:
        shutil.rmtree(root)


CHILDREN = {"api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t52")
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
    script = os.path.abspath(__file__)

    def run(url: str, env: dict[str, str]) -> Any:
        transfer.__file__ = script  # 子进程运行本脚本
        return transfer._run_child("api", python_repo, {"db_url": url}, env)  # noqa: SLF001

    api = _with_database(args.pg_url, args.pg_prefix, run)
    exchanges = sum(len(s["exchanges"]) for p in api["profiles"] for s in p["scenarios"])
    requests = sum(len(s["qbittorrent"]) for p in api["profiles"] for s in p["scenarios"])
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "profiles": len(api["profiles"]), "exchanges": exchanges,
        "qbittorrent_requests": requests,
        "normalization": {"root": R, "port": "模拟服务端口写成 <port>", "free_space": FREE_SPACE,
                          "request_headers": list(qbmock.RECORDED_REQUEST_HEADERS),
                          "credentials": {"username": qbmock.USERNAME, "password": qbmock.PASSWORD}}})
    transfer._write(output / "api.json", {"meta": meta, **api})  # noqa: SLF001
    print(f"{len(api['profiles'])} 个画像共 {exchanges} 次接口请求（模拟服务收到 {requests} 次请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
