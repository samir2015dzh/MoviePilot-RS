#!/usr/bin/env python3
"""
从 Python 版导出整理工作流入口契约（工单 #50：``do_transfer`` 的请求阶段）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_workflow_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer_workflow \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t50

输出：

- ``units.json``：集数定位模板 ``FormatParser``（``match`` 与 ``split_episode``，含集数范围、分段与偏移）、
  回收站/隐藏路径、整理屏蔽词与文件名主干/字幕主干的判定。
- ``jobs.json``：整理作业视图 ``JobManager`` 的操作序列（登记、迁入媒体作业、状态变化、执行标记、失活清理、
  关联作业整体移除、按源文件移除），每步记录返回值与 ``/transfer/queue/page`` 的投影窗口；单调时钟固定并按步推进。
- ``workflow.json``：在临时目录树与一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上调用真实的
  ``TransferChain.do_transfer``（后台模式），覆盖存储身份绑定、媒体身份校验、候选收集（蓝光原盘、字幕/音轨、
  隐藏与回收站目录、屏蔽词、最小文件大小、集数定位模板）、手动整理跳过成功记录、自动发现跳过已有持久任务、
  逐文件元数据构造（附加文件继承主文件元数据）、下载历史关联与提交回执。``put_to_queue`` 替换为记录器：
  记录送入整理队列的任务（规划输入投影与请求参数）并按场景返回是否接收；识别、规划与执行属于队列阶段，
  分别由 #46、#47 的契约覆盖。

临时根目录写为 ``<root>``，文件项中随文件系统变化的字段（ctime、inode、目录大小）写为占位符，源文件修改时间
固定。每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），一次性库名随机、用完即删。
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

GENERATOR = "scripts/export_transfer_workflow_contract.py"
SCRIPTS = Path(__file__).resolve().parent
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
HOSTNAME = "contract-host"
R = "<root>"
TREE_MTIME = 1767225600
MB = 1024 * 1024
STORAGES = [{"type": "local", "name": "本地存储"}]
EXCLUDE_WORDS = ["CAM", r"\bTrailer\b"]

# ---------------------------------------------------------------------------
# 单元样例
# ---------------------------------------------------------------------------
FORMAT_CASES: list[dict[str, Any]] = [
    {"format": "[Grp] Anime - {ep} [1080p].mkv", "detail": None, "part": None, "offset": None,
     "files": ["[Grp] Anime - 05 [1080p].mkv", "[Grp] Anime - 12 [1080p].mkv", "Other - 05.mkv"]},
    {"format": "[Grp] Anime - {ep} [1080p].mkv", "detail": None, "part": None, "offset": "-4",
     "files": ["[Grp] Anime - 05 [1080p].mkv", "[Grp] Anime - 06 [1080p].mkv"]},
    {"format": "Show.S01E{ep}.{a}.mkv", "detail": "1-3", "part": None, "offset": "EP*2",
     "files": ["Show.S01E02.1080p.mkv", "Show.S01E05.1080p.mkv"]},
    {"format": "", "detail": "3", "part": "A", "offset": "+1", "files": ["Show.S01E02.mkv", "无集数.mkv"]},
    {"format": "", "detail": "2,9", "part": None, "offset": None, "files": ["Show.S01E02.mkv"]},
    {"format": "第{ep}话.mp4", "detail": None, "part": None, "offset": "EP+100",
     "files": ["第07话.mp4", "第07话.mkv", "第７话.mp4"]},
    {"format": "{a}.E{ep}.{b}", "detail": None, "part": None, "offset": None,
     "files": ["Show.E03.mkv", "Show.E3x.mkv"]},
]

PATH_CASES = [
    "/downloads/Show/Show.S01E01.mkv",
    "/downloads/@Recycle/Show.S01E01.mkv",
    "/downloads/#recycle/a.mkv",
    "/downloads/.hidden/a.mkv",
    "/downloads/Show/.a.mkv",
    "/downloads/Show.CAM.2026.mkv",
    "/downloads/Show.Trailer.mkv",
    "/downloads/ShowTrailers.mkv",
    "/downloads/cam/a.mkv",
    "/downloads/电影 (2026)/电影.2026.mkv",
]

STEM_CASES = [
    "Show.S01E01.1080p.mkv", "Show.S01E01.1080p.chs.srt", "Show.S01E01.1080p.zh-cn.ass", "Show.S01E01.default.srt",
    "Show.S01E01.1080p.eng.forced.srt", "电影.简体.srt", "Movie.mka", "Movie.sc.ass", "poster.JPG", "README",
]


# ---------------------------------------------------------------------------
# 工作流场景（路径相对临时根目录；大小单位字节）
# ---------------------------------------------------------------------------
TREE: list[dict[str, Any]] = [
    {"path": "downloads/Movie.2026.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Movie.2026.1080p.chs.srt", "size": 100},
    {"path": "downloads/Show.S01/Show.S01E01.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Show.S01/Show.S01E02.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Show.S01/Show.S01E01.1080p.chs.srt", "size": 100},
    {"path": "downloads/Show.S01/Show.S01E02.1080p.eng.ass", "size": 100},
    {"path": "downloads/Show.S01/Show.S01E02.1080p.mka", "size": 100},
    {"path": "downloads/Show.S01/poster.jpg", "size": 100},
    {"path": "downloads/Show.S01/Show.S01E01.nfo", "size": 100},
    {"path": "downloads/Show.S01/sample.mkv", "size": 1000},
    {"path": "downloads/Show.S01/Show.S01E03.CAM.mkv", "size": 2 * MB},
    {"path": "downloads/Show.S01/.hidden/Show.S01E04.mkv", "size": 2 * MB},
    {"path": "downloads/Show.S01/@Recycle/Show.S01E05.mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 05 [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 06 [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - SP [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/BD/Movie.BD/BDMV/index.bdmv", "size": 100},
    {"path": "downloads/BD/Movie.BD/BDMV/STREAM/00000.m2ts", "size": 2 * MB},
    {"path": "downloads/Done.2025.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Pending.2025.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Empty/readme.txt", "size": 10},
]


def _directories(root: str) -> list[dict[str, Any]]:
    return [{"name": "默认", "storage": "local", "download_path": f"{root}/downloads", "priority": 0,
             "monitor_type": None, "media_type": "", "media_category": "", "download_type_folder": False,
             "download_category_folder": False, "transfer_type": "copy", "overwrite_mode": "never",
             "library_path": f"{root}/library", "library_storage": "local", "renaming": True, "scraping": False,
             "notify": True, "library_type_folder": True, "library_category_folder": False}]


SCENARIOS: list[dict[str, Any]] = [
    {"name": "movie_file", "source": "downloads/Movie.2026.1080p.mkv", "args": {"report_results": True}},
    {"name": "movie_file_legacy_result", "source": "downloads/Movie.2026.1080p.mkv", "args": {}},
    {"name": "season_dir_filters", "source": "downloads/Show.S01/", "args": {"report_results": True,
                                                                              "min_filesize": 1}},
    {"name": "sync_extra_files", "source": "downloads/Show.S01/Show.S01E02.1080p.mkv",
     "args": {"report_results": True, "manual": True, "sync_extra_files": True}},
    {"name": "movie_with_subtitle_sync", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True, "manual": True, "sync_extra_files": True, "transfer_type": "move",
              "scrape": True, "library_type_folder": False, "library_category_folder": True}},
    {"name": "episode_format", "source": "downloads/Anime/", "args": {
        "report_results": True, "manual": True, "season": 2,
        "epformat": {"format": "[Grp] Anime - {ep} [1080p].mkv", "detail": None, "part": None, "offset": "-4"}}},
    {"name": "episode_format_no_match", "source": "downloads/Anime/", "args": {
        "report_results": True, "epformat": {"format": "Other - {ep}.mkv", "detail": None, "part": None,
                                             "offset": None}}},
    {"name": "bluray_dir", "source": "downloads/BD/", "args": {"report_results": True, "manual": True}},
    {"name": "manual_skip_success", "source": "downloads/Done.2025.1080p.mkv",
     "args": {"report_results": True, "manual": True, "skip_success": True}},
    {"name": "manual_without_skip", "source": "downloads/Done.2025.1080p.mkv",
     "args": {"report_results": True, "manual": True}},
    {"name": "automatic_pending", "source": "downloads/Pending.2025.1080p.mkv", "args": {"report_results": True}},
    {"name": "manual_ignores_pending", "source": "downloads/Pending.2025.1080p.mkv",
     "args": {"report_results": True, "manual": True}},
    {"name": "identity_incomplete", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"media_source": "themoviedb", "report_results": True}},
    {"name": "no_media_files", "source": "downloads/Empty/", "args": {}},
    {"name": "queue_rejects_manual", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True, "manual": True}, "queue": False},
    {"name": "queue_rejects_automatic", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True}, "queue": False},
    {"name": "download_history", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True, "download_hash": "hash-movie", "downloader": "qbittorrent"}},
    {"name": "identity_not_found", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True, "manual": True, "media_source": "themoviedb", "media_id": "999"}},
    {"name": "explicit_target", "source": "downloads/Movie.2026.1080p.mkv",
     "args": {"report_results": True, "manual": True, "target_storage": "local", "target_path": "{root}/custom",
              "mtype": "电影", "media_source": "tmdb", "media_id": " 550 "}},
]


# 显式媒体身份识别（``MediaChain.recognize_media``）的固定结果：键为规范媒体标识。
RECOGNIZED: dict[str, dict[str, Any]] = {
    "550": {"type": "电影", "title": "Movie", "year": "2026", "tmdb_id": 550, "media_source": "themoviedb",
            "media_id": "550", "original_title": "Movie", "category": "外语电影"},
}


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
class MemoryRepository:
    """系统配置的内存实现（等同 SystemConfigOper 的读写语义）。"""

    def __init__(self, values: dict[str, Any]) -> None:
        import copy  # noqa: PLC0415

        self.copy = copy
        self.values = values

    @staticmethod
    def _key(key: Any) -> str:
        return getattr(key, "value", key)

    def get(self, key: Any = None) -> Any:
        return self.copy.deepcopy(self.values.get(self._key(key)))

    def set(self, key: Any, value: Any) -> Any:
        self.values[self._key(key)] = self.copy.deepcopy(value)
        return True

    def update_atomically(self, key: Any, mutation: Any) -> Any:
        key = self._key(key)
        result, value = mutation(None, self.copy.deepcopy(self.values.get(key)))
        self.values[key] = self.copy.deepcopy(value)
        return result

    def delete(self, key: Any) -> bool:
        self.values.pop(self._key(key), None)
        return True


class SyncExecutor:
    async def run(self, func: Any) -> Any:
        return func()


def _bootstrap(python_repo: str, system_config: dict[str, Any]) -> None:
    """导入 Python 版运行时：站点资源占位、文件系统代理关闭、固定主机名与识别装配（同 #46 规划契约）。"""
    import socket  # noqa: PLC0415

    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values: dict[str, Any] = {"FS_PROXY_ENABLED": False}
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    socket.gethostname = lambda: HOSTNAME  # type: ignore[assignment]
    from app.adapters.system import rust as rust_accelerator  # noqa: PLC0415
    from app.application import configuration  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415
    from app.domain.meta.customization import configure_customization_provider  # noqa: PLC0415
    from app.domain.meta.releasegroup import configure_release_groups_provider  # noqa: PLC0415
    from app.domain.meta.runtime import configure_recognition_runtime  # noqa: PLC0415
    from app.domain.meta.variant import configure_content_variant_provider  # noqa: PLC0415
    from app.domain.meta.words import configure_custom_words_provider  # noqa: PLC0415
    from app.domain.metainfo import clear_rust_parse_options_cache  # noqa: PLC0415

    configure_customization_provider(lambda: [])
    configure_content_variant_provider(lambda: [])
    configure_release_groups_provider(lambda: [])
    configure_custom_words_provider(lambda: [])
    configure_recognition_runtime(
        media_extensions_provider=lambda: (*settings.RMT_MEDIAEXT, *settings.RMT_SUBEXT, *settings.RMT_AUDIOEXT),
        accelerator=rust_accelerator,
    )
    clear_rust_parse_options_cache()
    configuration.configure_system_config(StorageAwareSystemConfigService(
        repository=MemoryRepository(system_config), async_executor=SyncExecutor()))


MASKED_CTIME = "<change_time_ns>"
MASKED_FILEID = "<fileid>"
MASKED_DIR_SIZE = "<dir_size>"


def _normalize(value: Any, root: str) -> Any:
    """临时根目录写成 ``<root>``，并遮盖文件项中随文件系统变化的字段（同 #46 规划契约）。"""
    if isinstance(value, dict):
        out = {key: _normalize(item, root) for key, item in value.items()}
        if out.get("change_time_ns") is not None:
            out["change_time_ns"] = MASKED_CTIME
        if "storage" in out and "path" in out and out.get("fileid") is not None:
            out["fileid"] = MASKED_FILEID
        if out.get("type") == "dir" and "path" in out and isinstance(out.get("size"), int):
            out["size"] = MASKED_DIR_SIZE
        return out
    if isinstance(value, (list, tuple)):
        return [_normalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(root, R)
    return value


def _denormalize(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {key: _denormalize(item, root) for key, item in value.items()}
    if isinstance(value, list):
        return [_denormalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace("{root}", root).replace(R, root)
    return value


def _build_tree(root: Path) -> None:
    for entry in TREE:
        path = root / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as handle:
            handle.truncate(entry["size"])
        os.utime(path, (TREE_MTIME, TREE_MTIME))
    for directory in sorted({p for e in TREE for p in Path(e["path"]).parents if str(p) != "."},
                            key=lambda p: len(p.parts), reverse=True):
        os.utime(root / directory, (TREE_MTIME, TREE_MTIME))
    os.utime(root, (TREE_MTIME, TREE_MTIME))


# ---------------------------------------------------------------------------
# 子进程：单元
# ---------------------------------------------------------------------------
def child_units(payload: dict[str, Any]) -> dict[str, Any]:
    _bootstrap(payload["python_repo"], {"Storages": STORAGES})
    from app.application.formatting import FormatParser  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    formats = []
    for case in FORMAT_CASES:
        results = []
        try:
            parser = FormatParser(eformat=case["format"], details=case["detail"], part=case["part"],
                                  offset=case["offset"])
        except Exception as err:  # noqa: BLE001
            formats.append({**case, "error": {"class": type(err).__name__, "message": str(err)}})
            continue
        for name in case["files"]:
            out: dict[str, Any] = {"file": name}
            try:
                out["match"] = parser.match(name)
            except Exception as err:  # noqa: BLE001
                out["match"] = {"error": type(err).__name__, "message": str(err)}
            try:
                start, end, part = parser.split_episode(name, MetaInfo(name))
                out["split"] = [start, end, part]
            except Exception as err:  # noqa: BLE001
                out["split"] = {"error": type(err).__name__, "message": str(err)}
            results.append(out)
        formats.append({**case, "results": results})

    chain = object.__new__(TransferChain)
    paths = [{"path": path, "recycle_or_hidden": bool(chain._is_hidden_or_recycle_path(path)),
              "excluded": bool(chain._is_blocked_by_exclude_words(path, EXCLUDE_WORDS))} for path in PATH_CASES]
    stems = []
    for name in STEM_CASES:
        item = FileItem(storage="local", type="file", path=f"/downloads/{name}", name=name,
                        basename=Path(name).stem, extension=Path(name).suffix[1:])
        stems.append({"name": name, "file_stem": chain._get_file_stem(item),
                      "subtitle_media_stem": chain._get_subtitle_media_stem(item)})
    return {"formats": formats, "paths": paths, "exclude_words": EXCLUDE_WORDS, "stems": stems}


# ---------------------------------------------------------------------------
# 子进程：工作流
# ---------------------------------------------------------------------------
def _table_rows(engine: Any, table: str, root: str) -> list[dict[str, Any]]:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.connect() as conn:
        raw = conn.execute(text(f"SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM {table} t")).scalar_one()
    return [_normalize(row, root) for row in json.loads(raw)]


def _seed(engine: Any, root: str) -> dict[str, Any]:
    """成功整理记录（手动跳过）、已有持久任务（自动发现跳过）与下载历史。"""
    from sqlalchemy import text  # noqa: PLC0415

    done = f"{root}/downloads/Done.2025.1080p.mkv"
    pending = f"{root}/downloads/Pending.2025.1080p.mkv"
    movie = f"{root}/downloads/Movie.2026.1080p.mkv"
    with engine.begin() as conn:
        conn.execute(text(
            "INSERT INTO transferhistory (src, src_storage, src_fileitem, dest, dest_storage, dest_fileitem, mode, "
            "type, category, title, year, media_source, media_id, seasons, episodes, image, status, errmsg, date, "
            "files, episode_group) VALUES (:src, 'local', CAST(:item AS json), :dest, 'local', CAST(:dest_item AS json), "
            "'copy', '电影', NULL, 'Done', '2025', 'themoviedb', '100', NULL, NULL, NULL, true, NULL, "
            "'2026-08-27 09:00:00', '[]', NULL)"),
            {"src": done, "dest": f"{root}/library/电影/Done (2025)/Done (2025) - 1080p.mkv",
             "item": json.dumps({"storage": "local", "path": done, "type": "file", "name": Path(done).name,
                                 "size": 2 * MB, "modify_time": float(TREE_MTIME)}),
             "dest_item": json.dumps({"storage": "local", "type": "file",
                                      "path": f"{root}/library/电影/Done (2025)/Done (2025) - 1080p.mkv",
                                      "name": "Done (2025) - 1080p.mkv", "size": 2 * MB})})
        conn.execute(text(
            "INSERT INTO transferpending (task_id, storage, src_path, created_at, updated_at, state, input_version, "
            "planning_input, input_fingerprint, attempt_count, execution_state, retry_generation, retry_count, "
            "settlement_revision, manual_review_revision) VALUES ('pending-1', 'local', :src, '2026-08-27 09:00:00', '2026-08-27 09:00:00', "
            "'accepted', 1, CAST(:input AS json), 'fp', 0, 'not_started', 0, 0, 0, 0)"),
            {"src": pending, "input": json.dumps({"schema_version": 1, "source_fileitem": {
                "storage": "local", "path": pending}})})
        conn.execute(text(
            "INSERT INTO downloadhistory (path, type, title, year, media_source, media_id, image, download_hash, "
            "torrent_name, torrent_description, torrent_site, userid, username, channel, date, note, media_category, "
            "episode_group, downloader, custom_words) VALUES (:path, '电影', 'Movie', '2026', 'themoviedb', '550', "
            "NULL, 'hash-movie', 'Movie.2026.1080p', NULL, NULL, NULL, 'admin', NULL, '2026-08-26 09:00:00', NULL, "
            "NULL, NULL, 'qbittorrent', NULL)"), {"path": movie})
        conn.execute(text(
            "INSERT INTO downloadfiles (download_hash, downloader, fullpath, savepath, filepath, torrentname, state) "
            "VALUES ('hash-movie', 'qbittorrent', :full, :save, 'Movie.2026.1080p.mkv', 'Movie.2026.1080p', 1)"),
            {"full": movie, "save": f"{root}/downloads"})
    return {table: _table_rows(engine, table, root)
            for table in ("transferhistory", "transferpending", "downloadhistory", "downloadfiles")}


def _media(spec: dict[str, Any]) -> Any:
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    kwargs = dict(spec)
    kwargs["type"] = MediaType(kwargs["type"])
    kwargs["media_source"] = MediaSource(kwargs["media_source"])
    return MediaInfo(**kwargs)


class FakeMediaChain:
    """识别替身：只按规范媒体标识返回固定结果（识别本身由识别契约覆盖）。"""

    calls: list[dict[str, Any]] = []

    def recognize_media(self, **kwargs: Any) -> Any:  # noqa: D102
        FakeMediaChain.calls.append({key: getattr(value, "value", value) for key, value in kwargs.items()})
        spec = RECOGNIZED.get(str(kwargs.get("media_id")))
        return _media(spec) if spec else None


def _install_local_storage_chain() -> None:
    """``StorageChain`` 经模块分发调用文件管理模块；这里直接分发到 ``FileManagerModule``（本地存储）。

    非递归列举结果固定为目录在前、同类按路径字节序（Rust 侧的有意差异），不依赖文件系统枚举顺序。
    """
    import importlib  # noqa: PLC0415

    from app.chain.storage import StorageChain  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415

    module = FileManagerModule()
    module.init_module()

    class LocalStorageChain(StorageChain):
        def __new__(cls, *args: Any, **kwargs: Any) -> Any:  # noqa: ARG004
            return object.__new__(cls)

        def __init__(self, *args: Any, **kwargs: Any) -> None:
            pass

        def run_module(self, method: str, *args: Any, **kwargs: Any) -> Any:  # noqa: D102
            result = getattr(module, method)(*args, **kwargs)
            if method == "list_files" and not kwargs.get("recursion") and result:
                # 本地存储按 os.scandir 的文件系统枚举顺序返回，跨文件系统不确定；固定为 Rust 侧的
                # 目录在前、同类按路径字节序，使契约与运行环境无关。
                result = sorted(result, key=lambda item: (item.type != "dir", os.fsencode(item.path)))
            return result

    for name in ("workflow", "filter", "records", "request", "history"):
        target = importlib.import_module(f"app.chain.transfer.{name}")
        if hasattr(target, "StorageChain"):
            target.StorageChain = LocalStorageChain


def _task_record(chain: Any, task: Any, root: str) -> dict[str, Any]:
    planning_input = chain._TransferChain__build_planning_input(task)
    return _normalize({
        "planning_input": planning_input.to_payload(),
        "manual": task.manual, "background": task.background, "preview": task.preview,
        "downloader": task.downloader, "download_hash": task.download_hash, "username": task.username,
        "admission_task_id": task.admission_task_id,
    }, root)


def _request(scenario: dict[str, Any], root: str) -> dict[str, Any]:
    from app.schemas.transfer import EpisodeFormat  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    args = _denormalize(dict(scenario["args"]), root)
    if args.get("epformat") is not None:
        args["epformat"] = EpisodeFormat(**args["epformat"])
    if args.get("target_path"):
        args["target_path"] = Path(args["target_path"])
    if args.get("mtype"):
        args["mtype"] = MediaType(args["mtype"])
    if args.get("media_source"):
        args["media_source"] = MediaSource(args["media_source"]) if args["media_source"] in {
            s.value for s in MediaSource} else args["media_source"]
    return args


def child_workflow(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    root = tempfile.mkdtemp(prefix="mp50w-")
    try:
        system_config = {"Storages": STORAGES, "Directories": _directories(root),
                         "TransferExcludeWords": EXCLUDE_WORDS}
        _bootstrap(payload["python_repo"], system_config)
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app.application.transfer.workflow import JobManager  # noqa: PLC0415
        from app.chain.transfer import workflow as workflow_module  # noqa: PLC0415
        from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
        from app.db.adapters.transfer.admission import TransactionalTransferAdmissionRepository  # noqa: PLC0415
        from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", "postgresql+psycopg://", 1))
        factory = sessionmaker(bind=engine)
        _build_tree(Path(root))
        seed = _seed(engine, root)
        _install_local_storage_chain()
        workflow_module.MediaChain = FakeMediaChain
        # 批次标识只进入刮削批次，不出现在回执中；固定以免随机。
        workflow_module.uuid = type("U", (), {"uuid4": staticmethod(lambda: "batch-0")})

        results = []
        for scenario in SCENARIOS:
            chain = object.__new__(TransferChain)
            chain.transfer_history_repository = TransactionalTransferHistoryRepository(sync_session=factory, async_session=None)
            chain.download_history_repository = TransactionalDownloadHistoryRepository(sync_session=factory, async_session=None)
            chain.transfer_admission_repository = TransactionalTransferAdmissionRepository(factory)
            chain.jobview = JobManager()
            chain._media_exts = settings.RMT_MEDIAEXT
            chain._subtitle_exts = settings.RMT_SUBEXT
            chain._audio_exts = settings.RMT_AUDIOEXT
            chain._allowed_exts = [*chain._media_exts, *chain._audio_exts, *chain._subtitle_exts,
                                                       ".jpg", ".jpeg", ".png", ".webp"]
            chain._scrape_batches = {}
            chain._success_target_files = {}
            queued: list[dict[str, Any]] = []
            FakeMediaChain.calls = []
            accept = scenario.get("queue", True)

            def put_to_queue(task: Any, *, _queued: list = queued, _accept: bool = accept,  # noqa: B006
                             _chain: Any = chain) -> bool:
                _queued.append({**_task_record(_chain, task, root), "accepted": _accept})
                return _accept

            chain.put_to_queue = put_to_queue
            source = Path(root) / scenario["source"]
            fileitem = LocalStorage().get_item(source)
            args = _request(scenario, root)
            try:
                # ``do_transfer`` 原样委托给 ``_run_transfer_workflow``；后者另收 report_results/skip_success。
                state, message = chain._run_transfer_workflow(fileitem=fileitem, background=True, **args)
                outcome: dict[str, Any] = {"success": state, "payload": message}
            except Exception as err:  # noqa: BLE001
                outcome = {"error": type(err).__name__, "message": str(err)}
            results.append({"name": scenario["name"], "source": scenario["source"],
                            "args": scenario["args"], "queue": accept,
                            "fileitem": _normalize(fileitem.model_dump(mode="json"), root),
                            "result": _normalize(outcome, root), "queued": queued,
                            "recognize_calls": FakeMediaChain.calls})
        rows = {table: _table_rows(engine, table, root) for table in ("transferhistory", "transferpending")}
        engine.dispose()
        return {"tree": TREE, "tree_mtime": TREE_MTIME, "system_config": _normalize(system_config, root),
                "seed": seed, "scenarios": results, "recognized": RECOGNIZED, "rows_after": rows,
                "media_extensions": list(settings.RMT_MEDIAEXT), "subtitle_extensions": list(settings.RMT_SUBEXT),
                "audio_extensions": list(settings.RMT_AUDIOEXT)}
    finally:
        shutil.rmtree(root)


# ---------------------------------------------------------------------------
# 子进程：作业视图
# ---------------------------------------------------------------------------
JOB_MEDIA: dict[str, dict[str, Any]] = {
    "tv": {"type": "电视剧", "title": "Show", "year": "2025", "tmdb_id": 100, "media_source": "themoviedb",
           "media_id": "100", "poster_path": "/show.jpg", "episode_run_time": [45], "origin_country": ["US"]},
    "movie": RECOGNIZED["550"],
}
JOB_TASKS: dict[str, dict[str, Any]] = {
    "e1": {"fileitem": {"storage": "local", "type": "file", "path": "/dl/Show.S01E01.1080p.mkv",
                        "name": "Show.S01E01.1080p.mkv", "basename": "Show.S01E01.1080p", "extension": "mkv",
                        "size": 100}, "meta": True},
    "e2": {"fileitem": {"storage": "local", "type": "file", "path": "/dl/Show.S01E02.1080p.mkv",
                        "name": "Show.S01E02.1080p.mkv", "basename": "Show.S01E02.1080p", "extension": "mkv",
                        "size": 200}, "meta": True},
    "mv": {"fileitem": {"storage": "local", "type": "file", "path": "/dl/Movie.2026.1080p.mkv",
                        "name": "Movie.2026.1080p.mkv", "basename": "Movie.2026.1080p", "extension": "mkv",
                        "size": 300}, "meta": True, "downloader": "qb", "download_hash": "h1"},
    "raw": {"fileitem": {"storage": "local", "type": "dir", "path": "/dl/raw/", "name": "raw"}, "meta": False},
    "unk": {"fileitem": {"storage": "local", "type": "file", "path": "/dl/Unknown.Title.2020.mkv",
                         "name": "Unknown.Title.2020.mkv", "basename": "Unknown.Title.2020", "extension": "mkv",
                         "size": 50}, "meta": True},
}
# 依次执行的作业视图操作；``media`` 为任务携带的识别结果，``advance`` 推进单调时钟。
JOB_OPS: list[dict[str, Any]] = [
    {"op": "add", "task": "e1"},
    {"op": "add", "task": "e2"},
    {"op": "add", "task": "e1"},
    {"op": "add", "task": "raw"},
    {"op": "add", "task": "mv", "media": "movie"},
    {"op": "page", "page": 1, "count": 2},
    {"op": "page", "page": 2, "count": 2},
    {"op": "page", "page": 3, "count": 2},
    {"op": "migrate", "task": "e1", "media": "tv"},
    {"op": "running", "task": "e1", "media": "tv"},
    {"op": "running", "task": "e2"},
    {"op": "start_execution", "task": "e1"},
    {"op": "advance", "seconds": 30},
    {"op": "expire", "timeout": 60},
    {"op": "advance", "seconds": 90.5},
    {"op": "expire", "timeout": 0},
    {"op": "expire", "timeout": 60},
    {"op": "is_finished", "task": "e1", "media": "tv"},
    {"op": "finish", "task": "e1", "media": "tv"},
    {"op": "is_finished", "task": "e1", "media": "tv"},
    {"op": "finish_execution", "task": "e1"},
    {"op": "try_remove_job", "task": "e1", "media": "tv"},
    {"op": "is_torrent_done", "hash": "h1"},
    {"op": "running", "task": "mv", "media": "movie"},
    {"op": "advance", "seconds": 61},
    {"op": "expire", "timeout": 60},
    {"op": "is_torrent_done", "hash": "h1"},
    {"op": "add", "task": "mv", "media": "movie"},
    {"op": "fail_unfinished", "task": "mv"},
    {"op": "remove", "task": "raw", "finished_only": True},
    {"op": "remove", "task": "raw"},
    {"op": "add", "task": "unk", "state": "running"},
    {"op": "fail", "task": "unk"},
    {"op": "remove", "task": "unk", "finished_only": True},
    {"op": "try_remove_job", "task": "mv", "media": "movie"},
    {"op": "page", "page": 1, "count": 100},
]


def child_jobs(payload: dict[str, Any]) -> dict[str, Any]:
    _bootstrap(payload["python_repo"], {"Storages": STORAGES})
    from app.application.transfer import jobs as jobs_module  # noqa: PLC0415
    from app.application.transfer.models import TransferTask  # noqa: PLC0415
    from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    clock = [1000.0]
    jobs_module.monotonic = lambda: clock[0]
    view = jobs_module.JobManager()

    def task_of(op: dict[str, Any]) -> Any:
        spec = JOB_TASKS[op["task"]]
        fileitem = FileItem(**spec["fileitem"])
        return TransferTask(
            fileitem=fileitem,
            meta=MetaInfoPath(Path(fileitem.path)) if spec["meta"] else None,
            mediainfo=_media(JOB_MEDIA[op["media"]]) if op.get("media") else None,
            downloader=spec.get("downloader"), download_hash=spec.get("download_hash"),
        )

    def page(number: int, count: int) -> dict[str, Any]:
        items, total = view.list_jobs_page(number, count)
        return {"items": [item.model_dump(mode="json") for item in items], "total": total}

    steps = []
    for op in JOB_OPS:
        kind = op["op"]
        result: Any = None
        if kind == "add":
            result = view.add_task(task_of(op), state=op.get("state", "waiting"))
        elif kind == "migrate":
            result = view.migrate_task(task_of(op))
        elif kind == "running":
            view.running_task(task_of(op))
        elif kind == "finish":
            view.finish_task(task_of(op))
        elif kind == "fail":
            view.fail_task(task_of(op))
        elif kind == "fail_unfinished":
            view.fail_unfinished_task(task_of(op))
        elif kind == "start_execution":
            view.start_execution(task_of(op))
        elif kind == "finish_execution":
            view.finish_execution(task_of(op))
        elif kind == "advance":
            clock[0] += op["seconds"]
        elif kind == "expire":
            result = [[item.path, seconds] for item, seconds in view.expire_stale_running_tasks(op["timeout"])]
        elif kind == "is_finished":
            result = view.is_finished(task_of(op))
        elif kind == "try_remove_job":
            view.try_remove_job(task_of(op))
        elif kind == "is_torrent_done":
            result = view.is_torrent_done(op["hash"])
        elif kind == "remove":
            removed = view.remove_task(task_of(op).fileitem, finished_only=op.get("finished_only", False))
            result = None if removed is None else {"path": removed.fileitem.path, "state": removed.state}
        elif kind == "page":
            result = page(op["page"], op["count"])
        else:
            raise SystemExit(f"未知作业操作：{kind}")
        steps.append({**op, "result": result, "view": page(1, 100), "total": view.total(),
                      "pending_total": view.pending_total(),
                      "torrent_hashes": sorted(h for h in view.get_all_torrent_hashes() if h)})
    return {"media": JOB_MEDIA, "tasks": JOB_TASKS, "steps": steps}


CHILDREN = {"units": child_units, "workflow": child_workflow, "jobs": child_jobs}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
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
    tmp = tempfile.mkdtemp(prefix="mp50c-")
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
        "hostname": HOSTNAME,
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
    parser.add_argument("--pg-prefix", default="t50")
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
    jobs = _run_child("jobs", python_repo)
    workflow = _with_database(args.pg_url, args.pg_prefix,
                              lambda url, env: _run_child("workflow", python_repo, {"db_url": url}, env))
    files = sum(len(case.get("results", [])) for case in units["formats"])
    _write(output / "units.json", {"meta": _meta(python_repo, {
        "formats": len(units["formats"]), "format_files": files, "paths": len(units["paths"]),
        "stems": len(units["stems"])}), **units})
    _write(output / "jobs.json", {"meta": _meta(python_repo, {"steps": len(jobs["steps"])}), **jobs})
    queued = sum(len(s["queued"]) for s in workflow["scenarios"])
    _write(output / "workflow.json", {"meta": _meta(python_repo, {
        "scenarios": len(workflow["scenarios"]), "queued": queued}), **workflow})
    print(f"单元 {len(units['formats'])} 组模板（{files} 个文件）+{len(units['paths'])} 条路径+"
          f"{len(units['stems'])} 个文件名，作业视图 {len(jobs['steps'])} 步，工作流 {len(workflow['scenarios'])} 个场景（入队 {queued} 个任务），"
          f"已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
