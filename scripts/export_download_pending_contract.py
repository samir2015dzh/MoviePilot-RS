#!/usr/bin/env python3
"""
从 Python 版导出待确认下载核对契约（工单 #57：待确认核对）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_pending_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_pending \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t57

输出 ``reconcile.json``：直接调用真实 ``DownloadChain`` 的 ``list_pending_downloads``、
``clear_pending_downloads_for_media`` 与 ``reconcile_pending_downloads``（待确认、下载历史与可恢复的
``download.added`` Outbox 写进一次性 PostgreSQL 库），向真实的 ``QbittorrentModule``（连
``scripts/export_qbittorrent_contract.py`` 的脚本化 WebUI 模拟服务）核对。按 4.x、5.0 与 5.2 三个画像各跑一遍
全部场景；每组场景重新启动模拟服务、清空相关表、按 ``seed`` 插入待确认与下载历史行（插入语句由
``json_populate_record`` 按列名展开，Rust 回放用同一语句）并重新装配模块。

固定部分：当前时间 ``FIXED_NOW``（时区 ``TIMEZONE``），下载事实标识 ``OCCURRENCE``；``DownloadAdded`` 的即时
投递只记录载荷的事件键。``concurrent`` 场景在两个线程里同时核对，只记录两次结果中各自转正的条数（排序后）。

记录每次调用的结果（核对结果的已确认、仍待确认与已释放记录键，已确认记录的上下文 ``to_dict()``；查询结果的
记录键；清理数量），每组场景结束时的 ``downloadhistory``、``downloadfiles``、``downloadfailure``、
``downloadpending`` 与 ``outboxmessage`` 表，模拟服务收到的全部请求与应答（``step`` 为调用序号）与
``time.sleep`` 的等待秒数。临时根目录写为 ``<root>``，模拟服务端口写为 ``<port>``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_download_pending_contract.py"
SCRIPTS = Path(__file__).resolve().parent
R = "<root>"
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
added = _load("export_download_add_contract")
_json, _status = qbmock._json, qbmock._status  # noqa: SLF001
TIMEZONE = transfer.TIMEZONE

TV_NAME, MOVIE_NAME = submit.TV_NAME, submit.MOVIE_NAME
TV_HASH, MOVIE_HASH = submit.TV_HASH, submit.MOVIE_HASH
GB = submit.GB

STORAGES = [{"type": "local", "name": "本地存储"}]
DOWNLOADERS = added.DOWNLOADERS

TV_TARGET = "电视剧:tmdb:200"
MOVIE_TARGET = "电影:tmdb:100"
DOUBAN_TARGET = "电视剧:douban:d300"
SUBMITTED = "2026-12-10 16:00:00"
EXPIRES = "2026-12-10 18:00:00"
EXPIRED = "2026-12-10 15:30:00"

TV_PAYLOAD: dict[str, Any] = {
    "channel": None, "confirmed_full_coverage": False, "custom_words": None,
    "download_dir": f"{R}/downloads/tv", "download_episodes": None, "downloader_scope": "",
    "episode_selection": None, "episodes": None,
    "file_list": [f"{name}" for name in submit.TV_FILES], "folder_name": TV_NAME,
    "media": {"backdrop_path": "https://image.test/backdrop.jpg", "category": "国产剧", "episode_group": None,
              "media_id": "200", "media_source": "themoviedb", "poster_path": "https://image.test/tv.jpg",
              "title": "测试剧集", "type": "电视剧", "year": "2025"},
    "meta": {"episode": "", "episode_list": [], "org_string": TV_NAME, "season": "S01", "season_list": [1]},
    "origin_media": None, "seasons": [1], "selected_episodes": [], "subscription_download": None,
    "torrent": {"description": "测试剧集 第一季", "pri_order": 0, "site": None, "site_name": "测试站",
                "size": 3221226496.0, "title": TV_NAME},
    "user_specified": True, "userid": None, "username": "admin",
}

MOVIE_PAYLOAD: dict[str, Any] = {
    "channel": "Telegram", "confirmed_full_coverage": True, "custom_words": "Movie => 电影",
    "download_dir": f"{R}/downloads/movies/华语电影/", "download_episodes": None, "downloader_scope": "qb",
    "episode_selection": None, "episodes": None, "file_list": [MOVIE_NAME], "folder_name": "",
    "media": {"backdrop_path": "", "category": "华语电影", "episode_group": None, "media_id": "100",
              "media_source": "themoviedb", "poster_path": "https://image.test/poster.jpg",
              "title": "测试电影", "type": "电影", "year": "2026"},
    "meta": {"episode": "", "episode_list": [], "org_string": "Movie.2026.1080p.WEB-DL", "season": "",
             "season_list": []},
    "origin_media": {"media_source": "douban", "media_id": "d100"}, "seasons": [], "selected_episodes": [],
    "subscription_download": {"submission_type": "initial", "subscribe_id": 7},
    "torrent": {"description": "测试电影 1080p", "pri_order": 3, "site": 2, "site_name": "测试站",
                "size": 1073741824, "title": "Movie.2026.1080p.WEB-DL"},
    "user_specified": False, "userid": 10001, "username": "viewer",
}


def _pending(key: str, *, target: str = TV_TARGET, payload: dict[str, Any] | None = None,
             **columns: Any) -> dict[str, Any]:
    """一行待确认记录（列名同 ``downloadpending``，``id`` 由序列分配）。"""
    base_payload = TV_PAYLOAD if target != MOVIE_TARGET else MOVIE_PAYLOAD
    tv = target != MOVIE_TARGET
    row: dict[str, Any] = {
        "pending_key": key, "target_key": target, "type": "电视剧" if tv else "电影",
        "title": "测试剧集" if tv else "测试电影", "year": "2025" if tv else "2026",
        "media_source": "themoviedb", "media_id": "200" if tv else "100", "season": 1 if tv else None,
        "episodes": None, "downloader": "qb", "hashes": [TV_HASH if tv else MOVIE_HASH],
        "torrent_name": TV_NAME if tv else "Movie.2026.1080p.WEB-DL", "source": "Manual",
        "subscription_id": None, "payload": payload if payload is not None else base_payload,
        "submitted_at": SUBMITTED, "last_checked_at": None, "expires_at": EXPIRES,
    }
    row.update(columns)
    return row


def _history(hash_: str, date: str, *, downloader: str = "qb", note: Any = None) -> dict[str, Any]:
    """一行下载历史（列名同 ``downloadhistory``）。"""
    return {"path": f"{R}/downloads/tv/{TV_NAME}", "type": "电视剧", "title": "测试剧集", "year": "2025",
            "media_source": "themoviedb", "media_id": "200", "seasons": "S01", "episodes": "",
            "downloader": downloader, "download_hash": hash_, "torrent_name": TV_NAME, "date": date,
            "note": note}


def reconcile(**kwargs: Any) -> dict[str, Any]:
    return {"op": "reconcile", **kwargs}


def listing(**kwargs: Any) -> dict[str, Any]:
    return {"op": "list", **kwargs}


def clear(media: Any) -> dict[str, Any]:
    return {"op": "clear", "media": media}


TV_MEDIA = {"type": "电视剧", "title": "测试剧集", "media_source": "themoviedb", "media_id": "200"}


def _tv_task(state: str, v5: bool) -> dict[str, Any]:
    return qbmock._torrent(TV_HASH, TV_NAME, state, tags="MOVIEPILOT", progress=0, amount_left=GB,  # noqa: SLF001
                           completed=0, v5=v5, content_path=f"/downloads/tv/{TV_NAME}", save_path="/downloads/tv")


def _movie_task(v5: bool) -> dict[str, Any]:
    save = "/downloads/movies/华语电影"
    return qbmock._torrent(MOVIE_HASH, MOVIE_NAME, "downloading", tags="MOVIEPILOT", progress=0,  # noqa: SLF001
                           amount_left=GB, completed=0, v5=v5, content_path=f"{save}/{MOVIE_NAME}", save_path=save)


def _scenarios(v5: bool) -> list[dict[str, Any]]:
    """一个画像上的全部场景；``scripted`` 是按路径排队的应答，排完后回到模拟服务的默认应答。"""
    paused = "stoppedDL" if v5 else "pausedDL"
    info = "/api/v2/torrents/info"
    tv_files = {TV_HASH: submit._tv_files(v5=v5)}  # noqa: SLF001
    movie_files = {MOVIE_HASH: submit._movie_files(v5=v5)}  # noqa: SLF001
    episodes_payload = {**TV_PAYLOAD, "episodes": [1, 2], "download_episodes": "E01-E02",
                        "episode_selection": {"season": 1, "source_season": 1, "episode_map": []},
                        "selected_episodes": [1, 2], "custom_words": "", "user_specified": False,
                        "channel": "微信", "userid": "u1", "downloader_scope": "qb"}
    return [
        {"name": "empty", "profile": {"torrents": []}, "seed": {}, "calls": [reconcile(), listing()]},
        {"name": "whole_confirmed", "profile": {"torrents": [_tv_task("downloading", v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-tv")]},
         "calls": [listing(), reconcile(), listing(), reconcile()]},
        {"name": "default_downloader", "profile": {"torrents": [_tv_task("downloading", v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-tv", downloader="")]},
         "calls": [reconcile(target_keys=[TV_TARGET])]},
        {"name": "movie_confirmed", "profile": {"torrents": [_movie_task(v5)], "files": movie_files},
         "seed": {"pending": [_pending("p-movie", target=MOVIE_TARGET, source='Subscribe|{"id": 7}',
                                       subscription_id=7)]},
         "calls": [reconcile(subscription_id=7)]},
        {"name": "episodes_selected", "profile": {"torrents": [_tv_task(paused, v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-ep", episodes=[1, 2], payload=episodes_payload)]},
         "calls": [reconcile()]},
        {"name": "episodes_rejected", "profile": {"torrents": [_tv_task(paused, v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-ep5", episodes=[5], payload={**episodes_payload, "episodes": [5],
                                                                        "selected_episodes": [5]})]},
         "calls": [reconcile(), listing()]},
        {"name": "not_found_in_window", "profile": {"torrents": []},
         "seed": {"pending": [_pending("p-tv"), _pending("p-tv-2", hashes=[TV_HASH.upper()])]},
         "calls": [reconcile(), reconcile(target_keys=[TV_TARGET]), listing()]},
        {"name": "not_found_expired", "profile": {"torrents": []},
         "seed": {"pending": [_pending("p-old", expires_at=EXPIRED), _pending("p-edge", expires_at="2026-12-10 16:00:00"),
                              _pending("p-new")]},
         "calls": [reconcile(), listing()]},
        {"name": "query_error", "profile": {"torrents": [], "scripted": {info: [_status(500, "x")] * 4}},
         "seed": {"pending": [_pending("p-old", expires_at=EXPIRED)]},
         "calls": [reconcile(), listing()]},
        {"name": "missing_downloader", "profile": {"torrents": [_tv_task("downloading", v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-missing", downloader="qb2", expires_at=EXPIRED)]},
         "calls": [reconcile(), listing()]},
        {"name": "settled_history", "profile": {"torrents": [_movie_task(v5)], "files": movie_files},
         "seed": {"pending": [_pending("p-tv"),
                              _pending("p-movie", target=MOVIE_TARGET)],
                  "history": [_history(TV_HASH.upper(), "2026-12-10 16:30:00"),
                              {**_history(MOVIE_HASH, "2026-12-10 15:00:00"),
                               "note": {"source": "Manual", "confirmed_selection": {"qb": [0]}}},
                              _history(MOVIE_HASH, "2026-12-10 17:00:00", downloader="qb2")]},
         "calls": [reconcile()]},
        {"name": "no_hashes", "profile": {"torrents": []},
         "seed": {"pending": [_pending("p-magnet", hashes=[]),
                              _pending("p-magnet-old", hashes=[], expires_at=EXPIRED)]},
         "calls": [reconcile(), listing()]},
        {"name": "filters", "profile": {"torrents": []},
         "seed": {"pending": [_pending("p-sub", source='Subscribe|{"id": 7}', subscription_id=7),
                              _pending("p-movie", target=MOVIE_TARGET),
                              _pending("p-douban", target=DOUBAN_TARGET, media_source="douban", media_id="d300",
                                       hashes=[])]},
         "calls": [listing(), listing(target_keys=[MOVIE_TARGET, DOUBAN_TARGET]), listing(subscription_id=7),
                   listing(target_keys=[]), listing(subscription_id=8),
                   reconcile(subscription_id=7), reconcile(target_keys=[]),
                   clear(TV_MEDIA), clear(None), clear({"type": "电影", "title": "无身份"}),
                   clear({"type": "电视剧", "title": "豆瓣剧集", "media_source": "douban", "media_id": "d300"}),
                   listing()]},
        {"name": "concurrent", "profile": {"torrents": [_tv_task("downloading", v5)], "files": tv_files},
         "seed": {"pending": [_pending("p-tv")]},
         "calls": [{"op": "concurrent"}, listing()]},
    ]


PROFILES = {
    "v4": (qbmock.PROFILE_V4, False),
    "v50": (qbmock.PROFILE_V50, True),
    "v52": (qbmock.PROFILE_V52, True),
}

TABLES = ("downloadhistory", "downloadfiles", "downloadfailure", "downloadpending", "outboxmessage")


def _seed(engine: Any, seed: dict[str, Any], root: str) -> None:
    """按列名插入种子行（``json_populate_record``）。"""
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table, rows in (("downloadpending", seed.get("pending", [])),
                            ("downloadhistory", seed.get("history", []))):
            for row in rows:
                row = added._denormalize(row, root, 0)  # noqa: SLF001
                columns = ", ".join(row)
                conn.execute(text(
                    f"INSERT INTO {table} ({columns}) SELECT {columns} "  # noqa: S608
                    f"FROM json_populate_record(NULL::{table}, CAST(:row AS json))"),
                    {"row": json.dumps(row, ensure_ascii=False)})


def child_reconcile(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    root = tempfile.mkdtemp(prefix="mp57-")
    try:
        system_config: dict[str, Any] = {"Storages": STORAGES, "Directories": []}
        transfer._bootstrap(payload["python_repo"], system_config)  # noqa: SLF001
        added._fixed_clock()  # noqa: SLF001
        from app.application.configuration import RuntimeSettingsService, configure_runtime_settings  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415

        configure_runtime_settings(RuntimeSettingsService(settings))
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app.chain.download import DownloadChain  # noqa: PLC0415
        from app.db.adapters.chain import TransactionalChainDurableEventWriter  # noqa: PLC0415
        from app.db.adapters.download import (  # noqa: PLC0415
            TransactionalDownloadFailureRepository,
            TransactionalDownloadPendingRepository,
        )
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.domain.context import MediaInfo  # noqa: PLC0415
        from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
        from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415
        from app.schemas.types import MediaType  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", f"postgresql+{tasks._driver()}://", 1))  # noqa: SLF001
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        state: dict[str, Any] = {}

        def new_chain() -> Any:
            chain = object.__new__(DownloadChain)
            chain.download_history_repository = TransactionalDownloadHistoryRepository(
                sync_session=factory, async_session=None)
            chain.download_failure_repository = TransactionalDownloadFailureRepository(factory, None)
            chain.download_pending_repository = TransactionalDownloadPendingRepository(factory)
            chain.durable_event_writer = TransactionalChainDurableEventWriter(factory)
            chain.site_repository = added._Sites()  # noqa: SLF001
            chain._module_dispatcher = transfer.LocalModuleDispatcher(state["module"])  # noqa: SLF001
            chain.modulemanager = SimpleNamespace(get_running_module=lambda _name: state["module"])
            chain.eventmanager = added._Events()  # noqa: SLF001
            chain.messagehelper = added._Messages()  # noqa: SLF001
            chain.post_message = lambda message, **_kwargs: None
            return chain

        def media_of(spec: Any) -> Any:
            if spec is None:
                return None
            fields = {key: value for key, value in spec.items() if key != "type"}
            return MediaInfo(type=MediaType(spec["type"]), **fields)

        def summary(result: Any) -> dict[str, Any]:
            return {
                "confirmed": [{"pending_key": item.record.pending_key, "downloader": item.downloader,
                               "download_hash": item.download_hash, "context": item.context.to_dict()}
                              for item in result.confirmed],
                "still_pending": [item.pending_key for item in result.still_pending],
                "released": [item.pending_key for item in result.released],
            }

        def invoke(call: dict[str, Any]) -> Any:
            op = call["op"]
            if op == "reconcile":
                return summary(new_chain().reconcile_pending_downloads(
                    target_keys=call.get("target_keys"), subscription_id=call.get("subscription_id")))
            if op == "list":
                return [item.pending_key for item in new_chain().list_pending_downloads(
                    target_keys=call.get("target_keys"), subscription_id=call.get("subscription_id"))]
            if op == "clear":
                return new_chain().clear_pending_downloads_for_media(media_of(call["media"]))
            if op == "concurrent":
                counts: list[int] = []
                barrier = threading.Barrier(2)

                def worker() -> None:
                    barrier.wait()
                    counts.append(len(new_chain().reconcile_pending_downloads().confirmed))

                threads = [threading.Thread(target=worker) for _ in range(2)]
                for thread in threads:
                    thread.start()
                for thread in threads:
                    thread.join()
                return sorted(counts)
            raise ValueError(op)

        profiles = []
        for profile_name, (base_profile, v5) in PROFILES.items():
            scenarios = []
            for scenario in _scenarios(v5):
                profile = {**base_profile, **scenario["profile"]}
                recorder = qbmock._Recorder()  # noqa: SLF001
                sleeps: list[float] = []
                qbmock._patch_sleep(sleeps)  # noqa: SLF001
                server, port = qbmock._start_mock(profile, recorder)  # noqa: SLF001
                closed = qbmock._closed_port()  # noqa: SLF001
                try:
                    downloaders = qbmock._substitute(added._denormalize(DOWNLOADERS, root, 0), port, closed)  # noqa: SLF001
                    system_config["Downloaders"] = downloaders
                    configure_service_config_reader(lambda _key, _configs=downloaders: _configs)
                    module = QbittorrentModule()
                    module.init_module()
                    state["module"] = module
                    added._reset(engine)  # noqa: SLF001
                    _seed(engine, scenario["seed"], root)
                    added._Events.published = []  # noqa: SLF001
                    results = []
                    for index, call in enumerate(scenario["calls"]):
                        recorder.step = index
                        results.append({"call": call, "result": invoke(call)})
                        recorder.step = -2
                    module.stop()
                    scenarios.append(added._normalize({  # noqa: SLF001
                        "name": scenario["name"], "seed": scenario["seed"], "results": results,
                        "tables": added._tables(engine),  # noqa: SLF001
                        "published": list(added._Events.published),  # noqa: SLF001
                        "qbittorrent": recorder.exchanges, "sleeps": sleeps,
                    }, root, port, closed, 0))
                finally:
                    server.shutdown()
                    server.server_close()
            profiles.append({"name": profile_name,
                             "profile": {k: v for k, v in base_profile.items()
                                         if k in ("app_version", "api_version", "cookie_name")},
                             "scenarios": scenarios})
        engine.dispose()
        return {"downloaders": DOWNLOADERS, "system_config": {"Storages": STORAGES, "Directories": []},
                "fixed_now": FIXED_NOW, "timezone": TIMEZONE, "occurrence": OCCURRENCE,
                "torrent_tag": settings.TORRENT_TAG, "profiles": profiles}
    finally:
        shutil.rmtree(root)


CHILDREN = {"reconcile": child_reconcile}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t57")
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
        return transfer._run_child("reconcile", python_repo, {"db_url": url}, env)  # noqa: SLF001

    data = tasks._with_database(args.pg_url, args.pg_prefix, run)  # noqa: SLF001
    calls = sum(len(s["results"]) for p in data["profiles"] for s in p["scenarios"])
    requests = sum(len(s["qbittorrent"]) for p in data["profiles"] for s in p["scenarios"])
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "profiles": len(data["profiles"]), "calls": calls,
        "qbittorrent_requests": requests,
        "normalization": {"root": R, "port": "模拟服务端口写成 <port>",
                          "request_headers": list(qbmock.RECORDED_REQUEST_HEADERS),
                          "credentials": {"username": qbmock.USERNAME, "password": qbmock.PASSWORD}}})
    transfer._write(output / "reconcile.json", {"meta": meta, **data})  # noqa: SLF001
    print(f"{len(data['profiles'])} 个画像共 {calls} 次调用（模拟服务收到 {requests} 次请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
