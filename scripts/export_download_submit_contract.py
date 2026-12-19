#!/usr/bin/env python3
"""
从 Python 版导出 qBittorrent 提交编排契约（工单 #55，Rust 重写 P5）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_submit_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_submit

子进程（``-I -B -X utf8`` 隔离）在 127.0.0.1 上起 ``scripts/export_qbittorrent_contract.py`` 的脚本化 WebUI 模拟
服务，让 Python 仓真实的 ``QbittorrentModule.download`` 与 ``confirm_pending_download`` 对它发请求。每组场景在
4.x（Web API 2.9.3）、5.0（2.11.2）与 5.2（2.15.1）三个画像上各跑一遍；5.2 画像的 ``torrents/add`` 返回带
``added_torrent_ids`` 的 JSON（新版 WebUI 的形态），其余画像返回 ``Ok.``。

覆盖：新任务（响应 ID、临时标签轮询、按哈希兜底定位与静默去重）、整包与选集（目标集缺失、取元数据等待与
超时、启动未确认）、添加失败转已有任务、已有任务受理（原样复用、追加选集、手动指定恢复、暂停拒绝、错误态、
追加未确认、"已整理"与系统种子标签刷新）、内容无法读取、无实例、读取内容布局失败（Python 抛出）；待确认核对的
未找到、查询失败、整包确认、暂停任务补选集、状态未知、已有任务受理与拒绝。

输出 ``module.json``：每个场景记录下载器配置、运行时设置覆盖、视频后缀、按顺序执行的调用与参数、每次生成的
临时标签、Python 发出的每个请求与模拟服务的响应、每步返回值（或抛出的异常类名）与 ``time.sleep`` 的等待秒数。
种子字节以 base64 记录；任务哈希由种子 ``info`` 计算。规范化同 ``qbittorrent/``：端口写成 ``<port>``，multipart
分隔符写成 ``<boundary>``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_download_submit_contract.py"
SCRIPTS = Path(__file__).resolve().parent
BASE_PATH = "/usr/bin:/bin"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


qbmock = _load("export_qbittorrent_contract")
_json, _ok_text, _status = qbmock._json, qbmock._ok_text, qbmock._status  # noqa: SLF001


# ---------------------------------------------------------------------------
# 种子夹具
# ---------------------------------------------------------------------------


def _bencode(value: Any) -> bytes:
    """最小 bencode 编码（字典按键排序）。"""
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, str):
        value = value.encode()
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    if isinstance(value, list):
        return b"l" + b"".join(_bencode(v) for v in value) + b"e"
    if isinstance(value, dict):
        items = sorted((k.encode() if isinstance(k, str) else k, v) for k, v in value.items())
        return b"d" + b"".join(_bencode(k) + _bencode(v) for k, v in items) + b"e"
    raise TypeError(type(value))


PIECES = bytes(range(200, 220))
GB = 1073741824

TV_NAME = "Show.S01.1080p.WEB-DL"
TV_FILES = ["Show.S01E01.1080p.WEB-DL.mkv", "Show.S01E02.1080p.WEB-DL.mkv", "Show.S01E03.1080p.WEB-DL.mkv",
            "Subs/Show.S01.zh.ass"]
TV_INFO = {"name": TV_NAME, "piece length": 16384, "pieces": PIECES,
           "files": [{"length": 1, "path": f.split("/")} for f in TV_FILES]}
TV_TORRENT = _bencode({"announce": "https://t.test/announce", "info": TV_INFO})
TV_HASH = hashlib.sha1(_bencode(TV_INFO)).hexdigest()
TV_MAGNET = f"magnet:?xt=urn:btih:{TV_HASH.upper()}&dn={TV_NAME}"

MOVIE_NAME = "Movie.2026.1080p.WEB-DL.mkv"
MOVIE_INFO = {"name": MOVIE_NAME, "length": 1, "piece length": 16384, "pieces": PIECES}
MOVIE_TORRENT = _bencode({"announce": "https://t.test/announce", "info": MOVIE_INFO})
MOVIE_HASH = hashlib.sha1(_bencode(MOVIE_INFO)).hexdigest()

OTHER_HASH = "9" * 40


def _tv_files(priorities: tuple[int, ...] = (1, 1, 1, 1), progress: tuple[float, ...] = (0, 0, 0, 0),
              v5: bool = True) -> list[dict[str, Any]]:
    """电视剧季包在下载器里的文件列表（4.3.5 之前没有 ``index``，库按位置补 ``id``）。"""
    files = []
    for index, name in enumerate(TV_FILES):
        item: dict[str, Any] = {"availability": 0, "is_seed": False, "name": f"{TV_NAME}/{name}",
                                "piece_range": [index, index], "priority": priorities[index],
                                "progress": progress[index], "size": GB if name.endswith(".mkv") else 1024}
        if v5:
            item["index"] = index
        files.append(item)
    return files


def _movie_files(v5: bool = True) -> list[dict[str, Any]]:
    item: dict[str, Any] = {"availability": 1, "is_seed": False, "name": MOVIE_NAME, "piece_range": [0, 0],
                            "priority": 1, "progress": 0, "size": GB}
    if v5:
        item["index"] = 0
    return [item]


def _task(hash_: str, name: str, state: str, tags: str, v5: bool) -> dict[str, Any]:
    return qbmock._torrent(hash_, name, state, tags=tags, progress=0, amount_left=GB, completed=0, v5=v5,  # noqa: SLF001
                           content_path=f"/downloads/tv/{name}", save_path="/downloads/tv")


B64_TV = base64.b64encode(TV_TORRENT).decode()
B64_MOVIE = base64.b64encode(MOVIE_TORRENT).decode()

QB_CONF = {"name": "qb", "type": "qbittorrent", "enabled": True, "default": True,
           "config": {**qbmock.BASE_CONFIG}, "path_mapping": [["/media/downloads", "/downloads"]]}
QB_CONF_FORCE = {**QB_CONF, "config": {**qbmock.BASE_CONFIG, "force_resume": True}}

TAG1 = "MPTAG00001"
TAG2 = "MPTAG00002"
TV_DIR = "/media/downloads/tv"
CONFIRMED_E1 = {"qb": [0]}
CONFIRMED_E1_E2 = {"qb": [0, 1]}


def _dl(content: dict[str, Any], **kwargs: Any) -> list[Any]:
    return ["download", {**content, "download_dir": TV_DIR, "cookie": "uid=1; pass=x", **kwargs}]


def _pending(**kwargs: Any) -> list[Any]:
    return ["confirm_pending_download", kwargs]


TV = {"content_b64": B64_TV}
MOVIE = {"content_b64": B64_MOVIE}
MAGNET = {"content": TV_MAGNET}


def _added(hash_: str, v52: bool) -> dict[str, Any]:
    """``torrents/add`` 的成功响应：5.2 带新任务 ID，旧版为 ``Ok.``。"""
    if v52:
        return _json({"success_count": 1, "failure_count": 0, "pending_count": 0, "added_torrent_ids": [hash_]})
    return _ok_text("Ok.")


def _failed_add(v52: bool) -> dict[str, Any]:
    if v52:
        return _json({"success_count": 0, "failure_count": 1, "pending_count": 0, "added_torrent_ids": []})
    return _ok_text("Fails.")


def _scenarios(v5: bool, v52: bool) -> list[dict[str, Any]]:
    """一个画像上的全部场景；``scripted`` 是按路径排队的应答，排完后回到模拟服务的默认应答。"""
    start = "/api/v2/torrents/start" if v5 else "/api/v2/torrents/resume"
    paused = "stoppedDL" if v5 else "pausedDL"
    new_tv = _task(TV_HASH, TV_NAME, paused, f"MOVIEPILOT, {TAG1}", v5)
    new_movie = _task(MOVIE_HASH, MOVIE_NAME, "downloading", f"MOVIEPILOT, {TAG1}", v5)
    info = "/api/v2/torrents/info"
    files = "/api/v2/torrents/files"
    add = "/api/v2/torrents/add"
    # 初始化时同步未完成文件后缀会先读一次偏好设置
    prefs = "/api/v2/app/preferences"

    def existing(state: str, tags: str = "MOVIEPILOT") -> dict[str, Any]:
        return _task(TV_HASH, TV_NAME, state, tags, v5)

    return [
        {"id": "new_whole_movie", "configs": [QB_CONF_FORCE],
         "profile": {"torrents": [new_movie], "files": {MOVIE_HASH: _movie_files(v5)},
                     "preferences": {"torrent_content_layout": "Subfolder"},
                     "scripted": {add: [_added(MOVIE_HASH, v52)]}},
         "steps": [_dl(MOVIE, category="movie")]},
        {"id": "new_whole_label", "configs": [QB_CONF],
         "profile": {"torrents": [_task(MOVIE_HASH, MOVIE_NAME, "downloading", f"a, , b, {TAG1}", v5)],
                     "scripted": {add: [_added(MOVIE_HASH, v52)]}},
         "steps": [_dl(MOVIE, label="a,,b")]},
        {"id": "new_select_episode", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "preferences": {"torrent_content_layout": "Original"},
                     "scripted": {add: [_added(TV_HASH, v52)]}},
         "steps": [_dl(TV, episodes=[2], custom_words="",
                       episode_selection={"season": 1, "source_season": 1, "episode_map": []})]},
        {"id": "new_select_force", "configs": [QB_CONF_FORCE],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)]}},
         "steps": [_dl(TV, episodes=[1, 3])]},
        {"id": "new_select_missing_episode", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)]}},
         "steps": [_dl(TV, episodes=[2, 5])]},
        {"id": "new_select_delete_failed", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)], "/api/v2/torrents/delete": [_status(409, "x")]}},
         "steps": [_dl(TV, episodes=[7])]},
        {"id": "new_select_metadata_wait", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)], files: [_json([])] * 7}},
         "steps": [_dl(MAGNET, episodes=[1])]},
        {"id": "new_select_metadata_timeout", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: []},
                     "scripted": {add: [_added(TV_HASH, v52)]}},
         "steps": [_dl(MAGNET, episodes=[1])]},
        {"id": "new_select_metadata_stop_failed", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: []},
                     "scripted": {add: [_added(TV_HASH, v52)],
                                  ("/api/v2/torrents/stop" if v5 else "/api/v2/torrents/pause"): [_status(409, "x")]}},
         "steps": [_dl(MAGNET, episodes=[1])]},
        {"id": "new_select_start_failed", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)], start: [_status(409, "x")]}},
         "steps": [_dl(TV, episodes=[2])]},
        {"id": "new_select_priority_failed", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)], "/api/v2/torrents/filePrio": [_status(409, "x")]}},
         "steps": [_dl(TV, episodes=[2])]},
        {"id": "new_tag_poll_silent_dedupe", "configs": [QB_CONF],
         "profile": {"torrents": [existing("uploading", "MOVIEPILOT")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_ok_text("Ok.")]}},
         "steps": [_dl(TV)]},
        {"id": "new_tag_poll_locate_by_hash", "configs": [QB_CONF],
         "profile": {"torrents": [existing(paused, f"MOVIEPILOT,{TAG1}")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_ok_text("Ok.")], info: [_json([])] * 9}},
         "steps": [_dl(TV, episodes=[3])]},
        {"id": "new_not_found", "configs": [QB_CONF],
         "profile": {"torrents": [], "scripted": {add: [_ok_text("Ok.")]}},
         "steps": [_dl(TV)]},
        {"id": "add_failed_no_match", "configs": [QB_CONF],
         "profile": {"torrents": [_task(OTHER_HASH, "Other", "uploading", "MOVIEPILOT", v5)],
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV), _dl(MAGNET)]},
        {"id": "add_failed_query_error", "configs": [QB_CONF],
         "profile": {"torrents": [], "scripted": {add: [_failed_add(v52)], info: [_status(409, "x")]}},
         "steps": [_dl(TV)]},
        {"id": "existing_reused_transferred_tag", "configs": [QB_CONF],
         "profile": {"torrents": [existing("uploading", "MOVIEPILOT, 已整理")],
                     "files": {TV_HASH: _tv_files(progress=(1, 1, 1, 1), v5=v5)},
                     "preferences": {"torrent_content_layout": "NoSubfolder"},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, confirmed_selection=CONFIRMED_E1_E2)]},
        {"id": "existing_append_episode", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading", "other")],
                     "files": {TV_HASH: _tv_files((1, 0, 0, 1), v5=v5)},
                     "scripted": {add: [_failed_add(v52)],
                                  files: [_json(_tv_files((1, 0, 0, 1), v5=v5)),
                                          _json(_tv_files((1, 1, 0, 1), v5=v5))],
                                  info: [_json([existing("downloading", "other")])] * 3
                                  + [_json([existing("downloading", "other, MOVIEPILOT")])]}},
         "steps": [_dl(TV, episodes=[2], confirmed_selection=CONFIRMED_E1)]},
        {"id": "existing_append_unconfirmed", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading")], "files": {TV_HASH: _tv_files((1, 0, 0, 1), v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, episodes=[2])]},
        {"id": "existing_cancelled_target", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading")], "files": {TV_HASH: _tv_files((1, 0, 0, 1), v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, episodes=[2], confirmed_selection=CONFIRMED_E1_E2)]},
        {"id": "existing_paused_rejected", "configs": [QB_CONF],
         "profile": {"torrents": [existing(paused)], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, episodes=[1])]},
        {"id": "existing_paused_user_specified", "configs": [QB_CONF_FORCE],
         "profile": {"torrents": [existing(paused)], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, episodes=[1], user_specified=True)]},
        {"id": "existing_error_state", "configs": [QB_CONF],
         "profile": {"torrents": [existing("missingFiles")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV)]},
        {"id": "existing_tag_unconfirmed", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading", "other")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_failed_add(v52)]}},
         "steps": [_dl(TV, episodes=[1])]},
        {"id": "existing_multi_system_tags", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading", "A")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_failed_add(v52)],
                                  info: [_json([existing("downloading", "A")])] * 3
                                  + [_json([existing("downloading", "A, B, C")])]}},
         "settings": {"TORRENT_TAG": "A, B,C"},
         "steps": [_dl(TV, episodes=[1])]},
        {"id": "unreadable_content", "configs": [QB_CONF],
         "profile": {"torrents": []},
         "steps": [_dl({"content_b64": ""}), _dl({"content": ""}), _dl({"content_b64": base64.b64encode(
             b"<html>login</html>").decode()}), _dl({"content": "https://pt.test/download.php?id=1"}),
             _dl({"content_path": "/nonexistent/contract.torrent"}), _dl({"content_b64": base64.b64encode(
                 b"magnet:?xt=urn:btih:" + TV_HASH.encode()).decode()}, downloader="missing")]},
        {"id": "no_instance", "configs": [QB_CONF],
         "profile": {"torrents": []},
         "steps": [_dl(TV, downloader="missing"), _pending(hashes=[TV_HASH], downloader="missing")]},
        {"id": "layout_error", "configs": [QB_CONF],
         "profile": {"torrents": [new_tv], "files": {TV_HASH: _tv_files(v5=v5)},
                     "scripted": {add: [_added(TV_HASH, v52)], prefs: [_json({}), _status(409, "x")]}},
         "steps": [_dl(TV, episodes=[2])]},
        {"id": "pending_basic", "configs": [QB_CONF_FORCE],
         "profile": {"torrents": [existing("downloading")], "files": {TV_HASH: _tv_files(v5=v5)},
                     "preferences": {"torrent_content_layout": "Subfolder"}},
         "steps": [_pending(hashes=[]), _pending(hashes=[" ", ""]), _pending(hashes=[OTHER_HASH]),
                   _pending(hashes=[f" {TV_HASH.upper()} "]), _pending(hashes=[TV_HASH], downloader="qb")]},
        {"id": "pending_query_error", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading")], "scripted": {info: [_status(409, "x")]}},
         "steps": [_pending(hashes=[TV_HASH])]},
        {"id": "pending_paused_select", "configs": [QB_CONF],
         "profile": {"torrents": [existing(paused)], "files": {TV_HASH: _tv_files(v5=v5)}},
         "steps": [_pending(hashes=[TV_HASH], episodes=[2])]},
        {"id": "pending_paused_confirmed_existing", "configs": [QB_CONF],
         "profile": {"torrents": [existing(paused)], "files": {TV_HASH: _tv_files((1, 0, 0, 1), v5=v5)}},
         "steps": [_pending(hashes=[TV_HASH], episodes=[2], confirmed_selection=CONFIRMED_E1)]},
        {"id": "pending_state_unknown", "configs": [QB_CONF],
         "profile": {"torrents": [existing("")]},
         "steps": [_pending(hashes=[TV_HASH], episodes=[1])]},
        {"id": "pending_running_existing", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading")], "files": {TV_HASH: _tv_files(v5=v5)}},
         "steps": [_pending(hashes=[TV_HASH], episodes=[1, 2])]},
        {"id": "pending_error_rejected", "configs": [QB_CONF],
         "profile": {"torrents": [existing("error")], "files": {TV_HASH: _tv_files(v5=v5)}},
         "steps": [_pending(hashes=[TV_HASH])]},
        {"id": "pending_paused_whole", "configs": [QB_CONF_FORCE],
         "profile": {"torrents": [existing(paused)], "files": {TV_HASH: _tv_files(v5=v5)}},
         "steps": [_pending(hashes=[TV_HASH])]},
        {"id": "pending_layout_error", "configs": [QB_CONF],
         "profile": {"torrents": [existing("downloading")], "scripted": {prefs: [_json({}), _status(409, "x")]}},
         "steps": [_pending(hashes=[TV_HASH])]},
    ]


PROFILES = {
    "v4": (qbmock.PROFILE_V4, False, False),
    "v50": (qbmock.PROFILE_V50, True, False),
    "v52": (qbmock.PROFILE_V52, True, True),
}


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------


def _invoke(module: Any, name: str, kwargs: dict[str, Any]) -> Any:
    from app.domain import torrent as torrent_rules  # noqa: PLC0415

    args = dict(kwargs)
    episodes = set(args["episodes"]) if args.get("episodes") is not None else None
    selection = None
    if args.get("episode_selection") is not None:
        raw = args["episode_selection"]
        selection = torrent_rules.EpisodeSelection(
            season=raw["season"], source_season=raw.get("source_season"),
            episode_map=tuple(tuple(pair) for pair in raw.get("episode_map") or ()))
    confirmed = None
    if args.get("confirmed_selection") is not None:
        confirmed = torrent_rules.ConfirmedSelection(downloaders=tuple(
            (key, frozenset(value)) for key, value in sorted(args["confirmed_selection"].items())))
    common = {"downloader": args.get("downloader"), "episodes": episodes, "custom_words": args.get("custom_words"),
              "episode_selection": selection, "confirmed_selection": confirmed,
              "user_specified": args.get("user_specified", False)}
    if name == "download":
        if "content_b64" in args:
            content: Any = base64.b64decode(args["content_b64"])
        elif "content_path" in args:
            content = Path(args["content_path"])
        else:
            content = args["content"]
        return module.download(content=content, download_dir=Path(args["download_dir"]), cookie=args.get("cookie"),
                               category=args.get("category"), label=args.get("label"), **common)
    return module.confirm_pending_download(hashes=list(args["hashes"]), **common)


def child_module(_payload: dict[str, Any]) -> list[dict[str, Any]]:
    import app.foundation.text as text_tools  # noqa: PLC0415
    import app.modules._base.downloader as base_pkg  # noqa: PLC0415
    import app.modules.qbittorrent as module_pkg  # noqa: PLC0415
    import app.runtime.settings as settings_mod  # noqa: PLC0415
    from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
    from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415

    original_setting = settings_mod.get_runtime_setting
    original_random = text_tools.random_string
    out = []
    for profile_name, (base_profile, v5, v52) in PROFILES.items():
        for scenario in _scenarios(v5, v52):
            profile = {**base_profile, **scenario["profile"]}
            recorder = qbmock._Recorder()  # noqa: SLF001
            sleeps: list[float] = []
            qbmock._patch_sleep(sleeps)  # noqa: SLF001
            server, port = qbmock._start_mock(profile, recorder)  # noqa: SLF001
            closed = qbmock._closed_port()  # noqa: SLF001
            overrides = scenario.get("settings") or {}
            tags: list[str] = []

            def _setting(key: str, default: Any = None, _overrides: dict[str, Any] = overrides) -> Any:
                if key in _overrides:
                    return _overrides[key]
                return original_setting(key, default)

            def _random(length: int = 16, _tags: list[str] = tags) -> str:
                tag = f"MPTAG{len(_tags) + 1:05d}"[:length]
                _tags.append(tag)
                return tag

            module_pkg.get_runtime_setting = _setting
            base_pkg.get_runtime_setting = _setting
            text_tools.random_string = _random
            try:
                configs = qbmock._substitute(scenario["configs"], port, closed)  # noqa: SLF001
                configure_service_config_reader(lambda _key, _configs=configs: _configs)
                module = QbittorrentModule()
                module.init_module()
                steps = []
                for index, (name, kwargs) in enumerate(scenario["steps"]):
                    recorder.step = index
                    try:
                        steps.append({"call": name, "args": kwargs,
                                      "result": qbmock._jsonable(_invoke(module, name, kwargs))})  # noqa: SLF001
                    except Exception as exc:  # noqa: BLE001
                        steps.append({"call": name, "args": kwargs, "raised": type(exc).__name__})
                module.stop()
                record = {
                    "id": f"{profile_name}/{scenario['id']}",
                    "configs": scenario["configs"],
                    "settings": overrides,
                    "torrent_tag": _setting("TORRENT_TAG"),
                    "media_extensions": [str(e).lower() for e in _setting("RMT_MEDIAEXT", [])],
                    "profile": {k: v for k, v in profile.items() if k in ("app_version", "api_version", "cookie_name")},
                    "tags": tags,
                    "steps": steps,
                    "exchanges": recorder.exchanges,
                    "sleeps": sleeps,
                }
                out.append(qbmock._normalize(record, port, closed))  # noqa: SLF001
            finally:
                module_pkg.get_runtime_setting = original_setting
                base_pkg.get_runtime_setting = original_setting
                text_tools.random_string = original_random
                server.shutdown()
                server.server_close()
    return out


CHILDREN = {"module": child_module}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpsubmit-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": "UTC", "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input="{}", env=env, cwd=tmp, capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        sys.path.insert(0, python_repo)
        sys.stdin.read()
        result = CHILDREN[args.child]({})
        # 日志会写到标准输出；最后一行只放 ASCII JSON。
        sys.stdout = sys.__stdout__
        print(json.dumps(result))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    module = _run_child("module", python_repo)
    normalization = {
        "port": "模拟服务端口写成 <port>，关闭端口写成 <closed_port>",
        "boundary": "multipart 分隔符写成 <boundary>",
        "request_headers": list(qbmock.RECORDED_REQUEST_HEADERS),
        "credentials": {"username": qbmock.USERNAME, "password": qbmock.PASSWORD},
    }
    meta = qbmock._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "count": len(module), "profiles": sorted(PROFILES),
        "exchanges": sum(len(s["exchanges"]) for s in module),
        "torrents": {"tv": {"hash": TV_HASH, "files": TV_FILES}, "movie": {"hash": MOVIE_HASH}},
        "normalization": normalization})
    qbmock._write(output / "module.json", {"meta": meta, "scenarios": module})  # noqa: SLF001
    print(f"{len(module)} 个场景（{meta['exchanges']} 次请求）已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
