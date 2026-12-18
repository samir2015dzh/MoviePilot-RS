#!/usr/bin/env python3
"""
从 Python 版导出 qBittorrent 客户端契约（工单 #37，Rust 重写 P3）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 qBittorrent：

    /path/to/MoviePilot/.venv/bin/python scripts/export_qbittorrent_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/qbittorrent

子进程（``-I -B -X utf8`` 隔离，环境变量只保留必需项）在 127.0.0.1 上起一个脚本化的 qBittorrent WebUI
模拟服务，让 Python 仓真实的 ``app.modules.qbittorrent``（``Qbittorrent`` 封装、``QbittorrentModule``）与
``qbittorrentapi`` 对它发请求。模拟服务按场景模拟 4.x（Web API 2.9.3）、5.0（2.11.2）与 5.2（2.15.1）
三种返回形态、登录失败、会话过期、5xx 重试与不可达端口。凭据全部是固定的假值。

输出：

- ``scenarios.json``：客户端封装场景。每个场景记录构造参数、模拟服务画像、按顺序执行的调用与参数、
  Python 发出的每个请求（方法、路径、查询、相关请求头、正文）和模拟服务的响应、每步返回值（或抛出的
  异常类名）、``time.sleep`` 的等待秒数。
- ``module.json``：``QbittorrentModule`` 场景（列表投影、整理准入、文件投影、统计、标签与属性修改）。
- ``units.json``：不发请求的纯函数样例（地址解析、站点 Cookie 拆分、状态归一、查询状态归一、
  路径映射、容量与时长格式化、添加响应解析）。

规范化：模拟服务端口写成 ``<port>``（``Host`` 头、``QBT_SID_<port>`` Cookie 名、构造参数），关闭端口写成
``<closed_port>``；multipart 分隔符写成 ``<boundary>``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_qbittorrent_contract.py"
BASE_PATH = "/usr/bin:/bin"
USERNAME = "admin"
PASSWORD = "test-password"
APIKEY = "qbt_test-api-key-0000"

# 关心的请求头：其余（User-Agent、Accept、Accept-Encoding、Connection）属于 HTTP 库实现细节，不参与对拍。
RECORDED_REQUEST_HEADERS = ("Host", "Authorization", "Cookie", "Content-Type", "Content-Length")

H1 = "1111111111111111111111111111111111111111"
H2 = "2222222222222222222222222222222222222222"
H3 = "3333333333333333333333333333333333333333"
H4 = "4444444444444444444444444444444444444444"
H5 = "5555555555555555555555555555555555555555"
HV2 = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd"

# 最小的合法种子文件字节（含一个非 UTF-8 字节，验证 multipart 原样传输二进制）。
TORRENT_BYTES = b"d8:announce15:http://t.test/a4:infod6:lengthi1e4:name5:a.mkv12:piece lengthi16384e6:pieces20:" + bytes(
    range(236, 256)
) + b"ee"


def _torrent(hash_: str, name: str, state: str, *, tags: str = "MOVIEPILOT", progress: float = 1.0, amount_left: int = 0,
             v5: bool = False, **extra: Any) -> dict[str, Any]:
    """构造一条接近真实 qBittorrent 返回的任务记录。"""
    item: dict[str, Any] = {
        "added_on": 1765000000,
        "amount_left": amount_left,
        "category": extra.pop("category", ""),
        "completed": extra.pop("completed", 1073741824),
        "content_path": extra.pop("content_path", f"/downloads/{name}"),
        "dl_limit": extra.pop("dl_limit", 0),
        "dlspeed": extra.pop("dlspeed", 0),
        "hash": hash_,
        "infohash_v1": extra.pop("infohash_v1", hash_),
        "infohash_v2": extra.pop("infohash_v2", ""),
        "name": name,
        "progress": progress,
        "ratio_limit": extra.pop("ratio_limit", -2),
        "save_path": extra.pop("save_path", "/downloads"),
        "seeding_time_limit": extra.pop("seeding_time_limit", -2),
        "size": extra.pop("size", 1073741824),
        "state": state,
        "tags": tags,
        "total_size": extra.pop("total_size", 1073741824),
        "up_limit": extra.pop("up_limit", 0),
        "upspeed": extra.pop("upspeed", 0),
    }
    if v5:
        item["reannounce"] = 1200
        item["private"] = False
    item.update(extra)
    return item


V4_TORRENTS = [
    _torrent(H1, "The.Show.S01E01.1080p.WEB-DL.H264-GRP.mkv", "pausedUP", tags="MOVIEPILOT, TV",
             content_path="/downloads/The.Show.S01E01.1080p.WEB-DL.H264-GRP.mkv"),
    _torrent(H2, "Movie.Title.2024.2160p.BluRay.x265-GRP", "downloading", progress=0.4, amount_left=644245094,
             completed=429496730, dlspeed=1572864, upspeed=10240, dl_limit=2097152, up_limit=524288,
             category="movie", ratio_limit=2.5, seeding_time_limit=1440),
    _torrent(H3, "Another.Show.S02.1080p.WEB-DL", "stalledUP", tags="MOVIEPILOT,已整理"),
    _torrent(H4, "Untagged.Release.2023.1080p", "uploading", tags=""),
    _torrent(H5, "Checking.Show.S03E05.1080p", "checkingUP", tags="MOVIEPILOT"),
]

V5_TORRENTS = [
    _torrent(H1, "The.Show.S01E01.1080p.WEB-DL.H264-GRP.mkv", "stoppedUP", tags="MOVIEPILOT, TV", v5=True,
             content_path="/downloads/The.Show.S01E01.1080p.WEB-DL.H264-GRP.mkv"),
    _torrent(H2, "Movie.Title.2024.2160p.BluRay.x265-GRP", "stoppedDL", progress=0.4, amount_left=644245094,
             completed=429496730, v5=True, category="movie"),
    _torrent(H3, "Another.Show.S02.1080p.WEB-DL", "forcedUP", tags="MOVIEPILOT", v5=True, infohash_v2=HV2,
             total_size=3221225472, size=2147483648, completed=2147483648,
             content_path="/downloads/Another.Show.S02.1080p.WEB-DL"),
    _torrent(H4, "Metadata.Pending", "metaDL", progress=0, amount_left=0, completed=0, total_size=0, size=0,
             tags="MOVIEPILOT", v5=True, content_path=""),
]

V4_FILES = {
    H1: [
        {"availability": 1, "is_seed": True, "name": "The.Show.S01E01.1080p.WEB-DL.H264-GRP.mkv",
         "piece_range": [0, 63], "priority": 1, "progress": 1, "size": 1073741824},
    ],
}

V5_FILES = {
    H3: [
        {"availability": 1, "index": 0, "is_seed": False, "name": "Another.Show.S02.1080p.WEB-DL/S02E01.mkv",
         "piece_range": [0, 63], "priority": 1, "progress": 1, "size": 1073741824},
        {"availability": 1, "index": 1, "is_seed": False, "name": "Another.Show.S02.1080p.WEB-DL/S02E02.mkv",
         "piece_range": [64, 127], "priority": 0, "progress": 0.25, "size": 1073741824},
        {"availability": 1, "index": 2, "is_seed": False, "name": "Another.Show.S02.1080p.WEB-DL/sample.txt",
         "piece_range": [128, 128], "priority": 1, "progress": 0, "size": 0},
    ],
}

TRANSFER_INFO = {
    "connection_status": "connected", "dht_nodes": 312, "dl_info_data": 987654321012, "dl_info_speed": 1572864,
    "dl_rate_limit": 0, "up_info_data": 123456789012, "up_info_speed": 10240, "up_rate_limit": 0,
}

TRACKERS = [
    {"msg": "", "num_downloaded": -1, "num_leeches": -1, "num_peers": 0, "num_seeds": -1, "status": 0,
     "tier": -1, "url": "** [DHT] **"},
    {"msg": "", "num_downloaded": 12, "num_leeches": 1, "num_peers": 3, "num_seeds": 20, "status": 2,
     "tier": 0, "url": "https://tracker.example.test/announce?passkey=fake-passkey"},
    {"msg": "", "num_downloaded": 0, "num_leeches": 0, "num_peers": 0, "num_seeds": 0, "status": 4,
     "tier": 1, "url": ""},
]

PROFILE_V4 = {"app_version": "v4.6.7", "api_version": "2.9.3", "cookie_name": "SID", "torrents": V4_TORRENTS,
              "files": V4_FILES}
PROFILE_V50 = {"app_version": "v5.0.5", "api_version": "2.11.2", "cookie_name": "SID", "torrents": V5_TORRENTS,
               "files": V5_FILES}
PROFILE_V52 = {"app_version": "v5.2.1", "api_version": "2.15.1", "cookie_name": "QBT_SID_<port>",
               "torrents": V5_TORRENTS, "files": V5_FILES, "login_fail": "401"}

BASE_CONFIG = {"host": "http://127.0.0.1:<port>", "username": USERNAME, "password": PASSWORD}


def _s(name: str, profile: dict[str, Any], steps: list[list[Any]], config: dict[str, Any] | None = None,
       **profile_overrides: Any) -> dict[str, Any]:
    """组装一个场景定义。"""
    return {"id": name, "config": dict(BASE_CONFIG if config is None else config),
            "profile": {**profile, **profile_overrides}, "steps": steps}


def _ok_text(body: str = "Ok.") -> dict[str, Any]:
    return {"status": 200, "type": "text", "body": body}


def _json(body: Any, status: int = 200) -> dict[str, Any]:
    return {"status": status, "type": "json", "body": body}


def _status(status: int, body: str = "") -> dict[str, Any]:
    return {"status": status, "type": "text", "body": body}


SCENARIOS: list[dict[str, Any]] = [
    # ---- 登录与会话 ----
    _s("login_v4_sync_suffix", PROFILE_V4, [
        ["is_inactive", {}],
        ["transfer_info", {}],
        ["get_speed_limit", {}],
        ["get_content_layout", {}],
    ], preferences={"incomplete_files_ext": False, "torrent_content_layout": "Subfolder"}),
    _s("login_v50_suffix_already_on", PROFILE_V50, [
        ["is_inactive", {}],
        ["get_content_layout", {}],
    ], preferences={"incomplete_files_ext": True}),
    _s("login_v52_disable_suffix", PROFILE_V52, [
        ["get_torrents", {"status": "completed"}],
    ], config={**BASE_CONFIG, "incomplete_files_ext": False}, preferences={"incomplete_files_ext": True}),
    _s("login_failed_text", PROFILE_V4, [
        ["is_inactive", {}],
        ["get_torrents", {}],
        ["get_completed_torrents", {}],
        ["get_downloading_torrents", {}],
        ["add_torrent", {"content": "magnet:?xt=urn:btih:" + H1}],
        ["start_torrents", {"ids": H1}],
        ["delete_torrents", {"delete_file": True, "ids": H1}],
        ["get_files", {"tid": H1}],
        ["transfer_info", {}],
        ["get_speed_limit", {}],
        ["get_trackers", {"hash_string": H1}],
        ["get_content_layout", {}],
        ["torrents_set_force_start", {"ids": H1}],
        ["delete_torrents_tag", {"ids": H1, "tag": "tmp"}],
    ], config={**BASE_CONFIG, "password": "wrong-password"}),
    _s("login_failed_401", PROFILE_V52, [["is_inactive", {}]], config={**BASE_CONFIG, "password": "wrong-password"}),
    _s("login_banned_403", PROFILE_V4, [["is_inactive", {}]], login_fail="403"),
    _s("login_server_error", PROFILE_V4, [["is_inactive", {}]], scripted={"/api/v2/auth/login": [
        _status(500, "boom"), _status(502, "bad gateway")]}),
    _s("unreachable_host", PROFILE_V4, [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["is_inactive", {}],
        ["get_torrents", {}],
    ], config={**BASE_CONFIG, "host": "http://127.0.0.1:<closed_port>"}),
    _s("missing_host", PROFILE_V4, [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["get_torrents", {}],
        ["is_force_resume", {}],
    ], config={"host": "", "username": USERNAME, "password": PASSWORD, "force_resume": True}),
    _s("invalid_port_raises", PROFILE_V4, [], config={"host": "http://127.0.0.1:not-a-port", "username": USERNAME}),
    _s("apikey_ok", PROFILE_V52, [
        ["get_torrents", {"ids": [H1, H3]}],
    ], config={"host": "http://127.0.0.1:<port>", "apikey": "  " + APIKEY + "  "}, apikey=APIKEY,
        preferences={"incomplete_files_ext": True}),
    _s("apikey_rejected", PROFILE_V52, [["is_inactive", {}]],
       config={"host": "http://127.0.0.1:<port>", "apikey": "qbt_wrong-key"}, apikey=APIKEY),
    _s("host_without_scheme_with_port", PROFILE_V4, [
        ["get_torrents", {"status": "downloading"}],
    ], config={"host": "127.0.0.1", "port": "<port:int>", "username": USERNAME, "password": PASSWORD},
        preferences={"incomplete_files_ext": True}),
    _s("host_without_scheme_parsed_port", PROFILE_V4, [
        ["is_inactive", {}],
    ], config={"host": "127.0.0.1:<port>/", "username": USERNAME, "password": PASSWORD},
        preferences={"incomplete_files_ext": True}),
    _s("session_expired_relogin", PROFILE_V4, [
        ["get_torrents", {"ids": H1}],
        ["stop_torrents", {"ids": [H1, H2]}],
    ], expire_sessions_before=["/api/v2/torrents/info", "/api/v2/torrents/pause"],
        preferences={"incomplete_files_ext": True}),
    _s("server_error_retry_then_ok", PROFILE_V50, [
        ["get_torrents", {"status": "downloading"}],
    ], scripted={"/api/v2/torrents/info": [_status(500, "Internal Server Error")]},
        preferences={"incomplete_files_ext": True}),
    _s("server_error_twice", PROFILE_V50, [
        ["get_torrents", {"status": "downloading"}],
        ["get_downloading_torrents", {}],
    ], scripted={"/api/v2/torrents/info": [_status(503, "busy"), _status(500, "busy")]},
        preferences={"incomplete_files_ext": True}),
    _s("invalid_json_response", PROFILE_V4, [
        ["get_torrents", {}],
        ["transfer_info", {}],
        ["get_speed_limit", {}],
    ], scripted={"/api/v2/torrents/info": [_ok_text("not json")], "/api/v2/transfer/info": [_ok_text("<html>")],
                 "/api/v2/transfer/downloadLimit": [_ok_text("unlimited")]},
        preferences={"incomplete_files_ext": True}),

    # ---- 查询 ----
    _s("queries_v4", PROFILE_V4, [
        ["get_torrents", {}],
        ["get_torrents", {"ids": H1}],
        ["get_torrents", {"ids": [H1, H2]}],
        ["get_torrents", {"ids": []}],
        ["get_torrents", {"tags": "MOVIEPILOT, TV"}],
        ["get_torrents", {"tags": ["MOVIEPILOT"]}],
        ["get_torrents", {"tags": ["MOVIEPILOT", " TV"]}],
        ["get_torrents", {"status": "paused"}],
        ["get_torrents", {"status": "resumed"}],
        ["get_completed_torrents", {}],
        ["get_completed_torrents", {"tags": "MOVIEPILOT"}],
        ["get_downloading_torrents", {"tags": "MOVIEPILOT"}],
        ["get_downloading_torrents", {"ids": [H2]}],
    ], preferences={"incomplete_files_ext": True}),
    _s("queries_v5", PROFILE_V50, [
        ["get_torrents", {"status": "paused"}],
        ["get_torrents", {"status": "stopped"}],
        ["get_torrents", {"status": "running"}],
        ["get_completed_torrents", {}],
        ["get_downloading_torrents", {}],
    ], preferences={"incomplete_files_ext": True}),
    _s("query_tags_missing_field", PROFILE_V4, [
        ["get_torrents", {"tags": "MOVIEPILOT"}],
        ["get_completed_torrents", {"tags": "MOVIEPILOT"}],
    ], torrents=[{"hash": H1, "name": "no-tags", "state": "uploading", "progress": 1}],
        preferences={"incomplete_files_ext": True}),

    # ---- 控制 ----
    _s("control_v4", PROFILE_V4, [
        ["start_torrents", {"ids": H1}],
        ["stop_torrents", {"ids": [H1, H2]}],
        ["delete_torrents", {"delete_file": True, "ids": H1}],
        ["delete_torrents", {"delete_file": None, "ids": [H2, H3]}],
        ["delete_torrents", {"delete_file": True, "ids": []}],
        ["recheck_torrents", {"ids": H1}],
        ["set_torrents_tag", {"ids": H1, "tags": ["已整理", "TV"]}],
        ["remove_torrents_tag", {"ids": [H1], "tag": "已整理"}],
        ["torrents_set_force_start", {"ids": H1}],
        ["is_force_resume", {}],
        ["set_torrent_category", {"hash_string": H1, "category": "tv"}],
        ["set_torrent_category", {"hash_string": H1, "category": None}],
        ["set_torrent_category", {"hash_string": "", "category": "tv"}],
        ["set_torrent_location", {"hash_string": H1, "location": "/media/新目录"}],
        ["set_torrent_location", {"hash_string": H1, "location": ""}],
        ["update_tracker", {"hash_string": H1, "tracker_list": ["https://a.test/announce", "udp://b.test:80"]}],
        ["get_trackers", {"hash_string": H1}],
        ["get_trackers", {"hash_string": ""}],
        ["change_torrent", {"hash_string": H1, "upload_limit": 512, "download_limit": 1.5}],
        ["change_torrent", {"hash_string": H1, "ratio_limit": 1.256, "seeding_time_limit": 0}],
        ["change_torrent", {"hash_string": H1, "ratio_limit": 2, "seeding_time_limit": 60}],
        ["change_torrent", {"hash_string": H1, "seeding_time_limit": 120}],
        ["change_torrent", {"hash_string": H1}],
        ["change_torrent", {"hash_string": ""}],
        ["set_speed_limit", {"download_limit": 1024.5, "upload_limit": None}],
        ["get_speed_limit", {}],
        ["transfer_info", {}],
        ["set_files", {"torrent_hash": H1, "file_ids": [0, 2, 5], "priority": 0}],
        ["set_files", {"torrent_hash": H1, "file_ids": [], "priority": 1}],
        ["set_files", {"torrent_hash": "", "file_ids": [1], "priority": 1}],
        ["get_content_layout", {}],
    ], config={**BASE_CONFIG, "force_resume": True}, preferences={"incomplete_files_ext": True},
        transfer_limits={"download": 2097152, "upload": 0}),
    _s("control_v5", PROFILE_V50, [
        ["start_torrents", {"ids": [H1, H2]}],
        ["stop_torrents", {"ids": H1}],
        ["torrents_set_force_start", {"ids": H1}],
        ["set_speed_limit", {"download_limit": 0, "upload_limit": 300}],
        ["get_speed_limit", {}],
    ], preferences={"incomplete_files_ext": True}, transfer_limits={"download": 0, "upload": 307200}),
    _s("control_errors", PROFILE_V50, [
        ["start_torrents", {"ids": H1}],
        ["set_torrent_location", {"hash_string": H1, "location": "/readonly"}],
        ["set_torrent_category", {"hash_string": H1, "category": "missing"}],
        ["get_trackers", {"hash_string": H1}],
        ["get_speed_limit", {}],
        ["get_content_layout", {}],
    ], preferences={"incomplete_files_ext": True}, scripted={
        "/api/v2/torrents/start": [_status(404, "")],
        "/api/v2/torrents/setLocation": [_status(409, "Cannot create directory")],
        "/api/v2/torrents/setCategory": [_status(409, "Incorrect category name")],
        "/api/v2/torrents/trackers": [_status(404, "Not Found")],
        "/api/v2/transfer/downloadLimit": [_status(400, "")],
        "/api/v2/app/preferences": [_json({"incomplete_files_ext": True}), _status(403, "Forbidden"),
                                    _status(403, "Forbidden")],
    }),

    # ---- 添加 ----
    _s("add_v4_url_cookie_legacy", PROFILE_V4, [
        ["add_torrent", {"content": "https://pt.example.test/download.php?id=1&passkey=fake",
                         "cookie": "uid=1; pass=fake-cookie", "tag": ["MOVIEPILOT", "tmpTag0001"],
                         "download_dir": "/downloads/电视剧", "category": "tv", "is_paused": False}],
        ["add_torrent", {"content": "magnet:?xt=urn:btih:" + H2 + "&dn=Movie Title", "cookie": "uid=1",
                         "tag": "MOVIEPILOT", "is_paused": True}],
    ], preferences={"incomplete_files_ext": True}),
    _s("add_v4_file_options", PROFILE_V4, [
        ["add_torrent", {"content_b64": base64.b64encode(TORRENT_BYTES).decode(), "is_paused": True,
                         "download_dir": "/downloads", "tag": ["a", "b"], "category": "movie",
                         "ignore_category_check": False, "is_skip_checking": True}],
        ["add_torrent", {"content_b64": base64.b64encode(TORRENT_BYTES).decode(), "category": "movie",
                         "ignore_category_check": False, "upload_limit": 1048576, "download_limit": 2097152,
                         "content_layout": "Subfolder", "rename": "重命名", "ratio_limit": 1.5,
                         "seeding_time_limit": 60, "seedMode": False}],
        ["add_torrent", {"content": "https://pt.example.test/dl?id=2", "is_root_folder": True}],
        ["add_torrent", {"content": ""}],
    ], config={**BASE_CONFIG, "category": True, "sequentail": True, "first_last_piece": True},
        preferences={"incomplete_files_ext": True},
        scripted={"/api/v2/torrents/add": [_ok_text("Ok."), _ok_text("Fails."), _ok_text("Ok.")]}),
    _s("add_v50_root_folder_conversion", PROFILE_V50, [
        ["add_torrent", {"content": "https://pt.example.test/dl?id=3", "is_root_folder": False,
                         "category": "tv", "ignore_category_check": False}],
    ], preferences={"incomplete_files_ext": True}),
    _s("add_v52_cookie_api_json", PROFILE_V52, [
        ["add_torrent", {"content": "https://PT.Example.test:8443/download.php?id=9",
                         "cookie": "uid=1; pass=\"quoted\\073value\"; $Path=/; c_secure_login=fake",
                         "tag": ["MOVIEPILOT", "tmpTag0002"], "is_paused": True}],
        ["add_torrent", {"content": "https://pt.example.test/download.php?id=10", "cookie": "flagonly",
                         "tag": "tmp"}],
        ["add_torrent", {"content": "magnet:?xt=urn:btih:" + H4, "cookie": "uid=1"}],
        ["add_torrent", {"content_b64": base64.b64encode(TORRENT_BYTES).decode()}],
        ["add_torrent", {"content": "https://pt.example.test/download.php?id=11"}],
    ], preferences={"incomplete_files_ext": True},
        cookies=[{"domain": "pt.example.test", "path": "/", "name": "uid", "value": "old", "expirationDate": 1800000000},
                 {"domain": "other.test", "path": "", "name": "keep", "value": "1"},
                 {"domain": "", "path": "/", "name": "nodomain", "value": "x"},
                 {"domain": "pt.example.test", "path": "/", "name": "empty", "value": ""}],
        scripted={"/api/v2/torrents/add": [
            _json({"success_count": 1, "failure_count": 0, "pending_count": 0, "added_torrent_ids": [H1, ""]}),
            _json({"success_count": 0, "failure_count": 0, "pending_count": 1, "added_torrent_ids": []}),
            _json({"success_count": 0, "failure_count": 1, "pending_count": 0, "added_torrent_ids": []}),
            _status(415, "Torrent file is not valid"),
            _status(409, "Torrent already exists"),
        ]}),

    # ---- 标签定位与清理 ----
    _s("tag_cleanup_first_try", PROFILE_V4, [
        ["delete_torrents_tag", {"ids": H1, "tag": "tmpTag0001"}],
        ["delete_torrents_tag", {"ids": None, "tag": ["tmpTag0001", "x"]}],
        ["delete_torrents_tag", {"ids": [H1.upper(), H2], "tag": "MOVIEPILOT,tmpTag0001"}],
    ], preferences={"incomplete_files_ext": True}, torrents=[
        _torrent(H1, "a", "pausedDL", tags="MOVIEPILOT"), _torrent(H2, "b", "pausedDL", tags="")]),
    _s("tag_cleanup_retry", PROFILE_V50, [
        ["delete_torrents_tag", {"ids": H1, "tag": "tmpTag0001"}],
    ], preferences={"incomplete_files_ext": True}, scripted={"/api/v2/torrents/info": [
        _json([]),
        _json([_torrent(H1, "a", "stoppedDL", tags="MOVIEPILOT, tmpTag0001", v5=True)]),
        _json([_torrent(H1, "a", "stoppedDL", tags="MOVIEPILOT", v5=True)]),
    ]}),
    _s("tag_cleanup_unconfirmed", PROFILE_V50, [
        ["delete_torrents_tag", {"ids": H1, "tag": "tmpTag0001"}],
    ], preferences={"incomplete_files_ext": True}, torrents=[]),
    _s("tag_lookup_found", PROFILE_V4, [
        ["get_torrent_id_by_tag", {"tags": "tmpTag0003"}],
    ], preferences={"incomplete_files_ext": True}, scripted={"/api/v2/torrents/info": [
        _json([_torrent(H2, "b", "downloading", tags="MOVIEPILOT")]),
        _json([_torrent(H1, "a", "pausedDL", tags="MOVIEPILOT,tmpTag0003")]),
        _json([_torrent(H1, "a", "pausedDL", tags="MOVIEPILOT")]),
    ]}),
    _s("tag_lookup_timeout", PROFILE_V4, [
        ["get_torrent_id_by_tag", {"tags": ["tmpTag0004"], "status": "paused"}],
    ], preferences={"incomplete_files_ext": True}, torrents=[]),

    # ---- 文件 ----
    _s("files_v4_v5", PROFILE_V4, [
        ["get_files", {"tid": H1}],
        ["get_files", {"tid": H3, "retry": 3, "interval": 0.5}],
        ["get_files", {"tid": H2, "retry": 2, "interval": 0}],
        ["get_files", {"tid": H4, "retry": 0}],
    ], preferences={"incomplete_files_ext": True}, scripted={"/api/v2/torrents/files": [
        _json(V4_FILES[H1]),
        _json([]), _status(409, "Metadata not ready"), _json(V5_FILES[H3]),
        _json([]), _json([]),
        _status(404, ""),
    ]}),
]


def _m(name: str, configs: list[dict[str, Any]], steps: list[list[Any]], profile: dict[str, Any],
       settings: dict[str, Any] | None = None, **profile_overrides: Any) -> dict[str, Any]:
    """组装一个模块场景定义。"""
    return {"id": name, "configs": configs, "settings": settings or {}, "profile": {**profile, **profile_overrides},
            "steps": steps}


QB_CONF = {"name": "qb", "type": "qbittorrent", "enabled": True, "default": True,
           "config": {**BASE_CONFIG}, "path_mapping": [["/media/downloads", "/downloads"]]}
QB_CONF_FORCE = {**QB_CONF, "config": {**BASE_CONFIG, "force_resume": True}}

MODULE_SCENARIOS: list[dict[str, Any]] = [
    _m("module_list_v4", [QB_CONF], [
        ["list_torrents", {}],
        ["list_torrents", {"status": "downloading"}],
        ["list_torrents", {"status": "下载中"}],
        ["list_torrents", {"status": "completed"}],
        ["list_torrents", {"status": "paused"}],
        ["list_torrents", {"status": "transfer"}],
        ["list_torrents", {"hashs": [H1, H2]}],
        ["list_torrents", {"include_all_tags": True}],
        ["list_torrents", {"downloader": "missing"}],
        ["list_torrents", {"downloader": "qb", "status": "unknown-status"}],
    ], PROFILE_V4, preferences={"incomplete_files_ext": True}),
    _m("module_list_v5_transfer_admission", [QB_CONF], [
        ["list_torrents", {"status": "transfer"}],
        ["list_torrents", {"status": "可转移"}],
        ["list_torrents", {"status": "seeding"}],
    ], PROFILE_V50, preferences={"incomplete_files_ext": True}, scripted={"/api/v2/torrents/files": [
        _json(V5_FILES[H3]), _status(500, "x"), _status(500, "x")]}),
    _m("module_misc", [QB_CONF_FORCE, {**QB_CONF, "name": "disabled", "enabled": False, "default": False}], [
        ["torrent_files", {"tid": H3}],
        ["torrent_files", {"tid": H1, "downloader": "disabled"}],
        ["downloader_info", {}],
        ["downloader_info", {"downloader": "qb"}],
        ["remove_torrents", {"hashs": H1}],
        ["set_torrents_tag", {"hashs": [H1], "tags": ["TV"]}],
        ["start_torrents", {"hashs": H1}],
        ["stop_torrents", {"hashs": H1}],
        ["update_torrent", {"hash_string": H1, "download_limit": 100, "tracker_list": ["https://t.test/a"],
                            "save_path": "/media/downloads/tv", "category": "", "ratio_limit": 1.0}],
        ["update_torrent", {"hash_string": H1}],
        ["get_torrent_trackers", {"hash_string": H1}],
        ["get_torrent_trackers", {"hash_string": H1, "downloader": "qb"}],
        ["transfer_completed", {"hashs": H3}],
        ["test", {}],
    ], PROFILE_V50, preferences={"incomplete_files_ext": True}),
    _m("module_no_tag_setting", [QB_CONF], [
        ["list_torrents", {}],
    ], PROFILE_V4, settings={"TORRENT_TAG": ""}, preferences={"incomplete_files_ext": True}),
]

# 纯函数样例
PARSE_ADDRESS_CASES = [
    "http://127.0.0.1:8080", "https://qb.example.test", "qb.example.test:9090/", "qb.example.test",
    "http://qb.example.test:8080/", "https://qb.example.test:443/qb", "HTTP://QB:1", "",
    "http://[::1]:8080", "a:b:c:d", "qb:+8_0", "httpx://host:80",
]
SITE_COOKIE_CASES = [
    ("https://pt.example.test/download.php?id=1", "uid=1; pass=abc"),
    ("https://PT.Example.TEST:8443/x", "a=1;b=2;a=3"),
    ("http://user:pw@host.test/x", "  spaced = value ; other=\"q\\\"t\" "),
    ("https://pt.example.test/", "uid=1; flag"),
    ("https://pt.example.test/", "uid=1; Secure; HttpOnly; path=/x; expires=Wed, 09 Jun 2021 10:18:14 GMT"),
    ("https://pt.example.test/", "path=/; uid=1"),
    ("https://pt.example.test/", "$Version=1; uid=1; $Path=/"),
    ("https://pt.example.test/", "uid=1; $Foo=bar"),
    ("https://pt.example.test/", "a/b=1"),
    ("https://pt.example.test/", "a=\"\\012x\""),
    ("https://pt.example.test/", "c=中文; d=2"),
    ("https://pt.example.test/", "e=[1]; f=a=b"),
    ("https://pt.example.test/", ""),
    ("pt.example.test/x", "uid=1"),
    ("https://[2001:db8::1]:8080/x", "uid=1"),
    ("https://pt.example.test/", "x=1 y=2"),
    ("https://pt.example.test/", "comment=hi; uid=2"),
    ("https://pt.example.test/", "uid=1; max-age"),
]
STATE_CASES = [None, "", "pausedDL", "PausedUP", "stoppedDL", "stoppedUP", "paused", "downloading", "metaDL",
               "forcedDL", "stalledDL", "queuedDL", "checkingDL", "allocating", "uploading", "stalledUP",
               "forcedUP", "checkingUP", "moving", "error", "missingFiles", "unknown", " downloading ", 3]
QUERY_STATUS_CASES = [None, "", "all", "全部", "可转移", "transfer", "Transfer", "下载中", "downloading", "completed",
                      "complete", "seeding", "完成", "已完成", "paused", "pause", "暂停", "已暂停", "bogus",
                      " paused "]
PATH_MAPPING_CASES = [
    ("/media/downloads/tv/a.mkv", [["/media/downloads", "/downloads"]]),
    ("/media/downloads", [["/media/downloads", "/downloads"]]),
    ("/media/downloadsX/a", [["/media/downloads", "/downloads"]]),
    ("local:/media/a", []),
    ("my-nas:/media/a", [["my-nas:/media", "/remote"]]),
    ("Z:/media/a", [["Z:/media", "/z"]]),
    ("z:\\media\\a", [["Z:/media", "/z"]]),
    ("/downloads/x", [["", "/x"], ["/downloads", " /mnt/d "]]),
    ("/a/b", [["/a", "C:\\data"]]),
    ("/a/b", [["/other", "/x"], ["/a/", "/y/"]]),
]
RETURN_PATH_CASES = [
    ("/downloads/tv/a.mkv", [["/media/downloads", "/downloads"]]),
    ("/downloads", [["local:/media/downloads", "/downloads"]]),
    ("/remote/a", [["my-nas:/media", "/remote"]]),
    ("D:/qb/a", [["/media/d", "D:\\qb"]]),
    ("/x/y", []),
]
COMPACT_SIZE_CASES = [None, 0, 1, 1023, 1024, 1536, 1048575, 1048576, 1572864, 10240, 2.5, 1099511627775,
                      1099511627776, 5e15, "1024", "1 KiB", "12 MB", "abc", "1.5.3", -5]
DURATION_CASES = [0, 1, 59, 60, 61, 3599, 3600, 3661, 86400, 12.7, 4521.999, 0.4]
ADD_RESPONSE_CASES = [
    None, "", "Ok.", "Fails.", "Ok", {"success_count": 1, "pending_count": 0, "added_torrent_ids": ["a", None, 5]},
    {"success_count": 0, "pending_count": 2}, {"success_count": 0, "failure_count": 1},
    {"failure_count": 1, "note": "Ok then"}, {"added_torrent_ids": "ab"}, {"added_torrent_ids": {"k": 1}},
    {"added_torrent_ids": 5}, {"success_count": 0, "added_torrent_ids": [0, False, ""]}, {},
]


# ---------------------------------------------------------------------------
# 子进程：模拟服务与录制
# ---------------------------------------------------------------------------


def _jsonable(value: Any) -> Any:
    """把 Python 返回值（含 qbittorrentapi 对象与 pydantic 模型）转换为 JSON 值。"""
    from collections import UserList  # noqa: PLC0415
    from collections.abc import Mapping  # noqa: PLC0415
    from pathlib import PurePath  # noqa: PLC0415

    if hasattr(value, "model_dump"):
        return _jsonable(value.model_dump(mode="json"))
    if isinstance(value, Mapping):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, UserList)):
        return [_jsonable(v) for v in value]
    if isinstance(value, bytes):
        return {"$bytes": base64.b64encode(value).decode()}
    if isinstance(value, PurePath):
        return value.as_posix()
    if isinstance(value, float) and value != value:  # pragma: no cover - 夹具中没有 NaN
        return "NaN"
    return value


class _Recorder:
    """记录模拟服务收到的请求、返回的响应，以及当前执行到第几步。"""

    def __init__(self) -> None:
        self.exchanges: list[dict[str, Any]] = []
        self.step: int = -1


def _start_mock(profile: dict[str, Any], recorder: _Recorder) -> tuple[Any, int]:
    """按画像启动模拟 qBittorrent WebUI，返回服务对象与端口。"""
    import threading  # noqa: PLC0415
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer  # noqa: PLC0415
    from urllib.parse import parse_qsl, urlsplit  # noqa: PLC0415

    state: dict[str, Any] = {
        "sessions": set(),
        "counter": 0,
        "scripted": {path: list(items) for path, items in (profile.get("scripted") or {}).items()},
        "expire": list(profile.get("expire_sessions_before") or []),
        "torrents": json.loads(json.dumps(profile.get("torrents") or [])),
        "cookies": json.loads(json.dumps(profile.get("cookies") or [])),
        "limits": dict(profile.get("transfer_limits") or {"download": 0, "upload": 0}),
    }

    class Handler(BaseHTTPRequestHandler):
        """脚本化的 qBittorrent WebUI 处理器。"""

        protocol_version = "HTTP/1.1"
        server_version = "MockQB"
        sys_version = ""

        def log_message(self, *_args: Any) -> None:  # noqa: D102
            pass

        def _authorized(self) -> bool:
            apikey = profile.get("apikey")
            auth = self.headers.get("Authorization") or ""
            if apikey and auth == f"Bearer {apikey}":
                return True
            cookie = self.headers.get("Cookie") or ""
            name = profile["cookie_name"].replace("<port>", str(self.server.server_address[1]))
            for part in cookie.split(";"):
                key, _, val = part.strip().partition("=")
                if key == name and val in state["sessions"]:
                    return True
            return False

        def _route(self, path: str, form: dict[str, str]) -> dict[str, Any]:
            queue = state["scripted"].get(path)
            if path in state["expire"]:
                state["expire"].remove(path)
                state["sessions"].clear()
            if path == "/api/v2/auth/login":
                if queue:
                    return queue.pop(0)
                if profile.get("login_fail") == "403":
                    return _status(403, "Your IP address has been banned after too many failed authentication attempts.")
                if form.get("username") == USERNAME and form.get("password") == PASSWORD:
                    state["counter"] += 1
                    sid = f"sid-{state['counter']:04d}"
                    state["sessions"].add(sid)
                    name = profile["cookie_name"].replace("<port>", str(self.server.server_address[1]))
                    return {**_ok_text("Ok."), "set_cookie": f"{name}={sid}; HttpOnly; SameSite=Strict; path=/"}
                if profile.get("login_fail") == "401":
                    return _status(401, "Unauthorized")
                return _ok_text("Fails.")
            if self.command == "HEAD":
                return _status(200, "")
            if not self._authorized():
                return _status(403, "Forbidden")
            if queue:
                return queue.pop(0)
            prefix = "/api/v2/"
            endpoint = path[len(prefix):] if path.startswith(prefix) else path
            torrents = state["torrents"]
            if endpoint == "app/version":
                return _ok_text(profile["app_version"])
            if endpoint == "app/webapiVersion":
                return _ok_text(profile["api_version"])
            if endpoint == "app/preferences":
                return _json(profile.get("preferences") or {})
            if endpoint in ("app/setPreferences", "app/setCookies", "torrents/addTags", "torrents/removeTags",
                            "torrents/deleteTags", "torrents/delete", "torrents/recheck", "torrents/setForceStart",
                            "torrents/setCategory", "torrents/setLocation", "torrents/addTrackers",
                            "torrents/setUploadLimit", "torrents/setDownloadLimit", "torrents/setShareLimits",
                            "torrents/filePrio", "torrents/start", "torrents/stop", "torrents/resume",
                            "torrents/pause", "torrents/renameFolder"):
                if endpoint == "torrents/removeTags":
                    removing = {t for t in form.get("tags", "").split(",") if t}
                    hashes = set(form.get("hashes", "").lower().split("|"))
                    for item in torrents:
                        if str(item.get("hash", "")).lower() in hashes and isinstance(item.get("tags"), str):
                            item["tags"] = ", ".join(t.strip() for t in item["tags"].split(",")
                                                     if t.strip() and t.strip() not in removing)
                return _ok_text("")
            if endpoint == "app/cookies":
                return _json(state["cookies"])
            if endpoint == "torrents/info":
                wanted = form.get("hashes")
                result = torrents
                if wanted:
                    keys = set(wanted.lower().split("|"))
                    result = [t for t in torrents if str(t.get("hash", "")).lower() in keys]
                status = form.get("filter")
                if status == "downloading":
                    result = [t for t in result if str(t.get("state", "")) in (
                        "downloading", "metaDL", "stalledDL", "checkingDL", "pausedDL", "stoppedDL", "queuedDL",
                        "forcedDL", "allocating")]
                elif status == "completed":
                    result = [t for t in result if (t.get("progress") or 0) >= 1]
                elif status in ("paused", "stopped"):
                    result = [t for t in result if str(t.get("state", "")).startswith(("paused", "stopped"))]
                return _json(result)
            if endpoint == "torrents/files":
                return _json((profile.get("files") or {}).get(form.get("hash", ""), []))
            if endpoint == "torrents/trackers":
                return _json(TRACKERS)
            if endpoint == "torrents/add":
                return _ok_text("Ok.")
            if endpoint == "transfer/info":
                return _json(TRANSFER_INFO)
            if endpoint == "transfer/downloadLimit":
                return _ok_text(str(state["limits"]["download"]))
            if endpoint == "transfer/uploadLimit":
                return _ok_text(str(state["limits"]["upload"]))
            if endpoint in ("transfer/setDownloadLimit", "transfer/setUploadLimit"):
                return _ok_text("")
            return _status(404, "Not Found")

        def _handle(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length) if length else b""
            split = urlsplit(self.path)
            content_type = self.headers.get("Content-Type") or ""
            form: dict[str, str] = {}
            if content_type.startswith("application/x-www-form-urlencoded"):
                form = dict(parse_qsl(body.decode("utf-8"), keep_blank_values=True))
            elif content_type.startswith("multipart/form-data"):
                boundary = content_type.split("boundary=", 1)[1].encode()
                for part in body.split(b"--" + boundary):
                    head, _, value = part.partition(b"\r\n\r\n")
                    marker = b'name="'
                    if marker in head:
                        name = head.split(marker, 1)[1].split(b'"', 1)[0].decode()
                        form[name] = value[:-2].decode("utf-8", "replace")
            request: dict[str, Any] = {"method": self.command, "path": split.path,
                                       "query": [list(p) for p in parse_qsl(split.query, keep_blank_values=True)]}
            headers = {}
            for name in RECORDED_REQUEST_HEADERS:
                value = self.headers.get(name)
                if value is not None:
                    headers[name] = value
            boundary_text = None
            if content_type.startswith("multipart/form-data"):
                boundary_text = content_type.split("boundary=", 1)[1]
                headers["Content-Type"] = content_type.replace(boundary_text, "<boundary>")
            request["headers"] = headers
            raw = body if boundary_text is None else body.replace(boundary_text.encode(), b"<boundary>")
            try:
                request["body"] = raw.decode("utf-8")
            except UnicodeDecodeError:
                request["body_b64"] = base64.b64encode(raw).decode()
            response = self._route(split.path, form)
            out = b""
            if response["type"] == "json":
                out = json.dumps(response["body"]).encode()
                ctype = "application/json"
            else:
                out = response["body"].encode()
                ctype = "text/plain; charset=UTF-8"
            resp_headers = [["Content-Type", ctype]]
            if response.get("set_cookie"):
                resp_headers.append(["Set-Cookie", response["set_cookie"]])
            recorder.exchanges.append({
                "step": recorder.step,
                "request": request,
                "response": {"status": response["status"], "headers": resp_headers,
                             "body": out.decode("utf-8")},
            })
            self.send_response(response["status"])
            for name, value in resp_headers:
                self.send_header(name, value)
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(out)

        do_GET = do_POST = do_HEAD = _handle

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def _closed_port() -> int:
    import socket  # noqa: PLC0415

    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def _substitute(value: Any, port: int, closed: int) -> Any:
    """把场景定义中的端口占位符换成实际端口。"""
    if isinstance(value, dict):
        return {k: _substitute(v, port, closed) for k, v in value.items()}
    if isinstance(value, list):
        return [_substitute(v, port, closed) for v in value]
    if value == "<port:int>":
        return port
    if isinstance(value, str):
        return value.replace("<closed_port>", str(closed)).replace("<port>", str(port))
    return value


def _normalize(value: Any, port: int, closed: int) -> Any:
    """把录制结果中的实际端口换回占位符。"""
    if isinstance(value, dict):
        return {k: _normalize(v, port, closed) for k, v in value.items()}
    if isinstance(value, list):
        return [_normalize(v, port, closed) for v in value]
    if isinstance(value, str):
        return (value.replace(f"127.0.0.1:{closed}", "127.0.0.1:<closed_port>")
                .replace(f"127.0.0.1:{port}", "127.0.0.1:<port>").replace(f"QBT_SID_{port}", "QBT_SID_<port>"))
    return value


def _patch_sleep(sleeps: list[float]) -> None:
    import app.modules.qbittorrent.qbittorrent as qb_mod  # noqa: PLC0415
    import qbittorrentapi.request as request_mod  # noqa: PLC0415

    class _Time:
        """替换模块内的 ``time``：记录等待秒数而不真正等待。"""

        @staticmethod
        def sleep(seconds: float) -> None:
            sleeps.append(seconds)

    qb_mod.time = _Time  # type: ignore[assignment]
    request_mod.sleep = _Time.sleep  # type: ignore[assignment]


def _step_args(kwargs: dict[str, Any]) -> dict[str, Any]:
    args = dict(kwargs)
    if "content_b64" in args:
        args["content"] = base64.b64decode(args.pop("content_b64"))
    return args


def _call(fn: Any, kwargs: dict[str, Any]) -> dict[str, Any]:
    try:
        return {"result": _jsonable(fn(**_step_args(kwargs)))}
    except Exception as exc:  # noqa: BLE001
        return {"raised": type(exc).__name__}


def child_scenarios(_payload: dict[str, Any]) -> list[dict[str, Any]]:
    from app.modules.qbittorrent.qbittorrent import Qbittorrent  # noqa: PLC0415

    out = []
    for scenario in SCENARIOS:
        recorder = _Recorder()
        sleeps: list[float] = []
        _patch_sleep(sleeps)
        server, port = _start_mock(scenario["profile"], recorder)
        closed = _closed_port()
        try:
            config = _substitute(scenario["config"], port, closed)
            record: dict[str, Any] = {"id": scenario["id"], "config": scenario["config"],
                                      "profile": {k: v for k, v in scenario["profile"].items()
                                                  if k in ("app_version", "api_version", "cookie_name")}}
            try:
                client = Qbittorrent(**config)
                record["init"] = {"connected": client.qbc is not None}
            except Exception as exc:  # noqa: BLE001
                record["init"] = {"raised": type(exc).__name__}
                client = None
            steps = []
            for index, (name, kwargs) in enumerate(scenario["steps"]):
                recorder.step = index
                steps.append({"call": name, "args": kwargs, **_call(getattr(client, name), kwargs)})
            record["steps"] = steps
            record["exchanges"] = recorder.exchanges
            record["sleeps"] = sleeps
            out.append(_normalize(record, port, closed))
        finally:
            server.shutdown()
            server.server_close()
    return out


def child_module(_payload: dict[str, Any]) -> list[dict[str, Any]]:
    import app.modules.qbittorrent as module_pkg  # noqa: PLC0415
    import app.runtime.settings as settings_mod  # noqa: PLC0415
    from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
    from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415

    original_setting = settings_mod.get_runtime_setting
    out = []
    for scenario in MODULE_SCENARIOS:
        recorder = _Recorder()
        sleeps: list[float] = []
        _patch_sleep(sleeps)
        server, port = _start_mock(scenario["profile"], recorder)
        closed = _closed_port()
        overrides = scenario["settings"]

        def _setting(key: str, default: Any = None, _overrides: dict[str, Any] = overrides) -> Any:
            if key in _overrides:
                return _overrides[key]
            return original_setting(key, default)

        module_pkg.get_runtime_setting = _setting
        try:
            configs = _substitute(scenario["configs"], port, closed)
            configure_service_config_reader(lambda _key, _configs=configs: _configs)
            record: dict[str, Any] = {"id": scenario["id"], "configs": scenario["configs"],
                                      "settings": overrides,
                                      "profile": {k: v for k, v in scenario["profile"].items()
                                                  if k in ("app_version", "api_version", "cookie_name")}}
            module = QbittorrentModule()
            module.init_module()
            record["init"] = {"instances": sorted(str(k) for k in module.get_instances())}
            steps = []
            for index, (name, kwargs) in enumerate(scenario["steps"]):
                recorder.step = index
                steps.append({"call": name, "args": kwargs, **_call(getattr(module, name), kwargs)})
            record["steps"] = steps
            record["exchanges"] = recorder.exchanges
            record["sleeps"] = sleeps
            out.append(_normalize(record, port, closed))
        finally:
            module_pkg.get_runtime_setting = original_setting
            server.shutdown()
            server.server_close()
    return out


def child_units(_payload: dict[str, Any]) -> dict[str, Any]:
    from pathlib import Path as _Path  # noqa: PLC0415

    from app.foundation import size as size_tools  # noqa: PLC0415
    from app.foundation import temporal as time_tools  # noqa: PLC0415
    from app.foundation import url as url_tools  # noqa: PLC0415
    from app.modules._base.downloader import _DownloaderModuleBase  # noqa: PLC0415
    from app.modules.qbittorrent import QbittorrentModule  # noqa: PLC0415
    from app.modules.qbittorrent.qbittorrent import Qbittorrent  # noqa: PLC0415
    from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415

    def wrap(fn: Any, *args: Any) -> dict[str, Any]:
        try:
            return {"result": _jsonable(fn(*args))}
        except Exception as exc:  # noqa: BLE001
            return {"raised": type(exc).__name__}

    parse_address = [{"input": addr, **wrap(url_tools.parse_address, addr, True)} for addr in PARSE_ADDRESS_CASES]
    build_cookies = getattr(Qbittorrent, "_Qbittorrent__build_site_cookies")
    site_cookies = [{"url": url, "cookie": cookie, **wrap(build_cookies, url, cookie)}
                    for url, cookie in SITE_COOKIE_CASES]
    normalize_state = getattr(QbittorrentModule, "_QbittorrentModule__normalize_torrent_state")
    states = [{"input": state, **wrap(normalize_state, state)} for state in STATE_CASES]
    query_status = [{"input": status, **wrap(lambda s: _DownloaderModuleBase._normalize_query_status(s).value, status)}
                    for status in QUERY_STATUS_CASES]

    def mapping(path: str, path_mapping: list[list[str]], reverse: bool) -> dict[str, Any]:
        conf = [{"name": "qb", "type": "qbittorrent", "enabled": True, "config": {}, "path_mapping": path_mapping}]
        configure_service_config_reader(lambda _key: conf)
        module = QbittorrentModule()
        module.init_service(service_name="qbittorrent", service_type=None)
        fn = module.normalize_return_path if reverse else module.normalize_path
        return wrap(fn, _Path(path), "qb")

    normalize_path = [{"path": p, "path_mapping": m, **mapping(p, m, False)} for p, m in PATH_MAPPING_CASES]
    return_path = [{"path": p, "path_mapping": m, **mapping(p, m, True)} for p, m in RETURN_PATH_CASES]
    compact = [{"input": v, **wrap(size_tools.format_compact_size, v)} for v in COMPACT_SIZE_CASES]
    duration = [{"input": v, **wrap(time_tools.format_duration, v)} for v in DURATION_CASES]

    from qbittorrentapi.torrents import TorrentsAddedMetadata  # noqa: PLC0415

    client = Qbittorrent.__new__(Qbittorrent)
    parse_add = getattr(client, "_Qbittorrent__parse_add_torrent_response")
    add_responses = [{"input": v, **wrap(parse_add, TorrentsAddedMetadata(v) if isinstance(v, dict) else v)}
                     for v in ADD_RESPONSE_CASES]
    return {
        "parse_address": parse_address,
        "site_cookies": site_cookies,
        "normalize_torrent_state": states,
        "normalize_query_status": query_status,
        "normalize_path": normalize_path,
        "normalize_return_path": return_path,
        "format_compact_size": compact,
        "format_duration": duration,
        "parse_add_torrent_response": add_responses,
    }


CHILDREN = {"scenarios": child_scenarios, "module": child_module, "units": child_units}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpqb-")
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


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in ("qbittorrent-api", "requests", "urllib3")},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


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
    normalization = {
        "port": "模拟服务端口写成 <port>，关闭端口写成 <closed_port>",
        "boundary": "multipart 分隔符写成 <boundary>",
        "request_headers": list(RECORDED_REQUEST_HEADERS),
        "credentials": {"username": USERNAME, "password": PASSWORD, "apikey": APIKEY},
    }
    scenarios = _run_child("scenarios", python_repo)
    module = _run_child("module", python_repo)
    units = _run_child("units", python_repo)
    _write(output / "scenarios.json", {
        "meta": _meta(python_repo, {"count": len(scenarios), "normalization": normalization}),
        "scenarios": scenarios,
    })
    _write(output / "module.json", {
        "meta": _meta(python_repo, {"count": len(module), "normalization": normalization}),
        "scenarios": module,
    })
    _write(output / "units.json", {"meta": _meta(python_repo, {}), **units})
    exchanges = sum(len(s["exchanges"]) for s in scenarios + module)
    print(f"客户端场景 {len(scenarios)} 个、模块场景 {len(module)} 个（共 {exchanges} 次请求），纯函数样例已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
