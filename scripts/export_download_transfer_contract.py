#!/usr/bin/env python3
"""
从 Python 版导出下载器整理联动契约（工单 #59：下载器整理联动与定时整理）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_transfer_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_transfer \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t59

输出 ``transfer.json``：直接调用真实 ``TransferChain`` 与 ``DownloadChain`` 的方法，向真实的 ``QbittorrentModule``
（连 ``scripts/export_qbittorrent_contract.py`` 的脚本化 WebUI 模拟服务）读写任务，按 4.x、5.0 与 5.2 三个画像各跑一遍
全部场景。每组场景重新启动模拟服务、重建临时目录树（``tree``）、清空并按 ``seed`` 插入下载与整理历史、按 ``jobs``
登记作业视图任务、按 ``scan_sizes`` 预置“交给整理时的选中大小”，再依次执行 ``steps``：

- ``process``：``TransferChain.process(progress_callback)``（定时任务 ``transfer`` 与 ``GET /transfer/now``）。交给整理的
  ``_transfer_downloader_task`` 换成记录器，记录源文件项、媒体信息（``to_dict()``）、媒体类型、下载器、哈希与未下载完成
  的文件；待确认核对钩子换成记录器；识别换成按编号查表的替身（同 #56 契约）。
- ``settle``：结算之后的下载器联动（``__default_callback`` 在作业视图更新之后的部分）：先
  ``__mark_torrent_completed_if_done``，整理方式为 ``move`` 且 ``_can_cleanup_transfer`` 时再
  ``_cleanup_successful_transfer``；``history_id`` 为本次结算的整理记录。
- ``deleted``：``DownloadChain._download_file_deleted``（``DownloadFileDeleted`` 事件）。

固定部分：系统配置 ``Directories``（``directories`` 选 ``monitor``/``plain``）、``TransferExcludeWords``、
``MountedLocalDiskDeleteEmptyDirs``（``mounted`` 场景字段，缺省不设置）。``_cleanup_successful_transfer`` 读作业视图任务的
``username`` 与 ``target_directory``，而 ``TransferJobTask`` 没有这两个属性（生产环境在下载器清理失败通知与关闭挂载盘
清理时抛 ``AttributeError``），导出时给作业视图任务补上（见 ``_supplement_job_task``）；挂载盘判断换成记录器，按场景 ``network_fs``
回答。记录每步的返回值、进度回调、交给整理的请求、待确认核对调用、手动处理通知（``post_message``）、发出的事件，
每组场景结束时的扫描大小记录、``transferhistory`` 表、目录树、模拟服务收到的全部请求与应答。临时根目录写为
``<root>``，模拟服务端口写为 ``<port>``。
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
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_download_transfer_contract.py"
SCRIPTS = Path(__file__).resolve().parent
R = "<root>"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


qbmock = _load("export_qbittorrent_contract")
transfer = _load("export_transfer_api_contract")
tasks = _load("export_download_tasks_contract")
added = _load("export_download_add_contract")
TIMEZONE = transfer.TIMEZONE

STORAGES = [{"type": "local", "name": "本地存储"}]
DOWNLOADERS = added.DOWNLOADERS
RECOGNIZED = added.RECOGNIZED
EXCLUDE_WORDS = ["sample"]

H_SHOW = "1111111111111111111111111111111111111111"
H_MOVIE = "2222222222222222222222222222222222222222"
H_DONE = "3333333333333333333333333333333333333333"
H_OUT = "4444444444444444444444444444444444444444"
H_MISSING = "5555555555555555555555555555555555555555"
H_QUEUED = "6666666666666666666666666666666666666666"
H_PACK = "7777777777777777777777777777777777777777"
GB = 1073741824


def _directories(kind: str) -> list[dict[str, Any]]:
    """下载目录：``monitor`` 为下载器监控，``plain`` 为不监控。"""
    return [{
        "name": "下载", "priority": 0, "storage": "local", "download_path": f"{R}/downloads",
        "monitor_type": "downloader" if kind == "monitor" else None, "transfer_type": "move",
        "library_storage": "local", "library_path": f"{R}/library", "media_type": "", "media_category": "",
        "download_type_folder": False, "download_category_folder": False, "renaming": True, "scraping": False,
        "notify": True, "overwrite_mode": "never", "library_type_folder": False, "library_category_folder": False,
    }]


def _t(hash_: str, name: str, **extra: Any) -> dict[str, Any]:
    """已完成的任务（``/downloads`` 下，带系统标签）。"""
    return qbmock._torrent(hash_, name, "stalledUP", content_path=extra.pop("content_path", f"/downloads/{name}"),  # noqa: SLF001
                           **extra)


def _f(name: str, *, progress: float = 1, priority: int = 1, size: int = GB, index: int = 0) -> dict[str, Any]:
    """任务里的一个文件。"""
    return {"availability": 1, "index": index, "is_seed": progress >= 1, "name": name, "piece_range": [0, 63],
            "priority": priority, "progress": progress, "size": size}


def _history(hash_: str, media_id: str, *, path: str, mtype: str = "电视剧", **extra: Any) -> dict[str, Any]:
    """一行下载历史（列名同 ``downloadhistory``）。"""
    row = {"path": path, "type": mtype, "title": "测试剧集" if mtype == "电视剧" else "测试电影", "year": "2025",
           "media_source": "themoviedb", "media_id": media_id, "seasons": "S01" if mtype == "电视剧" else "",
           "episodes": "", "downloader": "qb", "download_hash": hash_, "torrent_name": Path(path).name,
           "date": "2026-12-10 16:00:00", "username": "admin"}
    row.update(extra)
    return row


def _transfer_history(src: str, hash_: str | None, *, status: bool = True, mode: str = "move") -> dict[str, Any]:
    """一行整理历史（列名同 ``transferhistory``）。"""
    return {"src": src, "src_storage": "local", "dest": src.replace("/downloads/", "/library/"),
            "dest_storage": "local", "mode": mode, "type": "电视剧", "title": "测试剧集", "year": "2025",
            "media_source": "themoviedb", "media_id": "200", "seasons": "S01", "episodes": "E01",
            "downloader": "qb" if hash_ else None, "download_hash": hash_, "status": status,
            "errmsg": None if status else "整理失败", "date": "2026-12-10 17:00:00", "auto_paused": False,
            "retry_count": 0}


def _job(path: str, *, hash_: str | None = None, state: str = "completed", media: str | None = "200",
         downloader: str | None = "qb", username: str | None = "admin", download_path: str | None = None,
         kind: str = "file") -> dict[str, Any]:
    """作业视图中的一个任务（``path`` 相对 ``<root>``）。"""
    return {"path": f"{R}/{path}", "type": kind, "download_hash": hash_, "state": state, "media": media,
            "downloader": downloader if hash_ else None, "username": username, "download_path": download_path}


def process() -> dict[str, Any]:
    return {"op": "process"}


def settle(job: int, transfer_type: str = "move", history_id: int = 1) -> dict[str, Any]:
    return {"op": "settle", "job": job, "transfer_type": transfer_type, "history_id": history_id}


def deleted(data: dict[str, Any]) -> dict[str, Any]:
    return {"op": "deleted", "data": data}


def _scenarios() -> list[dict[str, Any]]:  # noqa: PLR0915
    """全部场景（三个画像共用）。"""
    show_files = {H_SHOW: [_f("Show.S01E01.1080p.mkv")]}
    pack_files = {H_PACK: [_f("Pack.S01/Pack.S01E01.mkv"),
                           _f("Pack.S01/Pack.S01E02.mkv", progress=0, priority=0, index=1)]}
    season = [_f("Show.S01/Show.S01E01.mkv"), _f("Show.S01/Show.S01E02.mkv", index=1)]
    return [
        {"name": "process_no_monitor", "directories": "plain", "tree": [],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv")], "steps": [process()]},
        {"name": "process_nothing", "tree": [],
         "torrents": [_t(H_DONE, "Done.S01E01.mkv", tags="MOVIEPILOT, 已整理")], "steps": [process()]},
        {"name": "process_scan",
         "tree": ["downloads/Show.S01E01.1080p.mkv", "downloads/Movie.2026.1080p.mkv",
                  "downloads/Pack.S01/Pack.S01E01.mkv", "downloads/Queued.S01E01.mkv"],
         "seed": {"downloadhistory": [
             _history(H_SHOW, "200", path=f"{R}/downloads/Show.S01E01.1080p.mkv",
                      media_category="国产剧", media_category_id="cat-tv", classification_source="rule"),
             _history(H_PACK, "999", path=f"{R}/downloads/Pack.S01", mtype="未知"),
         ]},
         "jobs": [_job("downloads/Queued.S01E01.mkv", hash_=H_QUEUED, state="running")],
         "torrents": [
             _t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB, total_size=GB),
             _t(H_MOVIE, "Movie.2026.1080p.mkv"),
             _t(H_DONE, "Done.S01E01.mkv", tags="MOVIEPILOT, 已整理"),
             _t(H_OUT, "Outside.mkv", content_path="/elsewhere/Outside.mkv"),
             _t(H_MISSING, "Missing.S01E01.mkv"),
             _t(H_QUEUED, "Queued.S01E01.mkv"),
             _t(H_PACK, "Pack.S01", size=GB, total_size=2 * GB),
         ],
         "files": {**show_files, **pack_files}, "steps": [process()]},
        {"name": "mark_done", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, GB]], "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB)],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_running", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW),
                  _job("downloads/Show.S01E02.1080p.mkv", hash_=H_SHOW, state="running")],
         "scan_sizes": [["qb", H_SHOW, GB]], "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB)],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_downloading", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, GB]],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB, progress=0.5)],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_selection_changed", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, GB]],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=2 * GB)],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_no_scan_covered", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB)],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_no_scan_outside", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB, content_path="/elsewhere/Show.S01E01.1080p.mkv")],
         "files": show_files, "steps": [settle(0, "copy")]},
        {"name": "mark_missing", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, GB]], "torrents": [], "steps": [settle(0, "copy")]},
        {"name": "mark_retracted", "tree": [],
         "jobs": [_job("downloads/Show.S01E01.1080p.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, GB]], "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv", size=GB)],
         "files": {H_SHOW: [_f("Show.S01E01.1080p.mkv"), _f("Show.S01E02.1080p.mkv", progress=0.2, index=1)]},
         "steps": [settle(0, "copy")]},
        {"name": "cleanup_remove", "tree": ["downloads/Show.S01/"],
         "seed": {"transferhistory": [_transfer_history(f"{R}/downloads/Show.S01/Show.S01E01.mkv", H_SHOW)]},
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW),
                  _job("downloads/Show.S01/Show.S01E02.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, 2 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=2 * GB, total_size=2 * GB)], "files": {H_SHOW: season},
         "steps": [settle(1)]},
        {"name": "cleanup_untransferred_remains",
         "tree": ["downloads/Show.S01/Show.S01E03.MKV"],
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, 3 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=3 * GB, total_size=3 * GB)],
         "files": {H_SHOW: [*season, _f("Show.S01/Show.S01E03.MKV", index=2)]}, "steps": [settle(0)]},
        {"name": "cleanup_only_excluded_remains",
         "tree": ["downloads/Show.S01/sample.mkv", "downloads/Show.S01/readme.txt"],
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, 2 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=2 * GB, total_size=2 * GB)],
         "files": {H_SHOW: [*season, _f("Show.S01/sample.mkv", index=2), _f("Show.S01/readme.txt", index=3)]},
         "steps": [settle(0)]},
        {"name": "cleanup_delete_failed", "tree": ["downloads/Show.S01/"],
         "seed": {"transferhistory": [
             _transfer_history(f"{R}/downloads/Show.S01/Show.S01E01.mkv", H_SHOW),
             _transfer_history(f"{R}/downloads/Show.S01/Show.S01E02.mkv", H_SHOW),
             _transfer_history(f"{R}/downloads/Show.S01/Show.S01E03.mkv", H_SHOW, status=False),
             _transfer_history(f"{R}/downloads/Other.mkv", None),
         ]},
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, 2 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=2 * GB, total_size=2 * GB)], "files": {H_SHOW: season},
         "scripted": {"/api/v2/torrents/delete": [qbmock._status(500, "boom")] * 6},  # noqa: SLF001
         "steps": [settle(0, history_id=4)]},
        {"name": "cleanup_torrent_not_done",
         "tree": ["downloads/Show.S01/"],
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW),
                  _job("downloads/Show.S01/Show.S01E02.mkv", hash_=H_SHOW, state="failed")],
         "scan_sizes": [["qb", H_SHOW, 2 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=2 * GB, total_size=2 * GB)], "files": {H_SHOW: season},
         "steps": [settle(0)]},
        {"name": "cleanup_copy_keeps_torrent", "tree": ["downloads/Show.S01/"],
         "jobs": [_job("downloads/Show.S01/Show.S01E01.mkv", hash_=H_SHOW)],
         "scan_sizes": [["qb", H_SHOW, 2 * GB]],
         "torrents": [_t(H_SHOW, "Show.S01", size=2 * GB, total_size=2 * GB)], "files": {H_SHOW: season},
         "steps": [settle(0, "copy")]},
        {"name": "empty_dirs_default",
         "tree": ["downloads/Movie.Dir/", "downloads/Keep.Dir/Keep.mkv"],
         "jobs": [_job("downloads/Movie.Dir/Movie.mkv", media="100"),
                  _job("downloads/Keep.Dir/Other.mkv", media="100")],
         "steps": [settle(0)]},
        {"name": "empty_dirs_mounted_off_network", "mounted": False, "network_fs": True,
         "tree": ["downloads/Movie.Dir/"],
         "jobs": [_job("downloads/Movie.Dir/Movie.mkv", media="100", download_path=f"{R}/downloads")],
         "steps": [settle(0)]},
        {"name": "empty_dirs_mounted_off_local", "mounted": False, "network_fs": False,
         "tree": ["downloads/Movie.Dir/"],
         "jobs": [_job("downloads/Movie.Dir/Movie.mkv", media="100")],
         "steps": [settle(0)]},
        {"name": "deleted_found", "tree": [],
         "torrents": [_t(H_SHOW, "Show.S01E01.1080p.mkv")],
         "steps": [deleted({"src": f"{R}/downloads/Show.S01E01.1080p.mkv", "hash": H_SHOW})]},
        {"name": "deleted_unknown", "tree": [], "torrents": [],
         "steps": [deleted({"src": f"{R}/downloads/Gone.mkv", "hash": H_MISSING}),
                   deleted({"src": f"{R}/downloads/Gone.mkv"})]},
    ]


PROFILES = {"4.x": qbmock.PROFILE_V4, "5.0": qbmock.PROFILE_V50, "5.2": qbmock.PROFILE_V52}
TREE_TABLES = ("downloadhistory", "transferhistory")


def _build_tree(root: Path, entries: list[str]) -> None:
    """目录以 ``/`` 结尾，文件写入固定内容。"""
    for entry in entries:
        path = root / entry
        if entry.endswith("/"):
            path.mkdir(parents=True, exist_ok=True)
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"x" * 1024)


def _tree(root: Path) -> list[str]:
    out = []
    for dirpath, dirnames, filenames in os.walk(root):
        rel = os.path.relpath(dirpath, root)
        for name in dirnames:
            out.append(f"{name}/" if rel == "." else f"{rel}/{name}/")
        for name in filenames:
            out.append(name if rel == "." else f"{rel}/{name}")
    return sorted(out)


def _seed(engine: Any, seed: dict[str, list[dict[str, Any]]], root: str) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in TREE_TABLES:
            conn.execute(text(f"DELETE FROM {table}"))
            conn.execute(text(f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)"))
        for table in TREE_TABLES:
            for index, row in enumerate(seed.get(table, []), start=1):
                row = {"id": index, **row}
                conn.execute(text(
                    f"INSERT INTO {table} SELECT (json_populate_record(NULL::{table}, CAST(:row AS json))).*"),
                    {"row": json.dumps(added._denormalize(row, root, 0), ensure_ascii=False)})  # noqa: SLF001
        for table in TREE_TABLES:
            conn.execute(text(
                f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), "
                f"coalesce((SELECT max(id) FROM {table}), 0) + 1, false)"))


def _supplement_job_task(jobview: Any, task: Any) -> None:
    """给作业视图里的任务补上 ``username`` 与 ``target_directory``。

    ``_cleanup_successful_transfer`` 遍历 ``jobview.success_tasks()`` 返回的 ``TransferJobTask``，却读取只有
    ``TransferTask`` 才有的 ``username``（下载器清理失败通知）与 ``target_directory``（关闭挂载盘空目录清理时），
    生产环境在这两处抛 ``AttributeError``。契约按代码意图补上这两个属性，导出的是修正后的行为（Rust 版作业视图本身
    保存这两个字段）。
    """
    for job in jobview._job_view.values():  # noqa: SLF001
        for item in job.tasks or []:
            if item.fileitem is not None and item.fileitem.path == task.fileitem.path:
                object.__setattr__(item, "username", task.username)
                object.__setattr__(item, "target_directory", task.target_directory)


def _transfer_rows(engine: Any) -> list[dict[str, Any]]:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.connect() as conn:
        raw = conn.execute(text(
            "SELECT coalesce(json_agg(json_build_object('id', id, 'src', src, 'download_hash', download_hash, "
            "'status', status, 'cleanup_status', cleanup_status, 'cleanup_error', cleanup_error, "
            "'failure_stage', failure_stage, 'recovery_action', recovery_action) ORDER BY id), '[]')::text "
            "FROM transferhistory")).scalar_one()
    return json.loads(raw)


def child_transfer(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    root = tempfile.mkdtemp(prefix="mp59-")
    try:
        system_config: dict[str, Any] = {"Storages": STORAGES, "Directories": [],
                                         "TransferExcludeWords": EXCLUDE_WORDS}
        transfer._bootstrap(payload["python_repo"], system_config)  # noqa: SLF001
        from app.application.configuration import RuntimeSettingsService, configure_runtime_settings  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415

        configure_runtime_settings(RuntimeSettingsService(settings))
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app.application.transfer.execution import TransferSettlementResult  # noqa: PLC0415
        from app.application.transfer.models import TransferTask  # noqa: PLC0415
        from app.application.transfer.workflow import JobManager  # noqa: PLC0415
        from app.chain.download import DownloadChain  # noqa: PLC0415
        from app.chain.transfer import filter as filter_module  # noqa: PLC0415
        from app.chain.transfer import queue as queue_module  # noqa: PLC0415
        from app.chain.transfer import settlement as settlement_module  # noqa: PLC0415
        from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
        from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
        from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
        from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415
        from app.schemas.file import FileItem  # noqa: PLC0415
        from app.schemas.system import TransferDirectoryConf  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", f"postgresql+{tasks._driver()}://", 1))  # noqa: SLF001
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        storage_chain = transfer._install_local_storage_chain()  # noqa: SLF001, F841
        settlement_module.StorageChain = sys.modules["app.chain.transfer.workflow"].StorageChain
        queue_module.MediaChain = added.FakeMediaChain
        state: dict[str, Any] = {}

        class NetworkFs:
            """挂载盘判断：记录查询的目录，按场景回答。"""

            def is_network_filesystem(self, path: Path, *, include_local_fuse: bool = False) -> bool:
                state["network_calls"].append({"path": str(path), "include_local_fuse": include_local_fuse})
                return bool(state["network_fs"])

        filter_module.configure_network_filesystem_port(NetworkFs())

        class Events:
            """记录发出的事件。"""

            def send_event(self, etype: Any, data: Any = None, *args: Any, **kwargs: Any) -> Any:  # noqa: ARG002
                state["events"].append({"type": getattr(etype, "value", etype),
                                        "data": json.loads(json.dumps(data, default=str))})

            async_send_event = send_event

        def new_transfer_chain() -> Any:
            chain = object.__new__(TransferChain)
            chain.jobview = state["jobview"]
            chain.download_history_repository = TransactionalDownloadHistoryRepository(
                sync_session=factory, async_session=None)
            chain.transfer_history_repository = TransactionalTransferHistoryRepository(
                sync_session=factory, async_session=None)
            chain.download_pending_repository = object()
            chain._transfer_subscribe_chain = lambda: SimpleNamespace(  # noqa: SLF001
                reconcile_pending_downloads=lambda: state["pending"].append("reconcile"))
            chain._module_dispatcher = transfer.LocalModuleDispatcher(state["module"])  # noqa: SLF001
            chain.eventmanager = Events()
            chain._media_exts = settings.RMT_MEDIAEXT  # noqa: SLF001
            chain._subtitle_exts = settings.RMT_SUBEXT  # noqa: SLF001
            chain._audio_exts = settings.RMT_AUDIOEXT  # noqa: SLF001
            chain._allowed_exts = [*chain._media_exts, *chain._audio_exts, *chain._subtitle_exts,  # noqa: SLF001
                                   ".jpg", ".jpeg", ".png", ".webp"]
            chain.__dict__["_transfer_scan_sizes"] = state["scan_sizes"]
            chain.obtain_images = lambda mediainfo: None

            def post_message(message: Any, **_kwargs: Any) -> None:
                state["notices"].append({"title": message.title, "text": message.text,
                                         "username": message.username, "link": message.link})

            chain.post_message = post_message

            def hand_over(torrent: Any, fileitem: Any, mediainfo: Any, mtype: Any) -> None:
                state["requests"].append({
                    "fileitem": {key: getattr(fileitem, key) for key in
                                 ("storage", "type", "path", "name", "basename", "extension", "size")},
                    "mediainfo": mediainfo.to_dict() if mediainfo else None,
                    "mtype": getattr(mtype, "value", mtype), "downloader": torrent.downloader,
                    "download_hash": torrent.hash, "incomplete_files": torrent.incomplete_files,
                })

            chain._transfer_downloader_task = hand_over  # noqa: SLF001
            return chain

        def new_download_chain() -> Any:
            chain = object.__new__(DownloadChain)
            chain._module_dispatcher = transfer.LocalModuleDispatcher(state["module"])  # noqa: SLF001
            chain.eventmanager = Events()
            return chain

        def job_task(spec: dict[str, Any]) -> Any:
            path = spec["path"].replace(R, root)
            name = Path(path).name
            fileitem = FileItem(storage="local", type=spec["type"], path=path, name=name,
                                **({"basename": Path(name).stem, "extension": Path(name).suffix[1:]}
                                   if spec["type"] == "file" else {}))
            media = RECOGNIZED.get(spec["media"]) if spec.get("media") else None
            return TransferTask(
                fileitem=fileitem, meta=MetaInfoPath(Path(path)),
                mediainfo=transfer._media(media) if media else None,  # noqa: SLF001
                downloader=spec.get("downloader"), download_hash=spec.get("download_hash"),
                username=spec.get("username"),
                target_directory=TransferDirectoryConf(download_path=spec["download_path"].replace(R, root))
                if spec.get("download_path") else None)

        def invoke(step: dict[str, Any]) -> Any:
            op = step["op"]
            if op == "process":
                progress: list[dict[str, Any]] = []

                def callback(value: Any = None, text: Any = None, data: Any = None) -> None:
                    progress.append({"value": value, "text": text, "data": data})

                result = new_transfer_chain().process(progress_callback=callback)
                return {"result": result, "progress": progress}
            if op == "settle":
                chain = new_transfer_chain()
                task = state["tasks"][step["job"]]
                chain._TransferChain__mark_torrent_completed_if_done(task.download_hash, task.downloader)  # noqa: SLF001
                if step["transfer_type"] == "move" and chain._can_cleanup_transfer(task):  # noqa: SLF001
                    history = TransferSettlementResult(history_id=step["history_id"], settlement_revision=1,
                                                       pending_deleted=True)
                    chain._cleanup_successful_transfer(task, chain.transfer_history_repository, history)  # noqa: SLF001
                return None
            if op == "deleted":
                data = added._denormalize(step["data"], root, 0)  # noqa: SLF001
                new_download_chain()._download_file_deleted(SimpleNamespace(event_data=data))  # noqa: SLF001
                return None
            raise ValueError(op)

        profiles = []
        for profile_name, base_profile in PROFILES.items():
            scenarios = []
            for scenario in _scenarios():
                profile = {**base_profile, "torrents": scenario.get("torrents", []),
                           "files": scenario.get("files", {}), "scripted": scenario.get("scripted", {})}
                recorder = qbmock._Recorder()  # noqa: SLF001
                sleeps: list[float] = []
                qbmock._patch_sleep(sleeps)  # noqa: SLF001
                server, port = qbmock._start_mock(profile, recorder)  # noqa: SLF001
                closed = qbmock._closed_port()  # noqa: SLF001
                try:
                    for child in Path(root).iterdir():
                        shutil.rmtree(child)
                    _build_tree(Path(root), ["downloads/", "library/", *scenario["tree"]])
                    downloaders = qbmock._substitute(added._denormalize(DOWNLOADERS, root, 0), port, closed)  # noqa: SLF001
                    system_config["Downloaders"] = downloaders
                    system_config["Directories"] = added._denormalize(  # noqa: SLF001
                        _directories(scenario.get("directories", "monitor")), root, 0)
                    if "mounted" in scenario:
                        system_config["MountedLocalDiskDeleteEmptyDirs"] = scenario["mounted"]
                    else:
                        system_config.pop("MountedLocalDiskDeleteEmptyDirs", None)
                    configure_service_config_reader(lambda _key, _configs=downloaders: _configs)
                    module = QbittorrentModule()
                    module.init_module()
                    _seed(engine, scenario.get("seed", {}), root)
                    state.update({
                        "module": module, "jobview": JobManager(), "pending": [], "notices": [], "events": [],
                        "requests": [], "network_calls": [], "network_fs": scenario.get("network_fs", False),
                        "scan_sizes": {(item[0], item[1]): item[2] for item in scenario.get("scan_sizes", [])},
                    })
                    added.FakeMediaChain.calls = []
                    state["tasks"] = [job_task(spec) for spec in scenario.get("jobs", [])]
                    for spec, task in zip(scenario.get("jobs", []), state["tasks"], strict=True):
                        state["jobview"].add_task(task, state=spec["state"])
                        _supplement_job_task(state["jobview"], task)
                    results = []
                    for index, step in enumerate(scenario["steps"]):
                        recorder.step = index
                        results.append({"step": step, "result": invoke(step)})
                        recorder.step = -2
                    module.stop()
                    scenarios.append(added._normalize({  # noqa: SLF001
                        "name": scenario["name"], "directories": scenario.get("directories", "monitor"),
                        "mounted": scenario.get("mounted"), "network_fs": scenario.get("network_fs", False),
                        "tree": scenario["tree"], "seed": scenario.get("seed", {}),
                        "jobs": scenario.get("jobs", []), "scan_sizes": scenario.get("scan_sizes", []),
                        "results": results, "requests": state["requests"],
                        "recognize_calls": added.FakeMediaChain.calls, "pending": state["pending"],
                        "notices": state["notices"], "events": state["events"],
                        "network_calls": state["network_calls"],
                        "scan_sizes_after": sorted([[k[0], k[1], v] for k, v in state["scan_sizes"].items()],
                                                   key=lambda item: (str(item[0]), item[1])),
                        "transferhistory": _transfer_rows(engine), "tree_after": _tree(Path(root)),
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
        return {"downloaders": DOWNLOADERS, "storages": STORAGES, "exclude_words": EXCLUDE_WORDS,
                "directories": {kind: _directories(kind) for kind in ("monitor", "plain")},
                "recognized": RECOGNIZED, "torrent_tag": settings.TORRENT_TAG, "profiles": profiles}
    finally:
        shutil.rmtree(root)


CHILDREN = {"transfer": child_transfer}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t59")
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
        return transfer._run_child("transfer", python_repo, {"db_url": url}, env)  # noqa: SLF001

    data = tasks._with_database(args.pg_url, args.pg_prefix, run)  # noqa: SLF001
    steps = sum(len(s["results"]) for p in data["profiles"] for s in p["scenarios"])
    requests = sum(len(s["qbittorrent"]) for p in data["profiles"] for s in p["scenarios"])
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "profiles": len(data["profiles"]), "steps": steps,
        "qbittorrent_requests": requests,
        "normalization": {"root": R, "port": "模拟服务端口写成 <port>",
                          "request_headers": list(qbmock.RECORDED_REQUEST_HEADERS),
                          "credentials": {"username": qbmock.USERNAME, "password": qbmock.PASSWORD}}})
    transfer._write(output / "transfer.json", {"meta": meta, **data})  # noqa: SLF001
    print(f"{len(data['profiles'])} 个画像共 {steps} 步（模拟服务收到 {requests} 次请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
