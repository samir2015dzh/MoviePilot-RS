#!/usr/bin/env python3
"""
从 Python 版导出内置插件“TMDB 剧集组刮削”的契约（工单 #103）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓与插件仓，不联网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_episode_group_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/jxxghp/MoviePilot-Plugins \\
        --output-dir contracts/episode_group --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：插件仓 ``plugins.v3/episodegroupmeta``（不复制进本仓），主程序的插件基类、``Emby`` 客户端、``MediaInfo``、插件配置与数据的
存取。数据库是一次性库。替身：本机的 Emby（按请求改内存里的条目）、TMDB 剧集组、图片下载、媒体目录的存取（临时目录）、消息。

输出：

- ``scenarios.json``：每个场景的材料与每一步之后的 Emby 请求、下载的图片、条目、媒体目录、数据、消息；
- ``config.json``：登记信息、接口、配置解析、旧数据迁移、数据页、表单、去抖状态机的逐步结果。

临时目录写成 ``ROOT``，密钥写成 ``KEY``。数据全部是合成的。
"""

from __future__ import annotations

import argparse
import atexit
import base64
import copy
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qsl, unquote, urlsplit

GENERATOR = "scripts/export_episode_group_contract.py"
SCRIPTS = Path(__file__).resolve().parent
KEY = "contract-emby-key"
TITLE = "合成剧"
# 改写条目时服务器自己维护、不看提交内容的字段
OWNED = ("Type", "Path", "SeriesId", "ImageTags", "UserData", "LocationType")


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


# ---------------------------------------------------------------------------
# 材料
# ---------------------------------------------------------------------------
def jpeg(name: str) -> bytes:
    """1×1 的 JPEG，注释段里是名称，用来分清是哪一张。"""
    note = name.encode()
    return (b"\xff\xd8\xff\xfe" + (len(note) + 2).to_bytes(2, "big") + note
            + b"\xff\xc0\x00\x0b\x08\x00\x01\x00\x01\x01\x01\x11\x00\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x00\xff\xd9")


def series(item: str = "s1", name: str = TITLE, year: int | None = 2024, tmdb: Any = "101", **rest: Any) -> dict[str, Any]:
    ids = {} if tmdb is None else {"Tmdb": tmdb}
    return {"Id": item, "Type": "Series", "Name": name, "ProductionYear": year, "ProviderIds": ids, "ImageTags": {}, **rest}


def held(number: int, season: int = 1, show: str = "s1", image: bool = True, **rest: Any) -> dict[str, Any]:
    """库里的一集：标题、简介与图片都是 Emby 自己刮削的。"""
    return {"Id": f"{show}-{season}-{number}", "Type": "Episode", "SeriesId": show, "Name": f"旧标题{number}", "Overview": f"旧简介{number}",
            "ParentIndexNumber": season, "IndexNumber": number, "CommunityRating": 5.0, "LockData": False, "LockedFields": [],
            "SortName": f"旧排序{number}", "ProviderIds": {"Tvdb": str(number)}, "PremiereDate": "2024-01-01T00:00:00.0000000Z", "Genres": ["剧情"],
            "Tags": ["所有者的标签"], "ProductionLocations": ["日本"], "EndDate": "2024-01-02T00:00:00.0000000Z", "AirsBeforeSeasonNumber": 2,
            "Path": f"/media/{TITLE}/Season {season}/{TITLE} - S{season:02d}E{number:02d}.mkv", "ImageTags": {"Primary": "scraped"} if image else {},
            "UserData": {"Played": True}, "MediaSources": [{"Id": "m"}], **rest}


def tmdb(number: int, order: int, **rest: Any) -> dict[str, Any]:
    """剧集组里的一集。"""
    return {"id": number, "order": order, "name": f"新标题{number}", "overview": f"新简介{number}", "still_path": f"/a{number}.jpg", "vote_average": 8.5,
            "episode_number": number, "season_number": 9, "show_id": 101, "air_date": "2024-01-01", **rest}


def season(order: int, *numbers: int, **rest: Any) -> dict[str, Any]:
    return {"id": f"part{order}", "name": f"第 {order} 部分", "order": order, "episodes": [tmdb(number, index, **rest) for index, number in enumerate(numbers)]}


def group(index: int = 1, name: str = "甲", **rest: Any) -> dict[str, Any]:
    return {"id": f"g{index}", "name": name, "type": 1, "description": "", "group_count": 1, "episode_count": 3, "network": None, **rest}


def config(**rest: Any) -> dict[str, Any]:
    return {"enabled": True, "notify": True, "autorun": True, "ignorelock": False, "delay": 0, "debounce_max": 10, "allowlist": "", **rest}


def event(**rest: Any) -> dict[str, Any]:
    return {"event": {"type": "电视剧", "title": TITLE, "year": "2024", "media_source": "themoviedb", "media_id": "101", "tmdb_id": 101, "imdb_id": "tt101", **rest}}


def start(group_id: str = "g1", media_id: str = "101", source: str = "themoviedb") -> dict[str, Any]:
    return {"api": "start_rt", "query": {"media_source": source, "media_id": media_id, "group_id": group_id}}


def delete(media_id: str = "101", source: str = "themoviedb") -> dict[str, Any]:
    return {"api": "delete_media_database", "query": {"media_source": source, "media_id": media_id}}


def edit(item: str, **fields: Any) -> dict[str, Any]:
    """所有者在 Emby 里改了条目。"""
    return {"edit": item, "fields": fields}


def record(**rest: Any) -> dict[str, Any]:
    media = {"type": "电视剧", "title": TITLE, "year": "2024", "media_source": "themoviedb", "media_id": "101", "detail_link": "https://www.themoviedb.org/tv/101"}
    return {"tmdb:101": {"episode_groups": [group(), group(2, "乙")], "mediainfo_dict": {**media, **rest}}}


def scene(name: str, steps: list[Any], **rest: Any) -> dict[str, Any]:
    return {"name": name, "config": config(), "data": {}, "items": [series(), held(1), held(2), held(3)], "hidden": 0, "faults": {}, "groups": [group()],
            "seasons": {"g1": [season(1, 11, 12, 13)]}, "files": [], "steps": steps, **rest}


def library(*numbers: int, **rest: Any) -> list[Any]:
    return [series(), *(held(number, **rest) for number in numbers)]


LOCKED = {"LockData": True, "LockedFields": ["Name", "Overview"]}
VIDEO = f"library/{TITLE}/Season 1/{TITLE} - S01E0"
MAPPED = {"local_image_storage": "local", "local_image_mapping": "/media=ROOT/library"}


def scenarios() -> list[dict[str, Any]]:
    auto = [event()]
    manual = {"config": config(autorun=False), "data": record()}
    one = {"items": library(1), "seasons": {"g1": [season(1, 11)]}}
    videos = [f"{VIDEO}{number}.mkv" for number in (1, 2, 3)]
    return [
        # 对应
        scene("自动：集数相等", auto),
        scene("自动：从第 0 集开始", auto, items=library(0, 1, 2)),
        scene("自动：只有后半季", auto, items=library(13, 14, 15)),
        scene("自动：中间缺一集", auto, items=library(1, 2, 4)),
        scene("自动：集数不等", auto, items=library(1, 2)),
        scene("自动：只有对得上的那一季", auto, items=[*library(1, 2, 3), held(1, 2)], seasons={"g1": [season(1, 11, 12, 13), season(2, 14, 15)]}),
        scene("自动：第二个剧集组对得上", auto, groups=[group(), group(2, "乙")], seasons={"g1": [season(1, 11)], "g2": [season(1, 21, 22, 23)]}),
        scene("自动：两个剧集组都对得上", auto, groups=[group(), group(2, "乙")], seasons={"g1": [season(1, 11, 12, 13)], "g2": [season(1, 13, 12, 11)]}),
        scene("自动：同一集分在两季", auto, items=[*library(1), held(1, 2)], groups=[group(), group(2, "乙")], seasons={"g1": [season(1, 11)], "g2": [season(2, 11)]}),
        scene("自动：一个剧集组查询失败", auto, groups=[group(), group(2, "乙")]),
        scene("手动：集数相等", [start()], **manual),
        scene("手动：另一个剧集组", [start("g2")], **{**manual, "seasons": {"g1": [season(1, 11, 12, 13)], "g2": [season(1, 21, 22, 23)]}}),
        scene("手动：缺前面的集", [start()], items=library(2, 3), **manual),
        scene("手动：中间缺一集", [start()], items=library(1, 3), **manual),
        scene("手动：库里多一集", [start()], items=library(1, 2, 3, 4), **manual),
        scene("手动：从第 0 集开始", [start()], items=library(0, 1, 2), **manual),
        scene("手动：另有第 0 集特别篇", [start()], items=library(0, 1, 2, 3), **manual),
        scene("手动：两季", [start()], items=[*library(1, 2), held(1, 2)], seasons={"g1": [season(1, 11, 12), season(2, 13)]}, **manual),
        scene("文件名里的季集号优先", auto, items=[series(), *(held(number, ParentIndexNumber=5, IndexNumber=number + 20) for number in (1, 2, 3))]),
        scene("季目录与记录的集号", auto, items=[series(), *(held(number, 2, Path=f"/media/{TITLE}/Season 01/第{number}集.mkv") for number in (1, 2, 3))]),
        scene("同一集有两个条目", auto, items=[*library(1, 2, 3), held(2, Id="s1-1-2b")]),
        scene("两集在一个文件里", auto, items=[series(), held(1, Path=f"/media/{TITLE}/{TITLE} - S01E01-E02.mkv", IndexNumberEnd=2), held(3)]),
        # 内容
        scene("标题与简介是空的", auto, seasons={"g1": [season(1, 11, 12, 13, name="", overview="")]}),
        scene("简介是空的", auto, seasons={"g1": [season(1, 11, 12, 13, overview="")]}),
        scene("没有评分与图片", auto, seasons={"g1": [season(1, 11, 12, 13, vote_average=0, still_path=None)]}),
        scene("剧集组是空的", auto, seasons={"g1": []}),
        # 找剧
        scene("找剧：编号不一致", auto, items=[series(tmdb="999"), held(1), held(2), held(3)]),
        scene("找剧：没有编号，标题年份一致", auto, items=[series(tmdb=None), held(1), held(2), held(3)]),
        scene("找剧：没有编号，年份不同", auto, items=[series(tmdb=None, year=2020), held(1), held(2), held(3)]),
        scene("找剧：两部同名，都没有编号", auto, items=[series(tmdb=None), *(held(number) for number in (1, 2, 3)), series("s2", tmdb=None), *(held(number, show="s2") for number in (1, 2, 3))]),
        scene("找剧：两部同名，前一部编号一致", auto, items=[*library(1, 2, 3), series("s2", tmdb="999"), *(held(number, show="s2") for number in (1, 2, 3))]),
        scene("找剧：两部同名，后一部编号一致", auto, items=[series(tmdb="999"), held(1), held(2), held(3), series("s2"), *(held(number, show="s2") for number in (1, 2, 3))]),
        scene("找剧：编号一致但标题不同", auto, items=[series(name="合成剧 别名"), held(1), held(2), held(3)]),
        scene("找剧：没有年份", [event(year=None)]),
        scene("找剧：标题有特殊字符", [event(title="甲&乙 #1")], items=[series(name="甲&乙 #1"), held(1), held(2), held(3)]),
        scene("找剧：搜索失败", auto, faults={"GET /emby/Items": 500}),
        scene("找剧：条目查询失败", auto, items=[series(tmdb="999"), held(1), held(2), held(3)], faults={"GET /emby/Users/user-1/Items/s1": 500}),
        scene("找剧：不在库里", auto, items=[]),
        # 不完整与失败
        scene("分集列表没有取全", auto, hidden=9),
        scene("分集列表查询失败", auto, faults={"GET /emby/Shows/s1/Episodes": 500}),
        scene("一集查询失败", auto, faults={"GET /emby/Users/user-1/Items/s1-1-2": 404}),
        scene("一集写入失败", auto, faults={"POST /emby/Items/s1-1-2": 500}),
        scene("全部写入失败", auto, faults={f"POST /emby/Items/s1-1-{number}": 500 for number in (1, 2, 3)}),
        scene("一张图上传失败", auto, faults={"POST /emby/Items/s1-1-2/Images/Primary": 500}),
        # 重复执行与锁定
        scene("重复入库", [event(), event()]),
        scene("重复入库：所有者换过图", [event(), edit("s1-1-2", ImageTags={"Primary": "owner"}), event()]),
        scene("锁定且有图", auto, items=[series(), *(held(number, **LOCKED) for number in (1, 2, 3))]),
        scene("锁定但没有图", auto, items=[series(), *(held(number, image=False, **LOCKED) for number in (1, 2, 3))]),
        scene("只锁定标题与简介两项", auto, items=[series(), *(held(number, image=False, LockedFields=["Overview", "Name"]) for number in (1, 2, 3))]),
        scene("只锁定标题", auto, items=[series(), *(held(number, LockedFields=["Name"]) for number in (1, 2, 3))]),
        scene("锁定的也刮削", [event(), event()], items=[series(), *(held(number, **LOCKED) for number in (1, 2, 3))], config=config(ignorelock=True)),
        scene("手动：全部锁定", [start()], items=[series(), *(held(number, **LOCKED) for number in (1, 2, 3))], **manual),
        scene("手动：重复执行", [start(), start()], **manual),
        # 事件
        scene("电影", [event(type="电影")]),
        scene("没有 TMDB 身份", [event(media_source="douban", media_id="5")]),
        scene("在白名单里", auto, config=config(allowlist=f"别的剧, {TITLE} ,"), **one),
        scene("不在白名单里", auto, config=config(allowlist="别的剧")),
        scene("没有剧集组", auto, groups=[]),
        scene("剧集组查询失败", auto, groups=None),
        scene("没有启用", auto, config=config(enabled=False)),
        scene("不发通知", auto, config=config(notify=False), **one),
        scene("手动模式：同样的剧集组只提醒一次", [event(), event()], config=config(autorun=False)),
        scene("手动模式：忽略之后再提醒", [event(), delete(), event()], config=config(autorun=False)),
        scene("没有连接的 Emby", auto, faults={"GET /Users": 500}),
        # 接口
        scene("接口：没有数据", [start(), delete()], config=config(autorun=False)),
        scene("接口：参数不对", [start(""), start(source="douban"), start(media_id="0"), delete(source="douban"), delete(media_id="")], **manual),
        scene("接口：旧的来源写法", [start(source="tmdb"), delete(source="TMDB")], **manual),
        scene("接口：没有这个剧集组", [start("g9")], **manual),
        scene("接口：数据写坏了", [start()], config=config(autorun=False), data={"tmdb:101": {"episode_groups": []}}),
        # 媒体目录
        scene("目录：写入", auto, config=config(local_image_mode="local_only", **MAPPED), files=videos),
        scene("目录：优先目录", auto, config=config(local_image_mode="auto", **MAPPED), files=videos),
        scene("目录：优先目录，看不见视频", auto, config=config(local_image_mode="auto", **MAPPED), files=[videos[0]]),
        scene("目录：只写目录，看不见视频", auto, config=config(local_image_mode="local_only", **MAPPED), files=[videos[0]]),
        scene("目录：没有映射", auto, config=config(local_image_mode="local_only"), files=videos),
        scene("目录：已有同名图", auto, config=config(local_image_mode="local_only", **MAPPED), files=[*videos, f"{VIDEO}1.jpg", f"{VIDEO}2-thumb.jpg"]),
        scene("目录：覆盖同名图", auto, config=config(local_image_mode="local_only", local_image_overwrite=True, **MAPPED), files=[*videos, f"{VIDEO}1.jpg"]),
        scene("目录：映射按整段匹配", auto, config=config(local_image_mode="local_only", local_image_mapping="/med=ROOT/library"), files=videos),
        scene("目录：映射里有上级目录", auto, config=config(local_image_mode="local_only", local_image_mapping="/media=ROOT/library/../library"), files=videos),
        scene("目录：锁定但没有图", auto, config=config(local_image_mode="local_only", **MAPPED), files=videos, items=[series(), *(held(number, image=False, **LOCKED) for number in (1, 2, 3))]),
    ]


CONFIGS: dict[str, Any] = {
    "没有配置": {},
    "默认值": {"enabled": False, "notify": True, "autorun": True, "ignorelock": False, "allowlist": "", "delay": 120, "debounce_max": 10, "local_image_mode": "off",
            "local_image_storage": "local", "local_image_overwrite": False, "local_image_mapping": ""},
    "只有启用": {"enabled": True},
    "旧版配置": {"enabled": True, "autorun": True, "ignorelock": True, "notify": True, "delay": "300", "allowlist": "甲,乙", "mediaservers": ["家里"]},
    "数字是文字": {"enabled": 1, "notify": 0, "autorun": "", "delay": " 30.9 ", "debounce_max": "15"},
    "数字写错": {"enabled": True, "delay": "两分钟", "debounce_max": "10.5"},
    "负数": {"enabled": True, "delay": -5, "debounce_max": -3},
    "清空": {"enabled": True, "delay": "", "debounce_max": "", "allowlist": None, "local_image_mode": "", "local_image_storage": "", "local_image_mapping": None},
    "填空值": {"enabled": None, "notify": None, "autorun": None, "delay": None, "debounce_max": None},
    "延迟比窗口长": {"enabled": True, "delay": 900, "debounce_max": 5},
    "白名单": {"enabled": True, "allowlist": " 甲 ,,乙,甲, 丙 丁"},
    "映射": {"enabled": True, "local_image_mode": "auto", "local_image_storage": "rclone", "local_image_overwrite": "1",
           "local_image_mapping": " /media = /data/ \n坏的\n=/x\n/y=\n/media/links=/links\r\n/media=/data\n/a=/b=c\n"},
    "不认识的图片方式": {"enabled": True, "local_image_mode": "remote"},
}

MIGRATIONS: dict[str, Any] = {
    "新格式": {"key": "tmdb:101", "value": record()["tmdb:101"]},
    "编号做键": {"key": "101", "value": {"episode_groups": [group()], "mediainfo_dict": {"title": TITLE, "type": "电视剧", "tmdb_id": 101, "imdb_id": "tt1", "tvdb_slug": "x"}}},
    "键里才有编号": {"key": "101", "value": {"episode_groups": [], "mediainfo_dict": {"title": TITLE}}},
    "带来源的键": {"key": "themoviedb:101", "value": {"episode_groups": [], "mediainfo_dict": {"title": TITLE}}},
    "多余的编号": {"key": "tmdb:101", "value": {"episode_groups": [], "mediainfo_dict": {"title": TITLE, "media_source": "tmdb", "media_id": 101, "tmdb_id": 101}}},
    "别的来源": {"key": "douban:5", "value": {"episode_groups": [], "mediainfo_dict": {"title": TITLE, "media_source": "douban", "media_id": "5"}}},
    "没有媒体信息": {"key": "x", "value": {"other": 1}},
    "不是对象": {"key": "y", "value": [1, 2]},
}

PAGES: dict[str, Any] = {
    "没有数据": {},
    "一部": record(backdrop_path="https://image.example/b.jpg", poster_path="https://image.example/p.jpg"),
    "没有背景图": record(poster_path="https://image.example/p.jpg"),
    "没有图与年份": record(year=None),
    "没有剧集组": {"tmdb:101": {**record()["tmdb:101"], "episode_groups": []}},
    "两部与一条坏的": {**record(), "tmdb:5": {"other": 1}, "tmdb:102": {**record(media_id="102", title="另一部")["tmdb:101"]}},
}

# 去抖：[动作, 时刻, 内容]，延迟 120 秒，上限 600 秒
DEBOUNCES: dict[str, Any] = {
    "合并": [["submit", 0, 1], ["due", 119], ["submit", 100, 2], ["due", 120], ["due", 219], ["due", 220], ["finish", 230], ["due", 999]],
    "到上限": [*(["submit", step * 60, step] for step in range(10)), ["due", 599], ["due", 600], ["finish", 601]],
    "执行中又来": [["submit", 0, 1], ["due", 120], ["submit", 130, 2], ["due", 500], ["finish", 600], ["due", 719], ["due", 720], ["finish", 730]],
    "执行完再来": [["submit", 0, 1], ["due", 120], ["finish", 130], ["submit", 140, 2], ["due", 259], ["due", 260]],
    "丢弃": [["submit", 0, 1], ["discard", 1], ["due", 500], ["submit", 600, 2], ["due", 720]],
}


# ---------------------------------------------------------------------------
# 子进程：替身与真实插件
# ---------------------------------------------------------------------------
class FakeEmby:
    """按请求改内存里的条目，记下每个请求。"""

    def __init__(self) -> None:
        self.items: dict[str, dict[str, Any]] = {}
        self.hidden = 0
        self.faults: dict[str, int] = {}
        self.log: list[dict[str, Any]] = []
        self.uploads = 0
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _serve(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                status, reply = outer.answer(self.command, self.path, self.headers.get("Content-Type"), body)
                data = b"" if reply is None else json.dumps(reply).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = _serve  # noqa: N815

            def log_message(self, *_: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def load(self, scenario: dict[str, Any]) -> None:
        self.items = {item["Id"]: copy.deepcopy(item) for item in scenario["items"]}
        self.hidden, self.faults, self.uploads = scenario["hidden"], scenario["faults"], 0

    def answer(self, method: str, target: str, kind: str | None, body: bytes) -> tuple[int, Any]:
        url = urlsplit(target)
        path, query = unquote(url.path), dict(parse_qsl(url.query, keep_blank_values=True))
        assert query.pop("api_key", None) == KEY, target
        known = path == "/Users" or path.startswith(("/emby/Library", "/emby/System", "/emby/Users/user-1/Views"))
        if not known:
            text = body.decode()
            sent = json.loads(text) if text and kind == "application/json" else text
            if path.endswith("/Images/Primary"):
                sent = base64.b64decode(text)[6:].split(b"\xff", 1)[0].decode()
            self.log.append({"request": f"{method} {path}", "query": query, "type": kind, **({"body": sent} if body else {})})
        if status := self.faults.get(f"{method} {path}"):
            return status, {}
        parts = path.strip("/").split("/")
        if path == "/Users":
            return 200, [{"Id": "user-1", "Name": "admin", "Policy": {"IsAdministrator": True}}]
        if path == "/emby/Items" and method == "GET":
            wanted = query.get("SearchTerm", "")
            found = [item for item in self.items.values() if item["Type"] == "Series" and wanted in item["Name"]]
            fields = ["Id", "Type", "Name", "ProductionYear"] + (["ProviderIds"] if "ProviderIds" in query.get("Fields", "") else [])
            return 200, {"Items": [{key: item[key] for key in fields} for item in found], "TotalRecordCount": len(found)}
        if parts[:2] == ["emby", "Shows"]:
            fields = ("Id", "Type", "Name", "ParentIndexNumber", "IndexNumber", "IndexNumberEnd", "Path")
            found = [{key: item[key] for key in fields if key in item} for item in self.items.values() if item.get("SeriesId") == parts[2]]
            return 200, {"Items": found, "TotalRecordCount": len(found) + self.hidden}
        if parts[:3] == ["emby", "Users", "user-1"] and len(parts) == 5 and parts[4] in self.items:
            return 200, self.items[parts[4]]
        if parts[:2] == ["emby", "Items"] and method == "POST" and parts[2] in self.items:
            item = self.items[parts[2]]
            if len(parts) == 5:
                self.uploads += 1
                item["ImageTags"] = {**item["ImageTags"], "Primary": f"uploaded-{self.uploads}"}
            else:
                self.items[parts[2]] = {**json.loads(body), **{key: item[key] for key in OWNED if key in item}}
            return 204, None
        return 404, {}


class FakeStorage:
    """媒体目录的存取，直接读写临时目录。"""

    def __init__(self, item: Any) -> None:
        self.item = item

    def get_file_item(self, storage: str, path: Path) -> Any:
        assert storage == "local", storage
        return self.item(str(path)) if path.exists() else None

    def get_parent_item(self, item: Any) -> Any:
        return self.item(str(Path(item.path).parent))

    def upload_file(self, fileitem: Any, path: Path, new_name: str) -> Any:
        target = Path(fileitem.path) / new_name
        target.write_bytes(path.read_bytes())
        path.unlink()
        return self.item(str(target))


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
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.modules.emby.emby import Emby  # noqa: PLC0415
    from app.plugins import episodegroupmeta as module  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415
    from app.sdk.media import MediaInfo  # noqa: PLC0415

    emby = FakeEmby()
    downloads: list[str] = []
    messages: list[Any] = []
    alerts: list[Any] = []

    class Requests:
        """图片下载的替身。"""

        def __init__(self, *_: Any, **__: Any) -> None:
            pass

        @staticmethod
        def get_res(url: str, raise_exception: bool = False) -> Any:  # noqa: ARG004
            downloads.append(url)
            return SimpleNamespace(content=jpeg(url.rsplit("/", 1)[-1]))

    module.RequestUtils = Requests  # type: ignore[attr-defined]

    def rows(sql: str) -> None:
        with SessionFactory() as session:
            session.execute(text(sql))
            session.commit()

    def reset(settings: Any, data: dict[str, Any], scenario: dict[str, Any] | None = None) -> Any:
        for table in ("plugindata", "plugininstance"):
            rows(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        plugin = module.EpisodeGroupMeta()
        for key, value in data.items():
            plugin.save_data(key, value)
        if settings:
            plugin.update_config(copy.deepcopy(settings))
        plugin.init_plugin(plugin.get_config())
        plugin.post_message = lambda mtype=None, title=None, text=None, **_: messages.append({"mtype": mtype.value, "title": title, "text": text})
        plugin.systemmessage = SimpleNamespace(put=lambda message, title=None, **_: alerts.append({"title": title, "text": message}))
        if scenario:
            def groups(_: Any) -> Any:
                if scenario["groups"] is None:
                    raise RuntimeError("TMDB 连接失败")
                return copy.deepcopy(scenario["groups"])

            def seasons(group_id: str) -> Any:
                if group_id not in scenario["seasons"]:
                    raise RuntimeError("TMDB 连接失败")
                return copy.deepcopy(scenario["seasons"][group_id])

            plugin.tv = SimpleNamespace(episode_groups=groups, group_episodes=seasons)
            services = {"家里": SimpleNamespace(type="emby", instance=Emby(host=emby.url, apikey=KEY))}
            plugin.mediaserver_helper = SimpleNamespace(get_services=lambda type_filter=None: services)  # noqa: ARG005
            plugin._storage_chain = FakeStorage(lambda path: SimpleNamespace(path=path))  # noqa: SLF001
        return plugin

    def data_of(plugin: Any) -> dict[str, Any]:
        return {item.key: json.loads(item.value) if plugin.is_objstr(item.value) else item.value for item in plugin.get_data() or []}

    def replay(scenario: dict[str, Any]) -> dict[str, Any]:
        with tempfile.TemporaryDirectory() as root:
            for name in scenario["files"]:
                path = Path(root) / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("原来的内容", encoding="utf-8")
            emby.load(scenario)
            settings = json.loads(json.dumps(scenario["config"]).replace("ROOT", root))
            plugin = reset(settings, scenario["data"], scenario)
            steps = []
            for step in scenario["steps"]:
                for log in (emby.log, downloads, messages, alerts):
                    log.clear()
                reply = None
                sent = {}
                if "event" in step:
                    fields = dict(step["event"])
                    media = MediaInfo(**{**fields, "type": MediaType(fields["type"]), "media_source": MediaSource(fields["media_source"])})
                    sent = {"mediainfo": json.loads(json.dumps(media.to_dict(), default=str))}
                    plugin.scrap_rt(SimpleNamespace(event_data={"mediainfo": media, "meta": SimpleNamespace()}))
                elif "edit" in step:
                    emby.items[step["edit"]].update(copy.deepcopy(step["fields"]))
                else:
                    call = plugin.go_start_rt if step["api"] == "start_rt" else plugin.delete_media_database
                    answer = call(**step["query"])
                    reply = {"success": answer.success, "message": answer.message}
                files = {}
                for path in sorted(Path(root).rglob("*")):
                    if path.is_file():
                        content = path.read_bytes()
                        name = str(path.relative_to(root))
                        files[name] = content[6:].split(b"\xff", 1)[0].decode() if content.startswith(b"\xff\xd8") else content.decode()
                steps.append({**step, **sent, "reply": reply, "requests": copy.deepcopy(emby.log), "downloads": list(downloads),
                              "items": copy.deepcopy([item for item in emby.items.values() if item["Type"] == "Episode"]), "files": files,
                              "messages": list(messages), "alerts": list(alerts), "data": data_of(plugin)})
            plugin.stop_service()
        return {**scenario, "steps": steps}

    replayed = [replay(scenario) for scenario in scenarios()]

    names = ("_enabled", "_notify", "_autorun", "_ignorelock", "_delay", "_allowlist", "_local_image_mode", "_local_image_storage", "_local_image_overwrite", "_local_image_mappings")
    parsed = []
    for name, settings in CONFIGS.items():
        plugin = reset(settings, {})
        parsed.append({"name": name, "config": settings, "max_wait": plugin._debounce._max_wait,  # noqa: SLF001
                       "values": {key.strip("_"): getattr(plugin, key) for key in names}})
    migrated = [{"name": name, "before": case, "after": data_of(reset({}, {case["key"]: case["value"]}))} for name, case in MIGRATIONS.items()]
    pages = [{"name": name, "data": data, "page": reset({}, data).get_page()} for name, data in PAGES.items()]
    traces = []
    for name, actions in DEBOUNCES.items():
        debounce = module._MediaDebounce(120, 600)  # noqa: SLF001
        results = []
        for action, now, *content in actions:
            if action == "submit":
                results.append(debounce.submit("a", content[0], now))
            elif action == "discard":
                results.append(debounce.discard("a"))
            else:
                results.append(getattr(debounce, action)("a", now))
        traces.append({"name": name, "actions": actions, "results": results})
    plugin = reset({}, {})
    form, model = plugin.get_form()
    attributes = {key: getattr(module.EpisodeGroupMeta, key) for key in (
        "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}
    apis = [{key: api[key] for key in ("path", "methods", "auth")} for api in plugin.get_api()]
    next(guard, None)
    monkeypatch.undo()
    return {"scenarios": replayed, "config": {"attributes": attributes, "apis": apis, "configs": parsed, "migrations": migrated, "pages": pages,
                                              "debounce": traces, "form": {"conf": form, "model": model}}}


CHILDREN = {"all": child_all}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo", help="jxxghp/MoviePilot-Plugins 的检出目录")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t103")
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
    plugin = {"repo": "jxxghp/MoviePilot-Plugins", "sha": source, "path": "plugins.v3/episodegroupmeta", "version": data["config"]["attributes"]["plugin_version"]}
    count, steps = len(data["scenarios"]), sum(len(one["steps"]) for one in data["scenarios"])
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    for name, body in (("scenarios", {"scenarios": data["scenarios"]}), ("config", data["config"])):
        extra = {"plugin": plugin, **({"scenarios": count, "steps": steps} if name == "scenarios" else {})}
        document = {"meta": transfer._meta(python_repo, extra), **body}  # noqa: SLF001
        (output / f"{name}.json").write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{count} 个场景，{steps} 步")
    return 0


if __name__ == "__main__":
    sys.exit(main())
