#!/usr/bin/env python3
"""
从 Python 版导出手动添加下载接口契约（工单 #56：单个下载提交链与下载接口）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_add_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_add \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t56

输出 ``api.json``：用 ``TestClient`` 调用 ``app/api/endpoints/download.py`` 的 ``POST /download/`` 与
``POST /download/add``，经真实的 ``DownloadChain.download_single``（下载历史、失败记录、待确认记录与可恢复的
``download.added`` Outbox 写进一次性 PostgreSQL 库）提交到真实的 ``QbittorrentModule``（连
``scripts/export_qbittorrent_contract.py`` 的脚本化 WebUI 模拟服务）。按 4.x、5.0 与 5.2 三个画像各跑一遍全部
场景；每组场景重新启动模拟服务、清空相关表并重新装配模块。种子文件由子进程内的站点模拟服务按路径提供
（不存在的路径返回 404），记录收到的请求路径。

固定部分：当前时间 ``FIXED_NOW``（时区 ``TIMEZONE``），下载事实标识 ``OCCURRENCE``，下载器临时标签按序生成
``MPTAG00001``……；识别替身按来源与编号返回 ``recognized`` 中的固定结果，按元数据识别为空，跨来源投影
（``convert_media_identity``）无结果，媒体补全原样返回；链式事件（资源下载、资源提交）没有处理器，
``DownloadAdded`` 的即时投递只记录载荷的事件键；通知（``post_message``）与系统消息记录原样。

记录每个接口请求与响应、识别调用（不含元数据对象）、通知与系统消息，每组场景结束时的
``downloadhistory``、``downloadfiles``、``downloadfailure``、``downloadpending`` 与 ``outboxmessage`` 表，
模拟服务收到的全部请求与应答（``step`` 为接口请求序号）、``time.sleep`` 的等待秒数与生成的临时标签。
临时根目录写为 ``<root>``，模拟服务端口写为 ``<port>``，站点模拟服务端口写为 ``<site_port>``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_download_add_contract.py"
SCRIPTS = Path(__file__).resolve().parent
R = "<root>"
SITE = "http://127.0.0.1:<site_port>"
FIXED_NOW = "2026-12-10T08:00:00+00:00"
OCCURRENCE = "0123456789abcdef0123456789abcdef"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


qbmock = _load("export_qbittorrent_contract")
transfer = _load("export_transfer_api_contract")
submit = _load("export_download_submit_contract")
tasks = _load("export_download_tasks_contract")
_json, _ok_text, _status = qbmock._json, qbmock._ok_text, qbmock._status  # noqa: SLF001
TIMEZONE = transfer.TIMEZONE

TV_NAME, MOVIE_NAME = submit.TV_NAME, submit.MOVIE_NAME
TV_HASH, MOVIE_HASH, OTHER_HASH = submit.TV_HASH, submit.MOVIE_HASH, submit.OTHER_HASH
TV_MAGNET = submit.TV_MAGNET
TAG1 = submit.TAG1

# 站点模拟服务提供的种子文件（路径 → 内容）；其余路径返回 404。
SERVED = {
    "/t/movie.torrent": base64.b64encode(submit.MOVIE_TORRENT).decode(),
    "/t/tv.torrent": base64.b64encode(submit.TV_TORRENT).decode(),
    "/t/login.torrent": base64.b64encode(b"<html>login</html>").decode(),
}

STORAGES = [{"type": "local", "name": "本地存储"}]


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
        {**base, "name": "只整理", "storage": "local", "download_path": "", "priority": 2, "media_type": "",
         "library_path": f"{R}/library2"},
    ]


DOWNLOADERS = [
    {"name": "qb", "type": "qbittorrent", "enabled": True, "default": True,
     "config": {"host": "http://127.0.0.1:<port>", "username": qbmock.USERNAME, "password": qbmock.PASSWORD},
     "path_mapping": [[f"{R}/downloads", "/downloads"]]},
]

RECOGNIZED: dict[str, dict[str, Any]] = {
    "100": {"type": "电影", "title": "测试电影", "year": "2026", "tmdb_id": 100, "media_source": "themoviedb",
            "media_id": "100", "original_title": "Test Movie", "category": "华语电影",
            "backdrop_path": "https://image.test/backdrop.jpg", "poster_path": "https://image.test/poster.jpg"},
    "200": {"type": "电视剧", "title": "测试剧集", "year": "2025", "tmdb_id": 200, "media_source": "themoviedb",
            "media_id": "200", "original_title": "Test Show", "category": "国产剧",
            "seasons": {"1": [1, 2, 3]}},
    "d300": {"type": "电视剧", "title": "豆瓣剧集", "year": "2024", "douban_id": "d300", "media_source": "douban",
             "media_id": "d300"},
}

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "viewer": {"id": 2, "name": "viewer", "is_superuser": False, "permissions": {"search": True}},
}

MOVIE_TORRENT_IN = {"site_name": "测试站", "title": "Movie.2026.1080p.WEB-DL", "description": "测试电影 1080p",
                    "enclosure": f"{SITE}/t/movie.torrent", "page_url": "https://pt.test/details.php?id=1",
                    "size": 1073741824, "seeders": 10, "peers": 2, "pubdate": "2026-12-01 10:00:00",
                    "uploadvolumefactor": 1, "downloadvolumefactor": 0, "labels": ["中字"], "category": "电影"}
TV_TORRENT_IN = {"site_name": "测试站", "title": TV_NAME, "description": "测试剧集 第一季",
                 "enclosure": f"{SITE}/t/tv.torrent", "page_url": "https://pt.test/details.php?id=2",
                 "size": 3221226496, "seeders": "3",
                 "downloadvolumefactor": 0.5, "category": "电视剧"}
MAGNET_TORRENT_IN = {"title": TV_NAME, "enclosure": TV_MAGNET, "category": "电视剧"}
TV_MEDIA_IN = {"type": "电视剧", "title": "测试剧集", "year": "2025", "media_source": "themoviedb",
               "media_id": "200", "tmdb_id": 200, "original_title": "Test Show", "category": "国产剧",
               "season": 1, "poster_path": "https://image.test/tv.jpg", "vote_average": 8.5}


def req(path: str, body: Any = None, *, user: str = "admin", raw: str | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": "POST", "path": path, "user": user}
    if body is not None:
        out["body"] = body
    if raw is not None:
        out["raw"] = raw
    return out


D = "/download/"
A = "/download/add"


def _tv_task(state: str, tags: str, v5: bool) -> dict[str, Any]:
    return qbmock._torrent(TV_HASH, TV_NAME, state, tags=tags, progress=0, amount_left=submit.GB,  # noqa: SLF001
                           completed=0, v5=v5, content_path=f"/downloads/tv/{TV_NAME}", save_path="/downloads/tv")


def _movie_task(tags: str, v5: bool, save_path: str = "/downloads/movies/华语电影") -> dict[str, Any]:
    return qbmock._torrent(MOVIE_HASH, MOVIE_NAME, "downloading", tags=tags, progress=0,  # noqa: SLF001
                           amount_left=submit.GB, completed=0, v5=v5,
                           content_path=f"{save_path}/{MOVIE_NAME}", save_path=save_path)


def _scenarios(v5: bool, v52: bool) -> list[dict[str, Any]]:  # noqa: PLR0915
    """一个画像上的全部场景；``scripted`` 是按路径排队的应答，排完后回到模拟服务的默认应答。"""
    paused = "stoppedDL" if v5 else "pausedDL"
    add = "/api/v2/torrents/add"
    info = "/api/v2/torrents/info"
    new_movie = _movie_task(f"MOVIEPILOT, {TAG1}", v5)
    new_tv = _tv_task("downloading", f"MOVIEPILOT, {TAG1}", v5)
    added_movie = submit._added(MOVIE_HASH, v52)  # noqa: SLF001
    added_tv = submit._added(TV_HASH, v52)  # noqa: SLF001
    failed = submit._failed_add(v52)  # noqa: SLF001
    tv_files = {TV_HASH: submit._tv_files(v5=v5)}  # noqa: SLF001
    movie_files = {MOVIE_HASH: submit._movie_files(v5=v5)}  # noqa: SLF001
    return [
        {"name": "validation", "profile": {"torrents": []}, "requests": [
            req(D, {}),
            req(D, {"media_in": [], "torrent_in": "x", "downloader": 1, "save_path": []}),
            req(A, {}),
            req(A, raw="{"),
            req(A, raw="[1]"),
            req(A, {"torrent_in": {"site": "x", "site_proxy": "maybe", "site_order": 1.5, "title": 5,
                                   "size": "abc", "seeders": "1.0", "peers": True, "labels": [1, "a"],
                                   "hit_and_run": 2, "uploadvolumefactor": [], "media_source": "bad source!",
                                   "media_id": 3}}),
            req(A, {"torrent_in": {"title": "x", "labels": "a"}, "media_source": 5, "media_id": 7,
                    "allow_unrecognized": None, "downloader": [], "save_path": 1}),
            req(A, {"torrent_in": {"title": "x", "media_source": "themoviedb"}}),
            req(A, {"torrent_in": {"title": "x", "media_source": "themoviedb", "media_id": " 0 "}}),
            req(A, {"torrent_in": {"title": "x", "media_source": None, "media_id": " "}}),
            req(A, {"torrent_in": {"title": "x", "source": "douban", "media_id": "1"}}),
            req(A, {"torrent_in": {"title": "x"}, "allow_unrecognized": "nope"}),
            req(D, {"media_in": {"type": "电影", "media_source": "tmdb"}, "torrent_in": {"title": "x"}}),
            req(D, {"media_in": {"type": "电影", "media_id": "1"}, "torrent_in": {"title": "x"}}),
        ]},
        {"name": "unrecognized", "profile": {"torrents": []}, "requests": [
            req(A, {"torrent_in": {"title": "Unknown.Title.2026.1080p"}}),
            req(A, {"torrent_in": {"title": "Unknown.Title.2026.1080p"}, "media_source": "themoviedb"}),
            req(A, {"torrent_in": {"title": "x"}, "media_id": "100"}),
            req(A, {"torrent_in": {"title": "x"}, "media_source": "TMDB", "media_id": " 999 "}),
            req(A, {"torrent_in": {"title": "x"}, "media_source": "themoviedb", "media_id": ""}),
            req(A, {"torrent_in": {"description": "only subtitle"}, "media_source": "douban", "media_id": "d300"},
                user="viewer"),
        ]},
        {"name": "movie_add", "profile": {"torrents": [new_movie], "files": movie_files,
                                          "scripted": {add: [added_movie]}},
         "requests": [req(A, {"torrent_in": MOVIE_TORRENT_IN, "media_source": "themoviedb", "media_id": "100"})]},
        {"name": "movie_add_viewer_downloader", "profile": {"torrents": [new_movie], "files": movie_files,
                                                            "scripted": {add: [added_movie]}},
         "requests": [req(A, {"torrent_in": {**MOVIE_TORRENT_IN, "site_downloader": "qb2"},
                              "media_source": "tmdb", "media_id": "100", "downloader": "qb"}, user="viewer")]},
        {"name": "tv_media_in", "profile": {"torrents": [new_tv], "files": tv_files, "scripted": {add: [added_tv]}},
         "requests": [req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN, "downloader": "qb"})]},
        {"name": "tv_save_path_alias", "profile": {"torrents": [new_tv], "files": tv_files,
                                                   "scripted": {add: [added_tv]}},
         "requests": [req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN, "save_path": "剧集下载"})]},
        {"name": "save_path_invalid", "profile": {"torrents": []}, "requests": [
            req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN, "save_path": "relative/path"}),
            req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN, "save_path": f"{R}/elsewhere"}),
            req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN, "save_path": "不存在的目录"}),
        ]},
        {"name": "no_download_dir", "profile": {"torrents": []}, "requests": [
            req(D, {"media_in": {"type": "未知", "title": "其他"}, "torrent_in": TV_TORRENT_IN}),
        ]},
        {"name": "magnet_add", "profile": {"torrents": [new_tv], "files": tv_files, "scripted": {add: [added_tv]}},
         "requests": [req(A, {"torrent_in": MAGNET_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"})]},
        {"name": "allow_unrecognized", "profile": {"torrents": [new_tv], "files": tv_files,
                                                   "scripted": {add: [added_tv]}},
         "requests": [req(A, {"torrent_in": {**TV_TORRENT_IN, "category": "剧集"}, "allow_unrecognized": True})]},
        {"name": "fetch_failed", "profile": {"torrents": []}, "requests": [
            req(A, {"torrent_in": {**MOVIE_TORRENT_IN, "enclosure": f"{SITE}/t/missing.torrent"},
                    "media_source": "themoviedb", "media_id": "100"}),
            req(A, {"torrent_in": {**MOVIE_TORRENT_IN, "enclosure": f"{SITE}/t/missing.torrent"},
                    "media_source": "themoviedb", "media_id": "100"}),
            req(A, {"torrent_in": {**MOVIE_TORRENT_IN, "enclosure": f"{SITE}/t/login.torrent"},
                    "media_source": "themoviedb", "media_id": "100"}),
            req(A, {"torrent_in": {**MOVIE_TORRENT_IN, "enclosure": None},
                    "media_source": "themoviedb", "media_id": "100"}),
        ]},
        {"name": "missing_downloader", "profile": {"torrents": []}, "requests": [
            req(A, {"torrent_in": MOVIE_TORRENT_IN, "media_source": "themoviedb", "media_id": "100",
                    "downloader": "missing"}),
        ]},
        {"name": "rejected", "profile": {"torrents": [qbmock._torrent(  # noqa: SLF001
            OTHER_HASH, "Other", "uploading", tags="MOVIEPILOT", v5=v5)], "scripted": {add: [failed, failed]}},
         "requests": [
            req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"}),
            req(D, {"media_in": TV_MEDIA_IN, "torrent_in": TV_TORRENT_IN}),
        ]},
        {"name": "existing_reused", "profile": {"torrents": [_tv_task("uploading", "MOVIEPILOT", v5)],
                                                "files": {TV_HASH: submit._tv_files(  # noqa: SLF001
                                                    progress=(1, 1, 1, 1), v5=v5)},
                                                "scripted": {add: [failed, failed]}},
         "requests": [
            req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"}),
            req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"}),
        ]},
        {"name": "existing_paused", "profile": {"torrents": [_tv_task(paused, "MOVIEPILOT", v5)],
                                                "files": tv_files, "scripted": {add: [failed]}},
         "requests": [req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"})]},
        {"name": "unconfirmed", "profile": {"torrents": [], "scripted": {add: [_ok_text("Ok.")]}},
         "requests": [req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"})]},
        {"name": "query_failed", "profile": {"torrents": [], "scripted": {add: [failed], info: [_status(409, "x")]}},
         "requests": [req(A, {"torrent_in": TV_TORRENT_IN, "media_source": "themoviedb", "media_id": "200"})]},
    ]


PROFILES = {
    "v4": (qbmock.PROFILE_V4, False, False),
    "v50": (qbmock.PROFILE_V50, True, False),
    "v52": (qbmock.PROFILE_V52, True, True),
}

TABLES = ("downloadhistory", "downloadfiles", "downloadfailure", "downloadpending", "outboxmessage")


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class FakeMediaChain:
    """识别替身：按来源与编号返回固定结果，按元数据识别为空，跨来源投影无结果；记录调用参数（不含元数据）。"""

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

    def convert_media_identity(self, *args: Any, **kwargs: Any) -> Any:  # noqa: D102, ARG002
        return None

    @staticmethod
    def supplement_tmdb_info(media: Any, _meta: Any) -> Any:  # noqa: D102
        return media


class _Events:
    """链式事件没有处理器；``DownloadAdded`` 的即时投递记录事件键。"""

    published: list[str] = []

    def send_event(self, etype: Any, data: Any = None, *args: Any, **kwargs: Any) -> Any:  # noqa: ARG002
        if getattr(etype, "value", etype) == "download.added" and isinstance(data, dict):
            _Events.published.append(str(data.get("idempotency_key")))
        return None

    async_send_event = send_event


class _Messages:
    """记录系统消息（``messagehelper.put``）。"""

    items: list[dict[str, Any]] = []

    def put(self, message: Any, role: str = "plugin", title: Any = None, note: Any = None,  # noqa: ARG002
            level: Any = None) -> None:
        _Messages.items.append({"kind": "system", "text": message, "title": title, "role": role, "level": level})


class _Sites:
    """站点表为空。"""

    def get(self, _site_id: Any) -> Any:  # noqa: D102
        return None

    def list(self) -> list[Any]:  # noqa: D102
        return []


def _fixed_clock() -> None:
    import datetime as dt  # noqa: PLC0415
    import time as real_time  # noqa: PLC0415
    import uuid  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(FIXED_NOW)
    stamp = fixed.timestamp()

    def localtime(seconds: float | None = None) -> Any:
        return real_time.localtime(stamp if seconds is None else seconds)

    fake_time = SimpleNamespace(time=lambda: stamp, localtime=localtime, strftime=real_time.strftime,
                                struct_time=real_time.struct_time, mktime=real_time.mktime,
                                monotonic=real_time.monotonic, sleep=real_time.sleep)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return fixed.astimezone(tz) if tz is not None else fixed.astimezone().replace(tzinfo=None)

    from app.application import outbox as outbox_module  # noqa: PLC0415
    from app.application.chain import events as events_module  # noqa: PLC0415
    from app.chain.download import failure as failure_module  # noqa: PLC0415
    from app.chain.download import history as history_module  # noqa: PLC0415
    from app.chain.download import pending as pending_module  # noqa: PLC0415
    from app.chain.download import processing as processing_module  # noqa: PLC0415
    from app.db.adapters import chain as chain_adapter  # noqa: PLC0415
    from app.db.models import downloadhistory as download_model  # noqa: PLC0415

    for module in (failure_module, history_module, pending_module, download_model):
        module.time = fake_time  # type: ignore[attr-defined]
    for module in (outbox_module, processing_module, chain_adapter):
        module.datetime = FixedDatetime  # type: ignore[attr-defined]
    events_module.uuid4 = lambda: uuid.UUID(OCCURRENCE)  # type: ignore[attr-defined]


def _start_site(paths: list[str]) -> tuple[Any, int]:
    """站点模拟服务：按路径返回种子内容，其余 404；记录请求路径。"""
    import threading  # noqa: PLC0415
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer  # noqa: PLC0415

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_args: Any) -> None:  # noqa: D102
            pass

        def _handle(self) -> None:
            paths.append(f"{self.command} {self.path}")
            body = SERVED.get(self.path.split("?", 1)[0])
            if body is None:
                out, status, ctype = b"Not Found", 404, "text/plain"
            else:
                out, status, ctype = base64.b64decode(body), 200, "application/x-bittorrent"
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(out)

        do_GET = do_POST = do_HEAD = _handle

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def _tables(engine: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with engine.connect() as conn:
        for table in TABLES:
            raw = conn.execute(text(
                f"SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM {table} t")).scalar_one()
            out[table] = json.loads(raw)
    return out


def _reset(engine: Any) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in TABLES:
            conn.execute(text(f"DELETE FROM {table}"))
            conn.execute(text(f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"))


def _normalize(value: Any, root: str, port: int, closed: int, site_port: int) -> Any:
    if isinstance(value, dict):
        return {key: _normalize(item, root, port, closed, site_port) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_normalize(item, root, port, closed, site_port) for item in value]
    if isinstance(value, str):
        value = value.replace(f"127.0.0.1:{site_port}", "127.0.0.1:<site_port>")
        return qbmock._normalize(value.replace(root, R), port, closed)  # noqa: SLF001
    return value


def _denormalize(value: Any, root: str, site_port: int) -> Any:
    if isinstance(value, dict):
        return {key: _denormalize(item, root, site_port) for key, item in value.items()}
    if isinstance(value, list):
        return [_denormalize(item, root, site_port) for item in value]
    if isinstance(value, str):
        return value.replace(R, root).replace("<site_port>", str(site_port))
    return value


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    root = tempfile.mkdtemp(prefix="mp56a-")
    site_paths: list[str] = []
    site, site_port = _start_site(site_paths)
    try:
        system_config: dict[str, Any] = {"Storages": STORAGES,
                                         "Directories": _denormalize(_directories(), root, site_port)}
        transfer._bootstrap(payload["python_repo"], system_config)  # noqa: SLF001
        _fixed_clock()
        from app.application.configuration import RuntimeSettingsService, configure_runtime_settings  # noqa: PLC0415
        from app.application.site.protocol import configure_site_protocol_port  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415

        configure_runtime_settings(RuntimeSettingsService(settings))
        # 站点协议端口：同生产组合根分发到索引器模块的协议解释（不物化模块实例）。
        from app.modules.indexer import IndexerModule  # noqa: PLC0415

        configure_site_protocol_port(SimpleNamespace(**{  # type: ignore[arg-type]
            name: getattr(IndexerModule, name) for name in (
                "get_site_domain", "torrent_resource_identity", "is_expiring_download_url",
                "is_torrent_download_confirmation", "parse_torrent_download_confirmation")}))
        # 站点表为空：流控按域名隔离且没有额度限制。
        from app.application.site.query import configure_site_query_service  # noqa: PLC0415

        configure_site_query_service(SimpleNamespace(  # type: ignore[arg-type]
            get_sync=lambda _site_id: None, get_by_domain_sync=lambda _domain: None))
        # 种子下载 HTTP 端口同生产组合根（RequestUtils）。
        from app.application.torrent.download import configure_torrent_port  # noqa: PLC0415
        from app.startup.composition.site import _TorrentHttpAdapter  # noqa: PLC0415

        configure_torrent_port(_TorrentHttpAdapter())
        from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
        from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
        from fastapi.testclient import TestClient  # noqa: PLC0415
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        import app.chain.download.submission as submission_module  # noqa: PLC0415
        import app.foundation.text as text_tools  # noqa: PLC0415
        from app import factory as app_factory  # noqa: PLC0415
        from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
        from app.api.endpoints import download as endpoint  # noqa: PLC0415
        from app.api.response import ResponseAPIRoute  # noqa: PLC0415
        from app.chain.download import DownloadChain  # noqa: PLC0415
        from app.db.adapters.chain import TransactionalChainDurableEventWriter  # noqa: PLC0415
        from app.db.adapters.download import (  # noqa: PLC0415
            TransactionalDownloadFailureRepository,
            TransactionalDownloadPendingRepository,
        )
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
        from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", f"postgresql+{tasks._driver()}://", 1))  # noqa: SLF001
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        state: dict[str, Any] = {}
        messages: list[dict[str, Any]] = []

        def new_chain() -> Any:
            chain = object.__new__(DownloadChain)
            chain.download_history_repository = TransactionalDownloadHistoryRepository(
                sync_session=factory, async_session=None)
            chain.download_failure_repository = TransactionalDownloadFailureRepository(factory, None)
            chain.download_pending_repository = TransactionalDownloadPendingRepository(factory)
            chain.durable_event_writer = TransactionalChainDurableEventWriter(factory)
            chain.site_repository = _Sites()
            chain._module_dispatcher = transfer.LocalModuleDispatcher(state["module"])  # noqa: SLF001
            chain.modulemanager = SimpleNamespace(get_running_module=lambda _name: state["module"])
            chain.eventmanager = _Events()
            chain.messagehelper = _Messages()
            chain.post_message = lambda message, **_kwargs: messages.append(
                {"kind": "message", **message.model_dump(mode="json")})
            return chain

        endpoint.DownloadChain = new_chain  # type: ignore[attr-defined]
        endpoint.MediaChain = FakeMediaChain  # type: ignore[attr-defined]
        submission_module.MediaChain = FakeMediaChain  # type: ignore[attr-defined]
        submission_module.eventmanager = _Events()  # type: ignore[attr-defined]

        def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
            data = PRINCIPALS[request.headers["x-contract-user"]]
            return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

        principal.__annotations__ = {"request": Request}

        app = FastAPI()
        app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
        app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
        app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
        app.router.route_class = ResponseAPIRoute
        app.include_router(endpoint.router, prefix="/api/v1/download")
        app.dependency_overrides[auth_deps.get_current_active_user] = principal
        app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
        client = TestClient(app, raise_server_exceptions=False)
        temp_path = Path(settings.TEMP_PATH)
        original_random = text_tools.random_string

        profiles = []
        for profile_name, (base_profile, v5, v52) in PROFILES.items():
            scenarios = []
            for scenario in _scenarios(v5, v52):
                profile = {**base_profile, **scenario["profile"]}
                recorder = qbmock._Recorder()  # noqa: SLF001
                sleeps: list[float] = []
                qbmock._patch_sleep(sleeps)  # noqa: SLF001
                server, port = qbmock._start_mock(profile, recorder)  # noqa: SLF001
                closed = qbmock._closed_port()  # noqa: SLF001
                tags: list[str] = []

                def _random(length: int = 16, _tags: list[str] = tags) -> str:
                    tag = f"MPTAG{len(_tags) + 1:05d}"[:length]
                    _tags.append(tag)
                    return tag

                text_tools.random_string = _random
                try:
                    shutil.rmtree(temp_path, ignore_errors=True)
                    downloaders = qbmock._substitute(_denormalize(DOWNLOADERS, root, site_port), port, closed)  # noqa: SLF001
                    system_config["Downloaders"] = downloaders
                    configure_service_config_reader(lambda _key, _configs=downloaders: _configs)
                    module = QbittorrentModule()
                    module.init_module()
                    state["module"] = module
                    _reset(engine)
                    _Events.published = []
                    site_paths.clear()
                    exchanges = []
                    for index, spec in enumerate(scenario["requests"]):
                        recorder.step = index
                        FakeMediaChain.calls = []
                        messages.clear()
                        _Messages.items = []
                        request = _denormalize(spec, root, site_port)
                        kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
                        if "raw" in request:
                            kwargs["content"] = request["raw"].encode()
                        else:
                            kwargs["content"] = json.dumps(request.get("body"), ensure_ascii=False).encode()
                        kwargs["headers"]["content-type"] = "application/json"
                        response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                        exchanges.append(_normalize({
                            "request": spec,
                            "response": {"status": response.status_code, "json": response.json()},
                            "recognize_calls": FakeMediaChain.calls,
                            "messages": [*_Messages.items, *messages],
                        }, root, port, closed, site_port))
                        recorder.step = -2
                    module.stop()
                    scenarios.append(_normalize({
                        "name": scenario["name"], "exchanges": exchanges, "tables": _tables(engine),
                        "published": list(_Events.published), "site_requests": list(site_paths),
                        "qbittorrent": recorder.exchanges, "sleeps": sleeps, "tags": tags,
                    }, root, port, closed, site_port))
                finally:
                    text_tools.random_string = original_random
                    server.shutdown()
                    server.server_close()
            profiles.append({"name": profile_name,
                             "profile": {k: v for k, v in base_profile.items()
                                         if k in ("app_version", "api_version", "cookie_name")},
                             "scenarios": scenarios})
        engine.dispose()
        return {"principals": PRINCIPALS, "downloaders": DOWNLOADERS, "served": SERVED,
                "system_config": {"Storages": STORAGES, "Directories": _directories()},
                "recognized": RECOGNIZED, "fixed_now": FIXED_NOW, "timezone": TIMEZONE,
                "occurrence": OCCURRENCE, "torrent_tag": settings.TORRENT_TAG,
                "profiles": profiles}
    finally:
        site.shutdown()
        site.server_close()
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
    parser.add_argument("--pg-prefix", default="t56")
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

    api = tasks._with_database(args.pg_url, args.pg_prefix, run)  # noqa: SLF001
    exchanges = sum(len(s["exchanges"]) for p in api["profiles"] for s in p["scenarios"])
    requests = sum(len(s["qbittorrent"]) for p in api["profiles"] for s in p["scenarios"])
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "profiles": len(api["profiles"]), "exchanges": exchanges,
        "qbittorrent_requests": requests,
        "normalization": {"root": R, "port": "模拟服务端口写成 <port>", "site_port": "站点模拟服务端口写成 <site_port>",
                          "request_headers": list(qbmock.RECORDED_REQUEST_HEADERS),
                          "credentials": {"username": qbmock.USERNAME, "password": qbmock.PASSWORD}}})
    transfer._write(output / "api.json", {"meta": meta, **api})  # noqa: SLF001
    print(f"{len(api['profiles'])} 个画像共 {exchanges} 次接口请求（模拟服务收到 {requests} 次请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
