#!/usr/bin/env python3
"""
从 Python 版导出内置插件“下载器助手”的契约（工单 #102）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓与插件仓，除本机的模拟 qBittorrent 外不联网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_downloader_helper_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/MoviePilot-Plugins-Third \\
        --output-dir contracts/downloader_helper --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：插件仓 ``plugins.v2/downloaderhelper``（不复制进本仓），主程序的插件基类、``DownloaderHelper``、``Qbittorrent`` 与
``qbittorrentapi``、插件配置的存取。数据库是一次性库，数据文件在临时目录里。

替身：模拟 qBittorrent WebUI 按请求修改、删除任务，要求删除数据时真的删掉临时目录里的文件；站点资源；Transmission 的客户端与
``transmission_rpc``（只为能导入插件，不会用到）。

输出：

- ``scenarios.json``：每个场景的下载器、数据文件与配置，每一步插件发出的修改请求与通知，结束时的任务、数据文件与插件配置；
- ``config.json``：插件属性、配置解析与定时服务、Tracker 映射、表单、仪表盘。

规范化：只记录修改任务的请求；一个请求里的标签按文字排序（Python 取自集合，次序不固定）；临时目录写成 ``{root}``。数据全部是合成的。
"""

from __future__ import annotations

import argparse
import atexit
import copy
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_downloader_helper_contract.py"
SCRIPTS = Path(__file__).resolve().parent
USERNAME, PASSWORD = "contract", "contract-password"
WRITES = ("torrents/addTags", "torrents/removeTags", "torrents/start", "torrents/delete")


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
SITES = [
    {"key": "alpha.example", "name": "甲站", "domain": "https://www.alpha.example/"},
    {"key": "beta.example", "name": "乙站", "domain": "https://beta.example/"},
    {"key": "ptchdbits.co", "name": "映射站", "domain": "https://ptchdbits.co/"},
    {"key": "school.edu.cn", "name": "校园站", "domain": "https://pt.school.edu.cn/"},
]
A, B = "下载器一", "下载器二"
SERVICE = {"kind": "service"}


def torrent(index: int, name: str, tags: str = "BT", save: str = "{root}/tv", **rest: Any) -> dict[str, Any]:
    """一个合成任务，默认是已经打好标签、正在做种的公共任务。"""
    return {
        "hash": f"{index:040x}", "name": name, "size": 1000 + index, "total_size": 1000 + index, "completed": 1000 + index, "added_on": 1_700_000_000 + index,
        "tags": tags, "state": "stalledUP", "progress": 1, "availability": 1.0, "tracker": "", "magnet_uri": "", "save_path": save,
        "content_path": f"{save}/{name}", "trackers": trackers(2), **rest}


def trackers(status: int, *urls: str) -> list[dict[str, Any]]:
    sources = [{"url": f"** [{name}] **", "status": status, "tier": -1, "msg": ""} for name in ("DHT", "PeX", "LSD")]
    return sources + [{"url": url, "status": 2, "tier": 0, "msg": ""} for url in urls]


def private(index: int, host: str, tags: str = "", **rest: Any) -> dict[str, Any]:
    url = f"https://{host}/announce?passkey=contract-passkey"
    return torrent(index, f"Private.{index}", tags, **{"tracker": url, "trackers": trackers(0, url), **rest})


def client(name: str, *torrents: Any, **rest: Any) -> dict[str, Any]:
    return {"name": name, "torrents": list(torrents), **rest}


def config(*names: str, tagging: bool = False, seeding: bool = False, delete: bool = False, **rest: Any) -> dict[str, Any]:
    tasks = {f"{name}_{key}": value for name in names or (A,)
             for key, value in (("enable", True), ("enable_tagging", tagging), ("enable_seeding", seeding), ("enable_delete", delete))}
    return {"enable": True, "enable_notify": True, "cron": "0/30 * * * *", "listen_download_event": True, "listen_source_file_event": True, **tasks, **rest}


def source(path: str, *remove: str) -> dict[str, Any]:
    """先删掉 ``remove``（缺省时是源文件自己），再发出源文件删除事件。"""
    return {"kind": "source", "remove": list(remove or (path,)), "data": {"src": "{root}/" + path, "hash": "f" * 40}}


def deleted(*tasks: Any, remove: Any = ()) -> dict[str, Any]:
    return {"kind": "deleted", "remove": list(remove), "data": {"hash": "f" * 40, "torrents": list(tasks)}}


def snapshot(item: dict[str, Any], **rest: Any) -> dict[str, Any]:
    """下载任务删除事件里的一个任务。"""
    return {"downloader": A, "hash": "f" * 40, "title": item["name"], "size": float(item["total_size"]), "save_path": item["save_path"],
            "content_path": item["content_path"], "path": item["content_path"], **rest}


def added(index: int) -> dict[str, Any]:
    return {"kind": "added", "data": {"hash": f"{index:040x}", "username": "合成用户"}}


def scenarios() -> list[dict[str, Any]]:
    def one(name: str, clients: list[Any], settings: dict[str, Any], *steps: Any, files: Any = ()) -> dict[str, Any]:
        return {"name": name, "clients": clients, "config": settings, "files": list(files), "steps": list(steps)}

    wait = {"kind": "wait", "minutes": 11}  # Python 没有等待的规则，只推进 Rust 的时钟
    movie, other = torrent(1, "Movie.2020.mkv"), "tv/other.mkv"
    show = torrent(1, "Show.S01")
    return [
        # 标签 --------------------------------------------------------------
        one("标签：BT、PT 与站点", [client(
            A, torrent(1, "Public", ""), private(2, "tracker.alpha.example"), private(3, "beta.example:8443"), private(4, "tracker.none.example"),
            private(5, "tracker.beta.example", "BT, 手工"), private(6, "tracker.beta.example", "PT, 手工"), private(7, "pt.school.edu.cn"),
            private(8, "10.1.2.3:9000"), private(9, "localhost"), torrent(10, "No.Tracker", "", trackers=trackers(0)))],
            config(tagging=True), SERVICE, SERVICE),
        one("标签：域名关键字优先", [client(A, private(1, "tracker.alpha.example"), private(2, "a.b.school.edu.cn"), private(3, "t.chdbits.xyz"))],
            config(tagging=True, site_name_priority=False, tag_prefix="PT-"), SERVICE),
        one("标签：Tracker 映射", [client(
            A, private(1, "t.chdbits.xyz"), private(2, "hhan.club"), private(3, "mapped.example"), private(4, "sub.mapped.example"), private(5, "tracker.cinefiles.info"),
            private(6, "agsvpt.trackers.work"))],
            config(tagging=True, tracker_mappings="mapped.example:beta.example\nsub.mapped.example: alpha.example\ncinefiles.info:alpha.example"), SERVICE),
        one("标签：换掉旧的站点标签", [client(
            A, private(1, "tracker.alpha.example", "PT, 站点/alpha, 我的收藏"), private(2, "t.chdbits.xyz", "PT, 站点/chdbits, 站点/ptchdbits, 站点/乙站"),
            private(3, "tracker.alpha.example", "PT, alpha, 甲站, 站点/甲站"))], config(tagging=True), SERVICE),
        one("标签：没有前缀", [client(A, private(1, "tracker.alpha.example", "PT, alpha, 我的收藏"), private(2, "tracker.beta.example"))],
            config(tagging=True, tag_prefix=""), SERVICE),
        one("标签：从磁力链接取 Tracker", [client(
            A, private(1, "x.example", tracker="", magnet_uri="magnet:?xt=urn:btih:1&dn=a&tr=https%3A%2F%2Ftracker.alpha.example%2Fannounce&tr=https%3A%2F%2Fbeta.example%2Fa"),
            private(2, "x.example", tracker="", magnet_uri="magnet:?xt=urn:btih:2"))], config(tagging=True), SERVICE),
        one("标签：非全选", [client(
            A, private(1, "tracker.alpha.example", "PT, 站点/甲站", size=10), private(2, "tracker.alpha.example", "PT, 站点/甲站, 非全"),
            private(3, "tracker.alpha.example", "PT, 站点/甲站, 非全", size=10), private(4, "tracker.alpha.example", "PT, 站点/甲站", size=10, availability=-1),
            torrent(5, "Public", size=10))], config(tagging=True), SERVICE),
        one("标签：自定义非全选标签", [client(A, torrent(1, "One", size=10), torrent(2, "Two", "BT, 部分, 非全", size=10))],
            config(tagging=True, not_select_all_tag="部分"), SERVICE),
        one("标签：不处理非全选", [client(A, torrent(1, "One", size=10))], config(tagging=True, not_select_all_tag=""), SERVICE),
        one("标签：BT 任务改为全选", [client(A, torrent(1, "One", "BT, 非全"), torrent(2, "Two", state="stoppedUP"))], config(tagging=True, seeding=True), SERVICE),
        # 做种 --------------------------------------------------------------
        one("做种：各种状态", [client(A, *(torrent(index, state, state=state) for index, state in enumerate((
            "pausedUP", "stoppedUP", "pausedDL", "stoppedDL", "stalledUP", "uploading", "queuedUP", "forcedUP", "checkingUP", "downloading", "stalledDL",
            "metaDL", "error", "missingFiles", "moving", "checkingResumeData", "unknown"), 1)))], config(seeding=True), SERVICE),
        one("做种：排除标签", [client(A, torrent(1, "One", "刷流", state="stoppedUP"), torrent(2, "Two", "H&R, 手工", state="stoppedUP"), torrent(3, "Three", "刷流2", state="stoppedUP"))],
            config(seeding=True, exclude_tags=" 刷流 , H&R"), SERVICE),
        one("做种：刚打上的标签也用来排除", [client(A, torrent(1, "One", "", state="stoppedUP"), private(2, "tracker.alpha.example", state="stoppedUP"))],
            config(tagging=True, seeding=True, exclude_tags="BT,刷流"), SERVICE),
        # 下载器与触发 --------------------------------------------------------
        one("下载器：各自的开关", [client(A, torrent(1, "One", "", state="stoppedUP")), client(B, torrent(2, "Two", "", state="stoppedUP")),
                                   client("只删种", torrent(3, "Three", "", state="stoppedUP")), client("任务关", torrent(4, "Four", "", state="stoppedUP")),
                                   client("没连上", torrent(5, "Five", "", state="stoppedUP"), connected=False), client("停用", torrent(6, "Six", ""), enabled=False)],
            {**config("没连上", "停用", tagging=True, seeding=True), **config(A, tagging=True), **config(B, seeding=True), **config("只删种", delete=True),
             "任务关_enable": False, "任务关_enable_tagging": True}, SERVICE),
        one("下载器：没有任务", [client(A)], config(tagging=True), SERVICE),
        one("立即运行一次", [client(A, torrent(1, "One", "", state="stoppedUP"))], config(tagging=True, seeding=True, run_once=True), {"kind": "once"}),
        one("添加事件：只处理这个任务", [client(A, torrent(1, "One", "", state="stoppedUP"), torrent(2, "Two", "", state="stoppedUP")), client(B, torrent(3, "Three", ""))],
            config(A, B, tagging=True, seeding=True, delete=True), added(1), added(9), added(3)),
        one("添加事件：没有监听", [client(A, torrent(1, "One", ""))], config(tagging=True, listen_download_event=False), added(1)),
        one("不发通知", [client(A, torrent(1, "One", ""))], config(tagging=True, enable_notify=False), SERVICE),
        # 源文件删除事件 -------------------------------------------------------
        one("源文件：单文件任务", [client(A, movie, torrent(2, "Other.mkv"))], config(delete=True), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", "tv/Other.mkv"]),
        one("源文件：剧集删到最后一集", [client(A, show)], config(delete=True), source("tv/Show.S01/1.mkv"), source("tv/Show.S01/2.mkv"),
            files=["tv/Show.S01/1.mkv", "tv/Show.S01/2.mkv", other]),
        one("源文件：只剩残留", [client(A, show)], config(delete=True), source("tv/Show.S01/1.mkv"),
            files=["tv/Show.S01/1.mkv", "tv/Show.S01/2.mkv.!qB", "tv/Show.S01/.unwanted/3.mkv", "tv/Show.S01/空目录/", other]),
        one("源文件：提前删种", [client(A, show)], config(delete=True, event_delete_torrent_strategy="EARLY"), source("tv/Show.S01/1.mkv"),
            files=["tv/Show.S01/1.mkv", "tv/Show.S01/2.mkv", other]),
        one("源文件：在更深的目录里", [client(A, torrent(1, "Show"))], config(delete=True), source("tv/Show/S01/1.mkv", "tv/Show"),
            files=["tv/Show/S01/1.mkv", other]),
        one("源文件：辅种", [client(A, movie, torrent(2, "Movie.2020.mkv", "BT, 刷流"), torrent(3, "Movie.2020.mkv")), client(B, torrent(4, "Movie.2020.mkv"))],
            config(A, B, delete=True, exclude_tags="刷流"), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：下载中的任务", [client(A, *(torrent(index, "Movie.2020.mkv", state=state) for index, state in enumerate(
            ("downloading", "stalledDL", "pausedDL", "stoppedDL", "checkingDL", "metaDL", "uploading", "stoppedUP"), 1)))],
            config(delete=True), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：其他状态", [client(A, *(torrent(index, "Movie.2020.mkv", state=state) for index, state in enumerate(
            ("error", "moving", "checkingResumeData", "checkingUP", "unknown", "allocating"), 1)))],
            config(delete=True), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：别处的同名任务", [client(A, movie, torrent(2, "Movie.2020.mkv", save="{root}/movie"))], config(delete=True), source("tv/Movie.2020.mkv"),
            files=["tv/Movie.2020.mkv", "movie/Movie.2020.mkv", other]),
        one("源文件：数据目录没有挂载", [client(A, movie)], config(delete=True), source("tv/Movie.2020.mkv", "tv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：名称相近", [client(A, torrent(1, "Movie"), torrent(2, "Movie.2020"), torrent(3, "*"), torrent(4, "Movie.2020.mk?"))], config(delete=True),
            source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：没有监听", [client(A, movie)], config(delete=True, listen_source_file_event=False), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        one("源文件：没有开自动删种", [client(A, movie)], config(tagging=True), source("tv/Movie.2020.mkv"), files=["tv/Movie.2020.mkv", other]),
        # 下载任务删除事件 ------------------------------------------------------
        one("任务删除：辅种", [client(A, torrent(2, "Show.S01", total_size=1001), torrent(3, "Show.S01")), client(B, torrent(4, "Show.S01", "BT, 刷流", total_size=1001))],
            config(A, B, delete=True, exclude_tags="刷流"), deleted(snapshot(show), remove=["tv/Show.S01"]), files=["tv/Show.S01/1.mkv", other]),
        one("任务删除：数据还在", [client(A, torrent(2, "Show.S01", total_size=1001))], config(delete=True), deleted(snapshot(show)),
            files=["tv/Show.S01/1.mkv", "tv/Show.S01/2.mkv", other]),
        one("任务删除：别处的同名任务", [client(A, torrent(2, "Show.S01", total_size=1001, save="{root}/movie"))], config(delete=True),
            deleted(snapshot(show), remove=["tv/Show.S01"]), files=["tv/Show.S01/1.mkv", "movie/Show.S01/1.mkv", other]),
        one("任务删除：几个下载器里的快照", [client(A, torrent(2, "Show.S01", total_size=1001)), client(B, torrent(3, "Movie.2020.mkv", total_size=1001))],
            config(A, B, delete=True), deleted(snapshot(show), snapshot(movie, downloader=B), remove=["tv/Show.S01", "tv/Movie.2020.mkv"]),
            files=["tv/Show.S01/1.mkv", "tv/Movie.2020.mkv", other]),
        one("任务删除：没有任务信息", [client(A, show)], config(delete=True), deleted(), files=[other]),
        # 丢失文件 -----------------------------------------------------------
        one("丢失文件：单个任务", [client(A, torrent(1, "Gone", state="missingFiles"), torrent(2, "Other"), torrent(3, "Third"))], config(delete=True), SERVICE, wait, SERVICE,
            files=[other]),
        one("丢失文件：排除标签", [client(A, torrent(1, "Gone", "刷流", state="missingFiles"), torrent(2, "Other"))], config(delete=True, exclude_tags="刷流"), SERVICE, wait, SERVICE,
            files=[other]),
        one("丢失文件：本机还看得到", [client(A, torrent(1, "Gone", state="missingFiles"), torrent(2, "Other"))], config(delete=True), SERVICE, wait, SERVICE, files=["tv/Gone/1.mkv"]),
        one("丢失文件：一大批", [client(A, *(torrent(index, f"Gone.{index}", state="missingFiles") for index in range(1, 7)), torrent(7, "Other"))],
            config(delete=True), SERVICE, wait, SERVICE, files=[other]),
        one("丢失文件：由别的事件触发", [client(A, movie, torrent(2, "Gone", state="missingFiles"), torrent(3, "Third"))], config(delete=True), source("tv/Movie.2020.mkv"),
            files=["tv/Movie.2020.mkv", other]),
    ]


ALL_FIELDS = ["NAME", "SELECT_SIZE", "TOTAL_SIZE", "PROGRESS", "STATE", "DOWNLOAD_SPEED", "UPLOAD_SPEED", "REMAINING_TIME", "RATIO", "CATEGORY", "TAGS", "ADD_TIME",
              "COMPLETE_TIME", "DOWNLOAD_LIMIT", "UPLOAD_LIMIT", "DOWNLOADED", "UPLOADED", "DOWNLOADED_SESSION", "UPLOADED_SESSION", "REMAINING", "SAVE_PATH", "COMPLETED",
              "RATIO_LIMIT"]


def shown(index: int, state: str, **rest: Any) -> dict[str, Any]:
    """仪表盘用的任务，保存路径是固定的文字。"""
    return torrent(index, f"Shown.{index}", save="/data/tv", state=state, **{
        "dlspeed": 0, "upspeed": 0, "ratio": 0, "category": "", "completion_on": 0, "dl_limit": 0, "up_limit": -1, "downloaded": 0, "uploaded": 0,
        "downloaded_session": 0, "uploaded_session": 0, "ratio_limit": -2, **rest})


def dashboards() -> list[dict[str, Any]]:
    def one(name: str, clients: list[Any], *keys: str, **rest: Any) -> dict[str, Any]:
        return {"name": name, "clients": clients, "keys": list(keys), "config": {"enable": True, "enable_dashboard_widget": True, "enable_dashboard_speed_widget": True, **rest}}

    gib = 1024 ** 3
    busy = [
        shown(1, "downloading", size=10 * gib, total_size=12 * gib, completed=3 * gib, progress=0.3, dlspeed=5_000_000, upspeed=1234, ratio=0.123456, category="电影", dl_limit=1048576),
        shown(2, "uploading", upspeed=2_500_000, ratio=2, completion_on=1_700_001_000, up_limit=512000, uploaded=5 * gib, downloaded=1536, ratio_limit=1.5),
        shown(3, "stalledDL", size=2000, completed=10, progress=0.005, added_on=0), shown(4, "pausedDL", progress=0.99999, size=1024, completed=1023),
        shown(5, "checkingDL", ratio=9999.999), shown(6, "queuedDL", ratio_limit=0), shown(7, "stoppedDL", ratio_limit=3),
        shown(8, "downloading", dlspeed=0, size=5000, completed=1), shown(9, "downloading", dlspeed=100, size=5000, completed=5000),
        shown(10, "downloading", dlspeed=1, size=900_000, completed=0, tags=""), shown(11, "uploading", tags="刷流", upspeed=5), shown(12, "forcedUP", upspeed=1),
        shown(13, "stalledUP"), shown(14, "metaDL", ratio=0.005, downloaded_session=999, uploaded_session=1023), shown(15, "downloading", dlspeed=7, size=4000, completed=11),
    ]
    info = {"dl_info_speed": 5_000_000, "up_info_speed": 0, "dl_info_data": 123_456_789_012, "up_info_data": 1023}
    both = [client(A, *busy, transfer=info, server_state={"free_space_on_disk": 987_654_321_098}), client(B)]
    keys = [f"active_torrent_{A}", f"speed_{A}", f"active_torrent_{B}", f"speed_{B}", "speed_没有的", "别的"]
    default = [{**both[0]}, {**both[1], "default": True}]
    return [
        one("全部字段", both, *keys, dashboard_widget_display_fields=ALL_FIELDS, dashboard_widget_target_downloaders=[A, B], dashboard_speed_widget_target_downloaders=[B, A, "没有的"],
            dashboard_widget_refresh=5, dashboard_speed_widget_refresh=7, dashboard_widget_size=8, exclude_tags="刷流"),
        one("默认设置", default, *keys),
        one("没有默认下载器", both, *keys),
        one("只开活动种子", both, *keys, enable_dashboard_speed_widget=False, dashboard_widget_target_downloaders=["__default__", A], dashboard_widget_display_fields=["NAME", "TAGS"]),
        one("没有连上", [client(A, connected=False)], *keys[:2], dashboard_widget_target_downloaders=[A], dashboard_speed_widget_target_downloaders=[A], dashboard_widget_refresh=5,
            dashboard_speed_widget_refresh=5),
        one("没有启用插件", both, *keys, enable=False, dashboard_widget_target_downloaders=[A]),
    ]


CONFIGS: dict[str, dict[str, Any]] = {
    "没有保存过": {},
    "框架重置后的": {"enabled": False, "enable": False},
    "只有总开关": {"enable": True},
    "定时": config(tagging=True, listen_download_event=False, listen_source_file_event=False),
    "没有 cron": config(tagging=True, cron=""),
    "没有 cron 也没有监听": config(tagging=True, cron="", listen_download_event=False, listen_source_file_event=False),
    "没有子任务": config(),
    "只有停用的下载器": config("停用", tagging=True),
    "只有组件": {"enable": True, "enable_dashboard_speed_widget": True, "cron": "5 4 * * *"},
    "总开关关着": {**config(tagging=True), "enable": False},
    "需要修正": config(tagging=True, dashboard_widget_size="6", dashboard_widget_refresh="10", dashboard_speed_widget_refresh="8", dashboard_widget_display_fields=["NAME", "不认识", "TAGS"]),
    "清空的项": config(tagging=True, dashboard_widget_size="", dashboard_widget_refresh="", dashboard_widget_display_fields=None, exclude_tags=None, tag_prefix=None),
    "旧配置里的 Transmission": {**config(tagging=True), "TR_enable": True, "TR_enable_delete": True, "tr_enable": True, "dashboard_widget_target_downloaders": ["TR"]},
}

MAPPINGS = [
    "", "\n\n", "a.example:b.example", " a.example : b.example \r\nc.example:d.example:e.example", "a:b.example", "a.example:b", "a.example", ":b.example", "a.example:",
    "a.example:b.example\na.example:c.example", "edu.cn:a.example", "x.edu.cn:a.example", "https://a.example:b.example", "a.example：b.example",
]


# ---------------------------------------------------------------------------
# 模拟 qBittorrent
# ---------------------------------------------------------------------------
class Mock:
    """按请求修改任务的模拟 WebUI；Rust 端 ``tests/support/webui.rs`` 的行为与它相同。"""

    def __init__(self, spec: dict[str, Any], log: list[Any]) -> None:
        self.name = spec["name"]
        self.torrents = copy.deepcopy(spec["torrents"])
        self.transfer = spec.get("transfer", {})
        self.server_state = spec.get("server_state", {})
        self.log = log

    @staticmethod
    def split(tags: str) -> list[str]:
        return [tag.strip() for tag in tags.split(",") if tag.strip()]

    def chosen(self, form: dict[str, str]) -> list[Any]:
        hashes = form.get("hashes")
        found = [item for item in self.torrents if hashes is None or item["hash"] in hashes.split("|")]
        if form.get("filter") == "active":
            return [item for item in found if item["dlspeed"] or item["upspeed"]]
        if form.get("filter") == "downloading":
            return [item for item in found if item["state"] == "downloading" or item["state"].endswith("DL")]
        return found

    def answer(self, path: str, form: dict[str, str]) -> tuple[int, Any]:
        tags = self.split(form.get("tags", ""))
        if path == "torrents/info":
            return 200, [{key: value for key, value in item.items() if key != "trackers"} for item in self.chosen(form)]
        if path == "torrents/trackers":
            found = [item for item in self.torrents if item["hash"] == form.get("hash")]
            return (200, found[0]["trackers"]) if found else (404, "Not Found")
        if path == "torrents/addTags":
            for item in self.chosen(form):
                item["tags"] = ", ".join(sorted({*self.split(item["tags"]), *tags}))
        elif path == "torrents/removeTags":
            for item in self.chosen(form):
                item["tags"] = ", ".join(tag for tag in self.split(item["tags"]) if tag not in tags)
        elif path == "torrents/start":
            for item in self.chosen(form):
                item["state"] = "stalledUP" if item["state"].endswith("UP") else "stalledDL"
        elif path == "torrents/delete":
            for item in self.chosen(form):
                self.torrents.remove(item)
                if form["deleteFiles"].lower() == "true":
                    erase(item["content_path"])
        elif path == "transfer/info":
            return 200, self.transfer
        elif path == "sync/maindata":
            return 200, {"rid": 1, "full_update": True, "server_state": self.server_state}
        else:
            return 404, "Not Found"
        return 200, ""

    def request(self, method: str, path: str, form: dict[str, str]) -> tuple[int, Any]:
        if method == "HEAD":
            return 200, ""  # 重试前探测协议
        fixed = {"auth/login": "Ok.", "app/version": "v5.0.0", "app/webapiVersion": "2.11.2"}
        if path in fixed:
            return 200, fixed[path]
        if path in WRITES:
            seen = {"client": self.name, "path": path.removeprefix("torrents/"), "hashes": form["hashes"]}
            if "tags" in form:
                seen["tags"] = sorted(self.split(form["tags"]))
            if "deleteFiles" in form:
                seen["files"] = form["deleteFiles"].lower() == "true"
            self.log.append(seen)
        return self.answer(path, form)

    def serve(self) -> Any:
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer  # noqa: PLC0415
        from urllib.parse import parse_qsl  # noqa: PLC0415

        mock = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_args: Any) -> None:
                pass

            def handle_one(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
                path = self.path.split("?")[0].removeprefix("/api/v2/")
                status, answer = mock.request(self.command, path, dict(parse_qsl(body, keep_blank_values=True)))
                raw = (answer if isinstance(answer, str) else json.dumps(answer)).encode()
                self.send_response(status)
                self.send_header("Content-Type", "text/plain; charset=UTF-8" if isinstance(answer, str) else "application/json")
                self.send_header("Content-Length", str(len(raw)))
                if path == "auth/login":
                    self.send_header("Set-Cookie", "SID=contract; path=/")
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(raw)

            do_GET = do_POST = do_HEAD = handle_one

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server

    def state(self) -> list[Any]:
        return [{key: item[key] for key in ("hash", "tags", "state")} for item in self.torrents]


ROOT = Path()


def erase(path: str) -> None:
    """删除临时目录里的文件或目录；不在临时目录里就报错。"""
    target = Path(path)
    assert target.is_relative_to(ROOT) and target != ROOT
    if target.is_dir():
        shutil.rmtree(target)
    elif target.exists():
        target.unlink()


def swap(value: Any, before: str, after: str) -> Any:
    return json.loads(json.dumps(value, ensure_ascii=False).replace(before, after))


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
def child_all(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    global ROOT  # noqa: PLW0603
    python_repo = payload["python_repo"]
    sys.path.insert(0, python_repo)
    import tests.conftest as conftest  # noqa: PLC0415  导入时建好一次性库
    from app.testing import bootstrap  # noqa: PLC0415
    from app.testing.network import block_real_network  # noqa: PLC0415

    fixture = conftest.configure_plugin_system_services
    wiring = getattr(fixture, "_get_wrapped_function", lambda: fixture.__wrapped__)()()
    next(wiring)
    bootstrap._expose_plugin_source(Path(os.environ["CONTRACT_PLUGIN_REPO"]) / "plugins.v2")  # noqa: SLF001
    from types import ModuleType, SimpleNamespace  # noqa: PLC0415

    import pytest  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    class Sites:
        """站点资源的替身。"""

        auth_level = 2

        @staticmethod
        def get_indexer(domain: str) -> Any:
            return next((dict(site) for site in SITES if site["key"] == domain), None)

    def stub(name: str, **values: Any) -> None:
        module = ModuleType(name)
        vars(module).update(values)
        sys.modules[name] = module

    stub("app.helper.sites", SitesHelper=Sites)
    unused = {name: type(name, (), {}) for name in ("Transmission", "Torrent", "Status")}
    stub("app.modules.transmission", __path__=[])
    stub("app.modules.transmission.transmission", Transmission=unused["Transmission"])
    stub("transmission_rpc", __path__=[])
    stub("transmission_rpc.torrent", Torrent=unused["Torrent"], Status=unused["Status"])

    monkeypatch = pytest.MonkeyPatch()
    guard = block_real_network.__wrapped__(monkeypatch)
    next(guard)
    from app.application.service import configure_service_directory  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.modules.qbittorrent.qbittorrent import Qbittorrent  # noqa: PLC0415
    from app.plugins import downloaderhelper as module  # noqa: PLC0415
    from app.schemas.system import DownloaderConf  # noqa: PLC0415

    kind = module.DownloaderHelper
    messages: list[Any] = []
    kind.post_message = lambda _self, title, text, mtype: messages.append({"title": title, "text": text, "mtype": str(getattr(mtype, "value", mtype))})

    def reset(settings: Any) -> Any:
        with SessionFactory() as session:
            for table in ("plugindata", "plugininstance"):
                session.execute(text(f"DELETE FROM {table}"))  # noqa: S608  固定的表名
            session.commit()
        plugin = kind()
        if settings:
            plugin.update_config(copy.deepcopy(settings))
        messages.clear()
        return plugin

    def with_clients(specs: list[Any], work: Any) -> Any:
        log: list[Any] = []
        mocks = [Mock(spec, log) for spec in specs]
        servers = [mock.serve() for mock in mocks]
        try:
            instances, configs = {}, []
            for spec, server in zip(specs, servers, strict=True):
                if spec.get("connected", True) is False:
                    server.shutdown()
                    server.server_close()
                values = {"host": "127.0.0.1", "port": server.server_address[1], "username": USERNAME, "password": PASSWORD}
                instances[spec["name"]] = Qbittorrent(**values)
                configs.append(DownloaderConf(name=spec["name"], type="qbittorrent", enabled=spec.get("enabled", True), default=spec.get("default", False), config=values))
            configure_service_directory(configs=lambda *_: configs, modules=lambda *_: [SimpleNamespace(get_instances=lambda: instances)])
            return work(mocks, log)
        finally:
            for server in servers:
                server.shutdown()
                server.server_close()

    def service(item: dict[str, Any]) -> dict[str, Any]:
        return {"id": item["id"], "name": item["name"], "trigger": str(item["trigger"])}

    def replay(scenario: dict[str, Any]) -> dict[str, Any]:
        global ROOT  # noqa: PLW0603
        ROOT = Path(tempfile.mkdtemp(prefix="mp102-"))
        real = swap(scenario, "{root}", str(ROOT))
        for name in scenario["files"]:
            target = ROOT / name
            (target if name.endswith("/") else target.parent).mkdir(parents=True, exist_ok=True)
            if not name.endswith("/"):
                target.write_text("合成数据")

        def work(mocks: list[Mock], log: list[Any]) -> dict[str, Any]:
            plugin = reset(real["config"])
            plugin.init_plugin(plugin.get_config())
            steps = []
            for step in real["steps"]:
                for name in step.get("remove", []):
                    erase(str(ROOT / name))
                event = SimpleNamespace(event_data=step.get("data"))
                if step["kind"] == "service":
                    next(item for item in plugin.get_service())["func"]()
                elif step["kind"] == "added":
                    plugin.listen_download_added_event(event)
                elif step["kind"] == "source":
                    plugin.listen_download_file_deleted_event(event)
                elif step["kind"] == "deleted":
                    plugin.listen_download_deleted_event(event)
                scheduler = plugin._DownloaderHelper__scheduler  # noqa: SLF001
                for job in scheduler.get_jobs() if scheduler else []:
                    job.func()
                    job.remove()
                steps.append({**step, "writes": list(log), "messages": list(messages)})
                log.clear()
                messages.clear()
            plugin.stop_service()
            files = sorted(str(path.relative_to(ROOT)) for path in ROOT.rglob("*") if path.is_file())
            return {**real, "steps": steps, "final": {"config": plugin.get_config(), "files": files, "clients": {mock.name: mock.state() for mock in mocks}}}

        try:
            return swap(with_clients(real["clients"], work), str(ROOT), "{root}")
        finally:
            shutil.rmtree(ROOT)

    def dashboard(case: dict[str, Any]) -> dict[str, Any]:
        def work(_mocks: list[Mock], _log: list[Any]) -> dict[str, Any]:
            plugin = reset(case["config"])
            plugin.init_plugin(plugin.get_config())
            found = {key: plugin.get_dashboard(key=key) for key in case["keys"]}
            out = {**case, "metas": plugin.get_dashboard_meta(), "shown": {key: value and dict(zip(("cols", "attrs", "elements"), value, strict=True)) for key, value in found.items()}}
            plugin.stop_service()
            return out

        return with_clients(case["clients"], work)

    replayed = [replay(scenario) for scenario in scenarios()]
    boards = [dashboard(case) for case in dashboards()]
    configure_service_directory(configs=lambda *_: [DownloaderConf(name=A, type="qbittorrent", enabled=True, config={"host": "x"}), DownloaderConf(name="停用", type="qbittorrent", enabled=False)],
                                modules=lambda *_: [])
    parsed = []
    for name, settings in CONFIGS.items():
        plugin = reset(settings)
        plugin.init_plugin(plugin.get_config())
        parsed.append({"name": name, "config": settings, "state": plugin.get_state(), "services": [service(item) for item in plugin.get_service()], "saved": plugin.get_config() or {}})
    plugin = reset({})
    plugin.init_plugin({})
    form, model = plugin.get_form()
    configure_service_directory(configs=lambda *_: [], modules=lambda *_: [])
    empty, _ = plugin.get_form()
    attributes = {key: getattr(kind, key) for key in (
        "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}
    next(guard, None)
    monkeypatch.undo()
    return {"scenarios": replayed, "config": {
        "attributes": attributes, "configs": parsed,
        "mappings": [{"text": item, "result": list(plugin._DownloaderHelper__parse_tracker_mappings(item).items())} for item in MAPPINGS],  # noqa: SLF001
        "form": {"downloaders": [A, "停用"], "conf": form, "model": model}, "form_without_downloaders": empty, "dashboards": boards}}


CHILDREN = {"all": child_all}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo", help="MoviePilot-Plugins-Third 的检出目录")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t102")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not args.output_dir or not args.pg_url or not args.plugin_repo:
        parser.error("需要 --plugin-repo、--output-dir 与 --pg-url")
    transfer = _load("export_transfer_api_contract")
    transfer.__file__, transfer.GENERATOR = os.path.abspath(__file__), GENERATOR  # 子进程运行本脚本
    plugin_repo = os.path.abspath(args.plugin_repo)
    env = {"MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix, "CONTRACT_PLUGIN_REPO": plugin_repo}
    data = transfer._run_child("all", python_repo, None, env)  # noqa: SLF001
    source_sha = subprocess.run(["git", "-C", plugin_repo, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    plugin = {"repo": "hotlcc/MoviePilot-Plugins-Third", "sha": source_sha, "path": "plugins.v2/downloaderhelper", "version": data["config"]["attributes"]["plugin_version"]}
    counts = {"scenarios": len(data["scenarios"]), "steps": sum(len(one["steps"]) for one in data["scenarios"]),
              "writes": sum(len(step["writes"]) for one in data["scenarios"] for step in one["steps"])}
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    for name, body in (("scenarios", {"sites": SITES, "scenarios": data["scenarios"]}), ("config", data["config"])):
        extra = {"plugin": plugin, **(counts if name == "scenarios" else {"dashboards": len(body["dashboards"])})}
        document = {"meta": transfer._meta(python_repo, extra), **body}  # noqa: SLF001
        (output / f"{name}.json").write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{counts['scenarios']} 个场景，{counts['steps']} 步，{counts['writes']} 个修改请求，{len(data['config']['dashboards'])} 组仪表盘")
    return 0


if __name__ == "__main__":
    sys.exit(main())
