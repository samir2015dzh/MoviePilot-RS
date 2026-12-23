#!/usr/bin/env python3
"""
从 Python 版导出内置插件“下载任务分类与标签”的契约（工单 #99）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓与插件仓，除本机的模拟 qBittorrent 外不联网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_tag_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/MoviePilot-Plugins \\
        --output-dir contracts/download_tag --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：插件仓 ``plugins.v3/downloadsitetag``（不复制进本仓），主程序的插件基类、``DownloaderHelper``、``Qbittorrent`` 与
``qbittorrentapi``、``MetaInfo``、``DownloadHistoryOper``、插件配置与数据的存取。数据库是一次性库。

替身：模拟 qBittorrent WebUI 按请求修改任务的标签与分类，并记录收到的请求；站点资源、媒体识别与 TMDB 按场景给出结果。

输出：

- ``scenarios.json``：每个场景的下载器、站点、下载历史、配置与插件数据，每一步插件发出的请求序列，结束时的任务、标签定义、
  插件配置与插件数据；
- ``config.json``：配置解析结果与定时服务、Tracker 映射解析、表单。

规范化：登录、版本查询与探测协议的 ``HEAD`` 不记录；``addTags``、``deleteTags`` 里的标签按文字排序（Python 取自集合，次序不固定）。数据全部是合成的。
"""

from __future__ import annotations

import argparse
import atexit
import copy
import importlib.util
import json
import os
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_download_tag_contract.py"
SCRIPTS = Path(__file__).resolve().parent
USERNAME, PASSWORD = "contract", "contract-password"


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
    {"domain": "alpha.example", "name": "甲站"},
    {"domain": "beta.example", "name": "乙站"},
    {"domain": "gamma.example", "name": "丙站新名"},
    {"domain": "ptchdbits.co", "name": "映射站"},
]


def torrent(index: int, name: str, **rest: Any) -> dict[str, Any]:
    """一个合成任务；次序由 ``added_on`` 决定。"""
    return {"hash": f"{index:040x}", "name": name, "size": 1000 + index, "added_on": 1_700_000_000 + index, "tags": "", "category": "",
            "auto_tmm": False, "state": "stalledUP", "progress": 1, "trackers": [], **rest}


def tracker(host: str, tier: Any = 0) -> dict[str, Any]:
    return {"url": f"https://{host}/announce?passkey=contract-passkey", "tier": tier, "status": 2, "msg": ""}


DHT = {"url": "** [DHT] **", "tier": -1, "status": 2, "msg": ""}


def history(index: int, title: str, kind: str = "电影", **rest: Any) -> dict[str, Any]:
    return {"path": "/downloads", "type": kind, "title": title, "torrent_site": "甲站", "media_source": "themoviedb", "media_id": str(100 + index),
            "download_hash": f"{index:040x}", "date": "2026-01-01 00:00:00", **rest}


def client(name: str, *torrents: Any, **rest: Any) -> dict[str, Any]:
    return {"name": name, "torrents": list(torrents), "tags": [], "categories": [], **rest}


def config(**rest: Any) -> dict[str, Any]:
    return {"enabled": True, "enabled_tag": True, "downloaders": ["下载器一"], "tracker_mappings_str": "", "interval": "计划任务", **rest}


EVERYTHING = {"enabled_media_tag": True, "enabled_category": True}
BACKFILL = {"kind": "service", "id": "DownloadSiteTag"}
CLEAN = {"kind": "service", "id": "DeleteUnusedTags"}


def added(index: int, *, site: Any = "甲站", title: Any = "合成电影", kind: Any = "电影", genres: Any = None, downloader: Any = "下载器一") -> dict[str, Any]:
    return {"kind": "event", "data": {
        "hash": f"{index:040x}" if index else None, "downloader": downloader,
        "context": {"torrent_info": {"site_name": site}, "media_info": {"title": title, "type": kind, "genre_ids": genres or []}}}}


def scenarios() -> list[dict[str, Any]]:
    def one(name: str, clients: list[Any], settings: dict[str, Any], *steps: Any, records: Any = (), media: Any = None, data: Any = None,
            foreign: Any = ()) -> dict[str, Any]:
        """``foreign`` 列出不是本插件写法的标签：Python 会当作未使用的标签删掉，Rust 不删。"""
        return {"name": name, "clients": clients, "config": settings, "history": list(records),
                "media": {"recognize": {}, "genres": {}, **(media or {})}, "data": data or {}, "foreign": list(foreign), "steps": list(steps)}

    fail = lambda path, times, status=500: {"path": path, "times": times, "status": status}  # noqa: E731
    return [
        # 添加事件 ----------------------------------------------------------
        one("事件：分类不存在时新建", [client("下载器一", torrent(1, "Movie.2020.1080p", tags="MOVIEPILOT"))], config(**EVERYTHING), added(1)),
        one("事件：带前缀的标签", [client("下载器一", torrent(1, "Movie.2020.1080p", tags="MOVIEPILOT, 手工"), categories=["影片"])],
            config(**EVERYTHING, site_prefix="站点-", media_prefix="剧名-", category_movie="影片"), added(1)),
        one("事件：剧集与动漫", [client("下载器一", torrent(1, "Show.S01"), torrent(2, "Anime.S01"), categories=["电视", "动漫"])], config(**EVERYTHING),
            added(1, title="合成剧集", kind="电视剧", genres=[18]), added(2, title="合成动漫", kind="电视剧", genres=[16, 18])),
        one("事件：任务不存在", [client("下载器一", torrent(1, "Movie.2020.1080p"))], config(**EVERYTHING), added(9)),
        one("事件：信息不全", [client("下载器一", torrent(1, "Movie.2020.1080p"))], config(**EVERYTHING),
            added(0), added(1, downloader=None), added(1, site=None, title=None, kind=None)),
        one("事件：没有选择的下载器", [client("下载器一", torrent(1, "Movie.2020.1080p")), client("下载器二", torrent(2, "Movie.2021.1080p"))],
            config(), added(2, downloader="下载器二"), added(1)),
        one("事件：开关全关", [client("下载器一", torrent(1, "Movie.2020.1080p"))], config(enabled_tag=False), added(1)),
        one("事件：已有分类", [client("下载器一", torrent(1, "Movie.2020.1080p", category="手工分类", auto_tmm=True), categories=["手工分类", "电影"])],
            config(**EVERYTHING), added(1)),
        one("事件：重复投递", [client("下载器一", torrent(1, "Movie.2020.1080p"), categories=["电影"])], config(**EVERYTHING), added(1), added(1)),
        one("事件：系列类型", [client("下载器一", torrent(1, "Movies.2020.1080p"), categories=["电视"])], config(**EVERYTHING), added(1, kind="系列")),
        # 补全 --------------------------------------------------------------
        one("补全：多下载器", [
            client("下载器一", torrent(2, "Movie.Two", tags="MOVIEPILOT"), torrent(1, "Show.One", tags="已整理, 手工"), categories=["电影", "电视"]),
            client("下载器二", torrent(3, "Movie.Three")), client("下载器三", torrent(4, "Movie.Four")), client("没连上", torrent(5, "Movie.Five"), connected=False)],
            config(**EVERYTHING, downloaders=["下载器二", "下载器一", "没连上", "没有的"]), BACKFILL, BACKFILL,
            records=[history(1, "剧集一", "电视剧", media_id="201"), history(2, "电影二"), history(3, "电影三", torrent_site="乙站"), history(4, "电影四"),
                     history(5, "电影五")],
            media={"genres": {"201": [18]}}),
        one("补全：不碰别人的标签", [client(
            "下载器一", torrent(1, "Movie.One", tags="刷流-甲站, H&R, MOVIEPILOT, 已整理"), torrent(2, "Movie.Two", tags="站点/甲站, BT"),
            torrent(3, "Movie.Three", tags="甲站, 我的收藏"), torrent(4, "Movie.Four", tags="JackettIndexers"))], config(enabled_media_tag=True), BACKFILL,
            records=[history(index, f"电影{index}") for index in range(1, 5)]),
        one("补全：换成带前缀的标签", [client(
            "下载器一", torrent(1, "Movie.One", tags="甲站, 电影一, 我的甲站, 手工"), torrent(2, "Movie.Two", tags="站点-甲站, 电影二"),
            torrent(3, "Movie.Three", tags="站点-乙站, 甲站"))],
            config(enabled_media_tag=True, site_prefix="站点-", media_prefix="剧名-"), BACKFILL, BACKFILL,
            records=[history(1, "电影一"), history(2, "电影二"), history(3, "电影三")]),
        one("补全：开关关着的旧标签", [client("下载器一", torrent(1, "Movie.One", tags="甲站, 电影一"))],
            config(enabled_tag=True, enabled_media_tag=False, site_prefix="站点-", media_prefix="剧名-"), BACKFILL, records=[history(1, "电影一")]),
        one("补全：站点改名", [client(
            "下载器一", torrent(1, "Movie.One", tags="丙站旧名"), torrent(2, "Movie.Two", tags="丙站旧名", trackers=[tracker("tracker.gamma.example")]))],
            config(), BACKFILL, records=[history(1, "电影一", torrent_site="丙站旧名")]),
        one("补全：辅种", [
            client("下载器一", torrent(1, "Movie.One", size=5000), torrent(2, "Movie.One", size=5000, trackers=[DHT, tracker("tracker.beta.example")]),
                   torrent(3, "Movie.One", size=5001, trackers=[tracker("tracker.beta.example")]),
                   torrent(4, "Movie.One", size=5000, added_on=1, trackers=[tracker("t.chdbits.xyz")]), categories=["电影"]),
            client("下载器二", torrent(5, "Movie.One", size=5000, trackers=[tracker("tracker.none.example"), tracker("alpha.example", 1)]))],
            config(**EVERYTHING, downloaders=["下载器一", "下载器二"], category_movie="电影"), BACKFILL, records=[history(1, "电影一")]),
        one("补全：无法识别的任务", [client(
            "下载器一", torrent(1, "Unknown.One"), torrent(2, "Unknown.Two", trackers=[tracker("tracker.none.example")]),
            torrent(3, "", trackers=[tracker("tracker.alpha.example")]), torrent(4, "Zero", size=0, trackers=[DHT, tracker("mapped.example:8443")]))],
            config(**EVERYTHING, tracker_mappings_str="mapped.example -> beta.example\n# 注释\nchdbits.xyz -> alpha.example"), BACKFILL),
        one("补全：只有映射规则", [client("下载器一", torrent(1, "Movie.One", trackers=[tracker("pt.chdbits.xyz")]), torrent(2, "Movie.Two", trackers=[tracker("tracker.cinefiles.info")]))],
            config(tracker_mappings_str="chdbits.xyz -> alpha.example"), BACKFILL),
        one("补全：识别剧名", [client(
            "下载器一", torrent(1, "Night.Train.S01.2021.1080p.WEB-DL"), torrent(2, "Night.Train.S01.2021.2160p.WEB-DL", tags="夜车"),
            torrent(3, "Lost.Film.1999.1080p.BluRay"), torrent(4, "Broken.Film.2001.1080p.BluRay"), torrent(5, "Cached.Film.2002.1080p.BluRay"),
            torrent(6, "Movie.Six"))],
            config(enabled_media_tag=True, enabled_media_recognize=True), BACKFILL, BACKFILL, records=[history(6, "电影六")],
            media={"recognize": {"Night Train": {"title": "长夜列车", "names": ["夜车", "Night Train"]}, "Lost Film": None, "Broken Film": "error"}},
            data={"MediaTitleCacheV2": {'["Cached Film", "2002", "MediaType.UNKNOWN"]': {"title": "缓存电影", "names": []}}}),
        one("补全：识别剧名带前缀", [client("下载器一", torrent(1, "Night.Train.S01.2021.1080p.WEB-DL", tags="夜车"), torrent(2, "Night.Train.S01.2021.2160p.WEB-DL", tags="剧名-Night Train"))],
            config(enabled_media_tag=True, enabled_media_recognize=True, media_prefix="剧名-"), BACKFILL,
            media={"recognize": {"Night Train": {"title": "长夜列车", "names": ["夜车", "Night Train"]}}}),
        one("补全：分类", [client(
            "下载器一", torrent(1, "One", auto_tmm=True), torrent(2, "Two", category="手工分类", auto_tmm=True), torrent(3, "Three"), torrent(4, "Four"),
            torrent(5, "Five"), torrent(6, "Six"), categories=["手工分类", "电视"])],
            config(enabled_tag=False, enabled_category=True), BACKFILL, BACKFILL,
            records=[history(1, "一"), history(2, "二"), history(3, "三", "电视剧", media_id="203"), history(4, "四", "电视剧", media_id="204"),
                     history(5, "五", "电视剧", media_source="douban", media_id="205"), history(6, "六", "电视剧", media_source=None, media_id=None)],
            media={"genres": {"203": [16], "204": None}}),
        one("补全：系列与未知类型", [client("下载器一", torrent(1, "One"), torrent(2, "Two"), categories=["电视"])], config(enabled_tag=False, enabled_category=True),
            BACKFILL, records=[history(1, "一", "系列"), history(2, "二", "未知")]),
        one("补全：查询任务失败", [client("下载器一", torrent(1, "One"), fail=[fail("torrents/info", 2)]), client("下载器二", torrent(2, "Two"))],
            config(downloaders=["下载器一", "下载器二"]), BACKFILL, records=[history(1, "一"), history(2, "二")]),
        one("补全：单个任务失败", [client(
            "下载器一", torrent(1, "One"), torrent(2, "Two", trackers=[tracker("alpha.example")]), torrent(3, "Three"),
            fail=[fail("torrents/addTags", 1, 409), fail("torrents/trackers", 1, 404)])],
            config(), BACKFILL, records=[history(1, "一"), history(3, "三")]),
        one("补全：没有任务", [client("下载器一", tags=["甲站"])], config(enabled_del_tags=True), BACKFILL),
        # 清理未使用的标签 ----------------------------------------------------
        one("清理：补全之后", [client(
            "下载器一", torrent(1, "One", tags="甲站, 一"), tags=["乙站", "二", "手工", "MOVIEPILOT", "已整理", "刷流-甲站", "站点/乙站", "别的站"])],
            config(enabled_media_tag=True, enabled_del_tags=True), BACKFILL, records=[history(1, "一"), history(2, "二")],
            foreign=["手工", "MOVIEPILOT", "已整理", "刷流-甲站", "站点/乙站", "别的站"]),
        one("清理：任务删除之后", [
            client("下载器一", torrent(1, "One", tags="站点-甲站"), torrent(2, "Two", tags="站点-乙站, 手工"), torrent(3, "Three", tags="站点-旧站")),
            client("下载器二", torrent(4, "Four", tags="站点-甲站"))],
            config(enabled_del_tags=True, site_prefix="站点-", downloaders=["下载器一", "下载器二"]), CLEAN, {"kind": "remove", "client": "下载器一", "index": 2}, CLEAN,
            {"kind": "restart", "client": "下载器一"}, {"kind": "remove", "client": "下载器一", "index": 3}, CLEAN, CLEAN,
            records=[history(3, "三", torrent_site="旧站")], foreign=["手工"]),
        one("清理：都不是本插件的", [client("下载器一", torrent(1, "One"), tags=["手工", "电影二"])],
            config(enabled_media_tag=False, enabled_del_tags=True, enabled_tag=False), {"kind": "remove", "client": "下载器一", "index": 9}, CLEAN,
            records=[history(2, "电影二")], foreign=["手工", "电影二"]),
        one("清理：标签都在用", [client("下载器一", torrent(1, "One", tags="甲站, 手工"))], config(enabled_del_tags=True), BACKFILL, records=[history(1, "一")]),
        # 配置 --------------------------------------------------------------
        one("停用时立即运行一次", [client("下载器一", torrent(1, "One"))], config(enabled=False, onlyonce=True), {"kind": "once"}, records=[history(1, "一")]),
        one("旧版配置", [client("下载器一", torrent(1, "One", trackers=[tracker("t.chdbits.xyz")]))],
            {"enabled": True, "onlyonce": False, "interval": "固定间隔", "interval_cron": "", "interval_time": "3", "interval_unit": "小时", "enabled_media_tag": False,
             "enabled_tag": True, "enabled_category": False, "category_movie": "", "category_tv": None, "category_anime": "动漫", "downloaders": ["下载器一"]}, BACKFILL),
        one("没有选择下载器", [client("下载器一", torrent(1, "One"))], config(downloaders=[]), BACKFILL, added(1)),
    ]


CONFIGS: dict[str, Any] = {
    "没有配置": {},
    "缺省": {"enabled": True, "tracker_mappings_str": ""},
    "禁用定时": {"enabled": True, "interval": "禁用", "tracker_mappings_str": ""},
    "停用": {"enabled": False, "enabled_del_tags": True, "tracker_mappings_str": ""},
    "空文字": {"enabled": 1, "interval": "", "interval_cron": None, "interval_time": "", "interval_unit": "", "category_movie": "", "site_prefix": None,
            "media_prefix": None, "tracker_mappings_str": None, "downloaders": None},
    "清理加计划": {"enabled": True, "enabled_del_tags": True, "interval_cron": "*/30 1-5 * * mon", "tracker_mappings_str": "a -> b"},
    "间隔小时": {"enabled": True, "interval": "固定间隔", "interval_time": "12", "tracker_mappings_str": ""},
    "间隔小时数字": {"enabled": True, "interval": "固定间隔", "interval_time": 2.9, "tracker_mappings_str": ""},
    "间隔写错": {"enabled": True, "interval": "固定间隔", "interval_time": "六", "tracker_mappings_str": ""},
    "间隔分钟": {"enabled": True, "interval": "固定间隔", "interval_time": " 45 ", "interval_unit": "分钟", "tracker_mappings_str": ""},
    "间隔分钟太短": {"enabled": True, "interval": "固定间隔", "interval_time": 1, "interval_unit": "分钟", "tracker_mappings_str": ""},
    "真假写成文字": {"enabled": "false", "enabled_tag": 0, "enabled_media_tag": "x", "enabled_category": [], "tracker_mappings_str": ""},
    "覆盖默认映射": {"enabled": True, "site_prefix": "站点/", "tracker_mappings_str": "new.example -> x.example\nchdbits.xyz -> y.example"},
}

MAPPINGS = [
    "", "   \n\n", "# 只有注释", "a.example -> b.example", "a.example->b.example\r\n  c.example  →  d.example  ", "a.example : b.example", "a.example：b.example",
    "a.example b.example c.example", "a.example", "-> b.example", "a.example ->", "a -> b -> c", "a:1 -> b", "a → b : c", "a -> 1\nb -> 2\na -> 3",
    "https://a.example -> b.example", "a.example\tb.example",
]

NAMES = [
    "Night.Train.S01.2021.1080p.WEB-DL", "长夜列车.Night.Train.2021.S01E02.1080p", "[合成字幕组] 合成动画 [01][1080p]", "合成电影 2020 1080p BluRay", "Movie \"Quoted\" 2019",
    "1080p", "", "合成.纪录片.全8集.2018.4K",
]


# ---------------------------------------------------------------------------
# 模拟 qBittorrent
# ---------------------------------------------------------------------------
class Mock:
    """按请求修改任务的模拟 WebUI；Rust 端 ``tests/support/webui.rs`` 的行为与它相同。"""

    def __init__(self, spec: dict[str, Any], log: list[Any]) -> None:
        self.name = spec["name"]
        self.torrents = copy.deepcopy(spec["torrents"])
        self.categories = list(spec["categories"])
        self.tags = sorted({*spec["tags"], *(tag for item in self.torrents for tag in self.split(item["tags"]))})
        self.fail = copy.deepcopy(spec.get("fail", []))
        self.rid, self.removed, self.full = 0, [], True
        self.log = log

    @staticmethod
    def split(tags: str) -> list[str]:
        return [tag.strip() for tag in tags.split(",") if tag.strip()]

    def chosen(self, form: dict[str, str]) -> list[Any]:
        hashes = form.get("hashes")
        return [item for item in self.torrents if hashes is None or item["hash"] in hashes.split("|")]

    def answer(self, path: str, form: dict[str, str]) -> tuple[int, Any]:
        for item in self.fail:
            if item["path"] == path and item["times"] > 0:
                item["times"] -= 1
                return item["status"], "scripted failure"
        tags = self.split(form.get("tags", ""))
        if path == "torrents/info":
            return 200, [{key: value for key, value in item.items() if key != "trackers"} for item in self.chosen(form)]
        if path == "torrents/tags":
            return 200, self.tags
        if path == "torrents/trackers":
            found = [item for item in self.torrents if item["hash"] == form.get("hash")]
            return (200, found[0]["trackers"]) if found else (404, "Not Found")
        if path == "torrents/addTags":
            self.tags = sorted({*self.tags, *tags})
            for item in self.chosen(form):
                item["tags"] = ", ".join(sorted({*self.split(item["tags"]), *tags}))
        elif path in ("torrents/removeTags", "torrents/deleteTags"):
            if path == "torrents/deleteTags":
                self.tags = [tag for tag in self.tags if tag not in tags]
            for item in self.torrents if path == "torrents/deleteTags" else self.chosen(form):
                item["tags"] = ", ".join(tag for tag in self.split(item["tags"]) if tag not in tags)
        elif path == "torrents/setCategory":
            if form["category"] not in self.categories:
                return 409, "Incorrect category name"
            for item in self.chosen(form):
                item["category"] = form["category"]
        elif path == "torrents/createCategory":
            if form["category"] in self.categories:
                return 409, "Unable to create category"
            self.categories.append(form["category"])
        elif path == "sync/maindata":
            data: dict[str, Any] = {"rid": self.rid + 1}
            if self.full or form.get("rid") != str(self.rid):
                data["full_update"] = True
            elif self.removed:
                data["torrents_removed"] = self.removed
            self.rid, self.removed, self.full = self.rid + 1, [], False
            return 200, data
        else:
            return 404, "Not Found"
        return 200, ""

    def request(self, method: str, path: str, form: dict[str, str]) -> tuple[int, Any]:
        if method == "HEAD":
            return 200, ""  # 重试前探测协议
        if path == "auth/login":
            return 200, "Ok."
        if path == "app/version":
            return 200, "v5.0.0"
        if path == "app/webapiVersion":
            return 200, "2.11.2"
        shown = dict(form)
        if path in ("torrents/addTags", "torrents/deleteTags"):
            shown["tags"] = ",".join(sorted(shown["tags"].split(",")))
        self.log.append({"client": self.name, "method": method, "path": path, "form": shown})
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

    def state(self) -> dict[str, Any]:
        return {"torrents": [{key: item[key] for key in ("hash", "tags", "category")} for item in self.torrents], "tags": self.tags, "categories": self.categories}


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
def child_all(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    python_repo = payload["python_repo"]
    sys.path.insert(0, python_repo)
    import tests.conftest as conftest  # noqa: PLC0415  导入时建好一次性库
    from app.testing import bootstrap  # noqa: PLC0415
    from app.testing.network import block_real_network  # noqa: PLC0415

    fixture = conftest.configure_plugin_system_services
    wiring = getattr(fixture, "_get_wrapped_function", lambda: fixture.__wrapped__)()()
    next(wiring)
    bootstrap._expose_plugin_source(Path(os.environ["CONTRACT_PLUGIN_REPO"]) / "plugins.v3")  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    import pytest  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    monkeypatch = pytest.MonkeyPatch()
    guard = block_real_network.__wrapped__(monkeypatch)
    next(guard)
    from app.application.service import configure_service_directory  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.modules.qbittorrent.qbittorrent import Qbittorrent  # noqa: PLC0415
    from app.plugins import downloadsitetag as module  # noqa: PLC0415
    from app.schemas.system import DownloaderConf  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415
    from app.sdk.plugin import base as plugin_base  # noqa: PLC0415

    calls: list[Any] = []
    current: dict[str, Any] = {"media": {"recognize": {}, "genres": {}}, "sites": SITES}

    class Chain:
        """媒体识别与 TMDB 的替身。"""

        @staticmethod
        def recognize_media(meta: Any, mtype: Any, cache: bool) -> Any:
            assert mtype == meta.type and cache
            calls.append({"recognize": [meta.name, meta.year, str(meta.type)]})
            found = current["media"]["recognize"].get(meta.name)
            if found == "error":
                raise ConnectionError("合成的识别失败")
            return SimpleNamespace(**found) if found else None

        @staticmethod
        def tmdb_info(tmdbid: Any, mtype: Any) -> Any:
            calls.append({"genres": [str(tmdbid), str(mtype)]})
            genres = current["media"]["genres"].get(str(tmdbid))
            return None if genres is None else {"genre_ids": genres}

    class Sites:
        """站点资源的替身。"""

        @staticmethod
        def get_indexers() -> list[Any]:
            return copy.deepcopy(current["sites"])

        @staticmethod
        def get_indexer(domain: str) -> Any:
            return next((dict(site) for site in current["sites"] if site["domain"] == domain), None)

    plugin_base.PluginChain = Chain  # type: ignore[assignment,misc]
    module.SitesHelper = Sites

    def rows(sql: str, **values: Any) -> list[Any]:
        with SessionFactory() as session:
            found = [dict(row) for row in session.execute(text(sql), values).mappings()] if sql.startswith("SELECT") else session.execute(text(sql), values) and []
            session.commit()
            return found

    def reset(settings: Any, data: dict[str, Any], records: list[Any]) -> Any:
        for table in ("plugindata", "plugininstance", "downloadhistory"):
            rows(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        for record in records:
            rows(f"INSERT INTO downloadhistory ({', '.join(record)}) VALUES ({', '.join(':' + key for key in record)})", **record)  # noqa: S608
        calls.clear()
        plugin = module.DownloadSiteTag()
        for key, value in data.items():
            plugin.save_data(key, value)
        if settings:
            plugin.update_config(copy.deepcopy(settings))
        return plugin

    def saved(plugin: Any) -> dict[str, Any]:
        return {"config": plugin.get_config() or {}, "data": {row["key"]: row["value"] for row in rows("SELECT key, value FROM plugindata ORDER BY id")}}

    def replay(scenario: dict[str, Any]) -> dict[str, Any]:
        log: list[Any] = []
        mocks = [Mock(spec, log) for spec in scenario["clients"]]
        servers = [mock.serve() for mock in mocks]
        current["media"] = scenario["media"]
        try:
            instances, configs = {}, []
            for spec, server in zip(scenario["clients"], servers, strict=True):
                if spec.get("connected", True) is False:
                    server.shutdown()
                    server.server_close()
                values = {"host": "127.0.0.1", "port": server.server_address[1], "username": USERNAME, "password": PASSWORD}
                instances[spec["name"]] = Qbittorrent(**values)
                configs.append(DownloaderConf(name=spec["name"], type="qbittorrent", enabled=True, config=values))
            configure_service_directory(configs=lambda *_: configs, modules=lambda *_: [SimpleNamespace(get_instances=lambda: instances)])
            plugin = reset(scenario["config"], scenario["data"], scenario["history"])
            log.clear()

            def taken() -> dict[str, Any]:
                out = {"requests": list(log), "calls": list(calls)}
                log.clear()
                calls.clear()
                return out

            plugin.init_plugin(plugin.get_config())
            initial = taken()
            steps = []
            for step in scenario["steps"]:
                mock = next((mock for mock in mocks if mock.name == step.get("client")), None)
                if step["kind"] == "service":
                    next(item for item in plugin.get_service() if item["id"] == step["id"])["func"]()
                elif step["kind"] == "once":
                    (job,) = plugin._scheduler.get_jobs()  # noqa: SLF001
                    job.func()
                    plugin.stop_service()
                elif step["kind"] == "remove":
                    gone = f"{step['index']:040x}"
                    mock.torrents = [item for item in mock.torrents if item["hash"] != gone]
                    mock.removed.append(gone)
                elif step["kind"] == "restart":
                    mock.full, mock.rid, mock.removed = True, 0, []
                else:
                    data = copy.deepcopy(step["data"])
                    media = data["context"]["media_info"]
                    media["type"] = MediaType(media["type"]) if media["type"] else None
                    data["context"] = SimpleNamespace(torrent_info=SimpleNamespace(**data["context"]["torrent_info"]), media_info=SimpleNamespace(**media))
                    plugin.download_added(SimpleNamespace(event_data=data))
                steps.append({"step": step, **taken()})
            plugin.stop_service()
            return {**scenario, "init": initial, "steps": steps, "final": {**saved(plugin), "clients": {mock.name: mock.state() for mock in mocks}}}
        finally:
            for server in servers:
                server.shutdown()
                server.server_close()

    replayed = [replay(scenario) for scenario in scenarios()]

    def service(item: dict[str, Any]) -> dict[str, Any]:
        return {"id": item["id"], "name": item["name"], "trigger": str(item["trigger"]), "kwargs": item["kwargs"]}

    configure_service_directory(configs=lambda *_: [DownloaderConf(name="下载器一", type="qbittorrent", enabled=True), DownloaderConf(name="停用的", type="qbittorrent", enabled=False)],
                                modules=lambda *_: [])
    parsed = []
    for name, settings in CONFIGS.items():
        plugin = reset(settings, {}, [])
        plugin.init_plugin(plugin.get_config())
        fields = {key: getattr(plugin, f"_{key}") for key in (
            "interval", "interval_cron", "interval_time", "interval_unit", "category_movie", "category_tv", "category_anime")}
        flags = {key: bool(getattr(plugin, f"_{key}")) for key in (
            "enabled", "enabled_media_tag", "enabled_media_recognize", "enabled_tag", "enabled_category", "enabled_del_tags")}
        parsed.append({"name": name, "config": settings, "fields": fields, "flags": flags, "prefixes": [plugin._site_prefix or "", plugin._media_prefix or ""],  # noqa: SLF001
                       "trackers": list(plugin._tracker_mappings.items()), "services": [service(item) for item in plugin.get_service()],  # noqa: SLF001
                       "saved": saved(plugin)["config"]})
    plugin = reset({}, {}, [])
    form, model = plugin.get_form()
    keys = []
    for name in NAMES:
        plugin = reset({}, {}, [])
        plugin._recognize_media_title(name, [])  # noqa: SLF001
        keys.append({"name": name, "keys": list((plugin.get_data("MediaTitleCacheV2") or {}))})
    attributes = {key: getattr(module.DownloadSiteTag, key) for key in (
        "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}
    next(guard, None)
    monkeypatch.undo()
    return {"scenarios": replayed, "config": {
        "attributes": attributes, "configs": parsed, "mappings": [{"text": item, "result": list(module.DownloadSiteTag._parse_tracker_mappings(item).items())} for item in MAPPINGS],  # noqa: SLF001
        "cache_keys": keys, "form": {"conf": form, "model": model}}}


CHILDREN = {"all": child_all}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo", help="MoviePilot-Plugins 的检出目录")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t99")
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
    source = subprocess.run(["git", "-C", plugin_repo, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    plugin = {"repo": "jxxghp/MoviePilot-Plugins", "sha": source, "path": "plugins.v3/downloadsitetag", "version": data["config"]["attributes"]["plugin_version"]}
    count = len(data["scenarios"])
    requests = sum(len(item["requests"]) for one in data["scenarios"] for item in (one["init"], *one["steps"]))
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    for name, body in (("scenarios", {"sites": SITES, "scenarios": data["scenarios"]}), ("config", data["config"])):
        extra = {"plugin": plugin, **({"scenarios": count, "requests": requests} if name == "scenarios" else {})}
        document = {"meta": transfer._meta(python_repo, extra), **body}  # noqa: SLF001
        (output / f"{name}.json").write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{count} 个场景，{requests} 个请求")
    return 0


if __name__ == "__main__":
    sys.exit(main())
