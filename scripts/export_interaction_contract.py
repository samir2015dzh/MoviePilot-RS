#!/usr/bin/env python3
"""
从 Python 版导出聊天交互契约（工单 #88）：渠道成员准入、媒体搜索/订阅/下载、站点与订阅列表、整理失败处理与内置命令。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_interaction_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/interaction

输出：

- ``dialogs.json``：真实的 ``MessageChain.handle_message``、``MediaInteractionChain``、``SiteInteractionHandler``、
  ``SubscribeInteractionHandler``、``Command`` 与整理交互。消息出口、成员授权与搜索、下载、订阅等业务动作是记录器，
  记录每一步发出的消息、写入的历史、事件与业务调用。
- ``titles.json``：``is_media_title_like``、``is_link``、按钮回调与命令清单。

凭据与用户标识都是合成值。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
GENERATOR = "scripts/export_interaction_contract.py"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    import importlib.util  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


transfer = _load("export_transfer_workflow_contract")

# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
CHANNELS = {"Telegram": 1001, "微信": "alice", "微信ClawBot": "wxid_a@im.wechat", "Web": "7"}
SOURCES = {"Telegram": "电报", "微信": "企微", "微信ClawBot": "小龙虾", "Web": "admin"}


def media(title: str, year: str | None = "2020", kind: str = "电影", ident: int = 1, **extra: Any) -> dict[str, Any]:
    return {"type": kind, "title": title, "year": year, "tmdb_id": ident, **extra}


def show(title: str = "示例剧", seasons: dict[int, list[int]] | None = None, ident: int = 30, **extra: Any) -> dict[str, Any]:
    return media(title, "2021", "电视剧", ident, seasons=seasons if seasons is not None else {1: [1, 2, 3], 2: [1, 2]}, **extra)


def torrent(title: str, site: str = "示例站", **extra: Any) -> dict[str, Any]:
    return {"title": title, "site_name": site, "size": 1536000000, "seeders": 5, "enclosure": "https://site.example/dl?passkey=k", **extra}


def folder(name: str, path: str, storage: str = "local", **extra: Any) -> dict[str, Any]:
    return {"name": name, "download_path": path, "storage": storage, **extra}


MOVIE, TV = media("海上钢琴师", "1998", ident=10376), show()
MANY_MEDIAS = [media(f"电影{i}", str(2000 + i), ident=i) for i in range(1, 19)]
TORRENTS = [torrent(f"Movie.{i}.1998.1080p.BluRay.x264-CHD") for i in range(1, 4)]
MANY_TORRENTS = [torrent(f"Movie.{i}.1998.1080p.BluRay.x264-CHD") for i in range(1, 11)]
EPISODES = [torrent("Show.S01E03.1080p.WEB-DL.H264-NTb"), torrent("Show.S01.1080p.WEB-DL.H264-NTb"), torrent("Show.S01E02.1080p.WEB-DL.H264-NTb")]
DIRS = [folder("电影", "/downloads/movie", media_type="电影"), folder("剧集", "/downloads/tv", media_type="电视剧"), folder("通用", "/downloads/all"),
        folder("网盘", "/pan", "alist"), folder("空目录", "")]


def site(ident: int, name: str, **extra: Any) -> dict[str, Any]:
    return {"id": ident, "name": name, "domain": f"s{ident}.example", "url": f"https://s{ident}.example/", "is_active": True, "cookie": "", "render": 0, **extra}


SITES = [site(1, "甲站", cookie="c"), site(2, "乙|站", is_active=False), site(3, "丙站\n换行", render=1, domain="", url="https://www.c3.example/x")]
MANY_SITES = [site(i, f"站{i}") for i in range(1, 14)]


def sub(ident: int, name: str, **extra: Any) -> dict[str, Any]:
    return {"id": ident, "name": name, "type": "电视剧", "year": "2020", "season": 1, "total_episode": 10, "lack_episode": 4, "state": "R", **extra}


SUBS = [sub(1, "剧甲"), sub(2, "片乙", type="电影", season=None, total_episode=0, lack_episode=0, state="N"), sub(3, "剧丙", season=None, lack_episode=None, state="P"),
        sub(4, "剧丁", total_episode=0, year=None, state="S"), sub(5, "剧戊", lack_episode=12, state="X", season=0), sub(6, "剧己", total_episode=None, state=None)]
MANY_SUBS = [sub(i, f"剧{i}") for i in range(1, 9)]

SEARCHER = {"search": True, "subscribe": False, "download": False}
FULL = {"search": True, "subscribe": True, "download": True}
ADMIN = {"status": "approved", "admin": True}


def member(permissions: dict[str, bool] | None = None, status: str = "approved") -> dict[str, Any]:
    return {"status": status, "admin": False, "permissions": permissions or FULL}


def say(text: str, **extra: Any) -> dict[str, Any]:
    return {"text": text, **extra}


def tap(data: str, **extra: Any) -> dict[str, Any]:
    """点按钮；``{id}`` 为最近一次消息里的会话编号。"""
    return {"callback": data, **extra}


def scene(name: str, *steps: Any, channel: str = "Telegram", member: Any = ADMIN, **world: Any) -> dict[str, Any]:
    return {"name": name, "channel": channel, "member": member, "world": world, "steps": [say(s) if isinstance(s, str) else s for s in steps]}


def everywhere(name: str, *steps: Any, **world: Any) -> list[dict[str, Any]]:
    return [scene(f"{name}（{channel}）", *steps, channel=channel, **world) for channel in CHANNELS]


def authorization_scenes() -> list[dict[str, Any]]:
    login = "authorization:bind"
    return [
        scene("没有登记", "电影", say("/sites"), tap("sites:x:refresh"), tap("media:x:select:1"), say("", attachments=True), member=None),
        scene("没有登记：标点文本交给插件", "#验证码", "！1", "=x", "$1", "/ x", member=None),
        scene("申请使用", "申请使用", "申请使用", "电影", say("#1"), member=None),
        *(scene(f"申请写法：{text}", text, member=None) for text in ("/申请使用", "/APPLY", " 申请使用 ", "CALLBACK:authorization:apply", "申请")),
        scene("申请按钮", tap("authorization:apply"), tap(login), member=None),
        *(scene(f"申请时已是 {status}", "申请使用", "电影", "#1", tap("media:x:page-next"), member=member(status=status))
          for status in ("pending", "disabled", "rejected", "approved")),
        scene("关联账号", "绑定账号", "绑定账号 good-code", "绑定账号 good-code", member=None),
        scene("关联已批准的成员", "绑定账号 good-code", member=member()),
        scene("关联码无效", "绑定账号 bad-code", "绑定账号 throttled", member=None),
        scene("成员不能用管理功能", "/sites", "/version", tap("sites:x:refresh"), tap("transfer_retry_1"), tap("[PLUGIN]p|x"), tap("nope"), "CALLBACK:subscribes:x:close",
              member=member()),
        scene("成员文本", "你好，请问", "https://e.example/", "退出", "1", "p", "n", say("", attachments=True), member=member()),
        scene("成员的主体不可用", "电影", tap("media:x:select:1"), member={**member(), "error": "渠道成员关联的账号不存在或已停用"}),
        scene("渠道停用", "电影", "申请使用", member={"disabled": True}),
        scene("撤销授权后立即失效", "/sites", say("n", member=member()), tap("sites:{id}:refresh"), say("/sites", member={"status": "disabled"}), sites=SITES),
        scene("企业微信不支持回调", "CALLBACK:sites:x:refresh", "CALLBACK:media:x:select:1", channel="微信"),
        scene("企业微信成员回调", "CALLBACK:media:x:select:1", channel="微信", member=member()),
        scene("网页普通用户", "/sites", "电影", "1", "!x", channel="Web", member=member(), medias=[MOVIE], torrents=TORRENTS),
        scene("网页管理员", "/version", "!x", "你好，请问", "CALLBACK:sites:x:refresh", channel="Web"),
        scene("管理员：未识别与格式错误", "你好，请问", say("帮我找片", reply_to=55), tap("nope"), tap("media:x"), tap("sites:x"), tap("sites:x:refresh"),
              tap("subscribes:x:close"), tap("media:x:select:1"), tap("transfer_retry_x"), tap("[PLUGIN]demo"), "/unknown a", say("", attachments=True)),
        scene("管理员：插件按钮", tap("[PLUGIN]demo|a|b"), plugins=True),
    ]


def media_scenes() -> list[dict[str, Any]]:
    pick = {"medias": [MOVIE], "torrents": TORRENTS}
    series = {"medias": [TV], "torrents": EPISODES}
    lack = {"exists": False, "seasons": {1: {"episodes": [1, 2, 3, 5], "total": 5, "start": 1}, 2: {"episodes": [], "total": 2, "start": 1}}}
    whole = {"exists": True, "seasons": {}}
    douban = {"type": "电视剧", "title": "示例剧", "year": "2021", "douban_id": "35000", "seasons": {1: [1, 2, 3]}}
    convert = {"media": show(ident=99), "season": 1}
    turn = [tap("media:{id}:page-prev"), tap("media:{id}:page-next"), tap("media:{id}:select:8"), tap("media:{id}:page-prev")]
    return [
        *everywhere("搜索并下载", "海上钢琴师", "1", "9", "2", **pick),
        *everywhere("翻页", "p", "搜索 电影", "p", "n", "下一页", "n", "PREV", "9", "0", "8", medias=MANY_MEDIAS, torrents=MANY_TORRENTS),
        scene("按钮翻页与选择", "电影", *turn, tap("media:{id}:select:0"), tap("media:{id}:select"), tap("media:{id}:select:1"), tap("media:{id}:select:1"),
              tap("media:{id}:page-next"), tap("media:{id}:page-next"), tap("media:{id}:download:2"), tap("media:{id}:download-dir:1"), tap("media:{id}:other"),
              medias=MANY_MEDIAS, torrents=MANY_TORRENTS),
        scene("旧按钮", tap("select_1"), "电影", tap("page_n"), tap("page_p"), tap("page_p"), tap("select_1"), tap("download_1"), tap("select_x"), tap("download_"), **pick),
        scene("单独的动作词", "订阅", "搜索：", "下载", "洗版", medias=[], meta=False),
        scene("没有搜索结果", "订阅：海上钢琴师", "搜索海上钢琴师", medias=[]),
        *(scene(f"结束：{word}", "电影", word, "1", **pick) for word in ("退出", "关闭", "Q", "quit", "EXIT")),
        scene("没有资源", "电影", "1", medias=[MOVIE], torrents=[]),
        scene("没有资源：剧集", "示例剧 S01", "1", medias=[TV], torrents=[], missing=lack),
        scene("媒体库已有：普通搜索", "海上钢琴师", "1", missing=whole, **pick), scene("媒体库已有：剧集", "示例剧 S02", "1", missing=whole, **series),
        scene("媒体库已有：重新搜索", "下载 海上钢琴师", "1", missing=whole, **pick),
        scene("媒体库已有：重新搜索全部季", "搜索 示例剧", "1", "0", missing=whole, **series),
        scene("媒体库已有：重新搜索一季", "搜索 示例剧 S02", "1", "0", missing=whole, **series),
        scene("媒体库已有：没有该季", "搜索 示例剧 S05", "1", missing=whole, **series),
        scene("媒体库已有：补充季信息", "搜索 示例剧", "1", medias=[show(seasons={})], torrents=EPISODES, missing=whole, recognize=TV),
        scene("媒体库已有：补充失败", "搜索 示例剧", "1", medias=[show(seasons={})], torrents=EPISODES, missing=whole),
        scene("媒体库已有：识别后仍没有季", "搜索 示例剧", "1", medias=[show(seasons={})], torrents=EPISODES, missing=whole, recognize=show(seasons={})),
        scene("缺集说明", "示例剧", "1", missing=lack, **series), scene("缺集说明：重新搜索", "搜索 示例剧", "1", missing=lack, **series),
        *everywhere("订阅", "订阅 海上钢琴师", "1", bound="alice", **pick), scene("订阅：没有绑定用户", "订阅 示例剧 S02", "1", missing=lack, **series),
        scene("订阅：已存在", "订阅 示例剧 S02", "1", missing=whole, **series), scene("洗版", "洗版：示例剧 S01", "1", missing=whole, **series),
        scene("洗版后继续选择", "洗版 示例剧", "1", "1", **series), scene("没有年份", "订阅 海上钢琴师", "1", medias=[media("海上钢琴师", None)]),
        scene("成员：只能搜索", "海上钢琴师", "1", "1", "0", "订阅 海上钢琴师", "洗版 海上钢琴师", member=member(SEARCHER), **pick),
        scene("成员：不能搜索", "海上钢琴师", "搜索 海上钢琴师", "订阅 海上钢琴师", "1", member=member({"search": False, "subscribe": True, "download": True}), **pick),
        scene("成员：选择时权限已收回", "海上钢琴师", say("1", member=member({"search": False})), member=member(), **pick),
        scene("成员：下载归属", "海上钢琴师", "1", "1", "订阅 海上钢琴师", "1", member=member(), bound="other", **pick),
        scene("成员：按钮", "海上钢琴师", tap("media:{id}:select:1"), tap("media:{id}:download:1"), tap("media:{id}:nope"), tap("media:gone:select:1"), member=member(), **pick),
        scene("成员：自动下载不能补订阅", "示例剧", "1", "0", member=member({"search": True, "subscribe": False, "download": True}), batch={"downloads": 0}, **series),
        scene("自动选择：全部下载", "示例剧", "1", "0", batch={"downloads": 3}, missing=lack, **series),
        scene("自动选择：部分下载", "示例剧", "1", "0", batch={"downloads": 3, "left": True}, missing=lack, bound="alice", **series),
        scene("自动选择：没有下载", "示例剧 S01", "1", "0", batch={"downloads": 0, "left": True}, missing=lack, **series),
        scene("自动选择：电影部分", "电影", "1", "0", batch={"downloads": 1, "left": True}, **pick),
        *everywhere("自动下载所有用户", "示例剧", "1", batch={"downloads": 2}, auto_user="all", missing=lack, **series),
        *everywhere("自动下载名单", "示例剧", "1", batch={"downloads": 2}, auto_user="bob,alice,1001,7", **series),
        scene("自动下载：成员没有下载权限", "示例剧", "1", member=member(SEARCHER), auto_user="all", **series),
        *everywhere("选择目录", "海上钢琴师", "1", "2", "9", "2", "1", "1", dirs=DIRS, **pick),
        scene("选择目录：按钮", "海上钢琴师", tap("media:{id}:select:1"), tap("media:{id}:download:1"), tap("media:{id}:download-dir:4"), tap("media:{id}:download-dir:1"),
              tap("media:{id}:download:0"), tap("media:{id}:download:1"), tap("media:{id}:download-dir:1"), dirs=DIRS, **pick),
        scene("选择目录：翻页", "海上钢琴师", "1", "n", "1", "p", "n", "3", "n", dirs=[folder(f"目录{i}", f"/d/{i}") for i in range(1, 11)],
              medias=[MOVIE], torrents=MANY_TORRENTS),
        scene("选择目录：自动下载", "示例剧", "1", "3", dirs=DIRS, auto_user="all", missing=lack, batch={"downloads": 1, "left": True}, **series),
        scene("选择目录：只有一个", "海上钢琴师", "1", "1", dirs=[DIRS[0], DIRS[1]], **pick),
        scene("选择目录：名称", "海上钢琴师", "1", "1", dirs=[folder("", "/a"), folder("/b", "/b"), folder(None, "/c"), folder("云", "/c", "u115")], **pick),
        scene("选择目录：成员权限已收回", "海上钢琴师", "1", "1", say("1", member=member(SEARCHER)), member=member(), dirs=DIRS, **pick),
        scene("转换身份：下载", "示例剧", "1", "1", medias=[douban], torrents=EPISODES, convert=convert),
        scene("转换身份：自动选择", "示例剧", "1", "0", medias=[douban], torrents=[*EPISODES, torrent("Show.1080p.WEB-DL")], convert=convert,
              missing={"exists": False, "seasons": {1: {"episodes": [2], "total": 3, "start": 1}}}, auto_user="all", batch={"downloads": 0, "left": True}),
        scene("转换身份：季不兼容", "示例剧", "1", medias=[douban], torrents=EPISODES, convert={"media": show(ident=99, seasons={2: [1]}), "season": None},
              missing={"exists": False, "seasons": {1: {"episodes": [2], "total": 3, "start": 1}}}, auto_user="all", batch={"downloads": 0, "left": True}),
        scene("转换身份：候选季不兼容", "示例剧", "1", "0", medias=[douban], torrents=EPISODES, convert={"media": show(ident=99, seasons={2: [1]}), "season": None},
              batch={"downloads": 0, "left": True}),
        scene("转换身份：无法转换", "示例剧", "1", "1", "0", medias=[douban], torrents=EPISODES, batch={"downloads": 1}),
        scene("重新搜索替换会话", "海上钢琴师", "1", "海上钢琴师", "1", "1", **pick),
    ]


def list_scenes() -> list[dict[str, Any]]:
    site_words = ["刷新", "列表", "n", "p", "LIST", "取消", "back", "你好", "1", "禁用 1 2 99", "启用 2,3", "enable x", "DISABLE 99", "启用1"]
    sub_words = ["n", "p", "列表", "刷新", "元数据", "刷新元数据", "refresh", "取消", "你好", "搜索 1 9", "搜索 all", "search 所有", "搜索 x", "删除 2 9", "delete x", "删除 9"]
    return [
        *everywhere("站点", "/sites", *site_words, "退出", "n", sites=SITES),
        *everywhere("站点：翻页", "/sites", "p", "n", "n", "n", "p", sites=MANY_SITES), scene("站点：没有", "/sites", "n"),
        scene("站点：按钮", "/sites", tap("sites:{id}:enable"), "2", tap("sites:{id}:disable"), "1 3", tap("sites:{id}:cookie"), tap("sites:{id}:refresh"), "1",
              tap("sites:{id}:enable"), tap("sites:{id}:page-next"), tap("sites:{id}:page-prev"), tap("sites:{id}:other"), tap("sites:{id}:close"),
              tap("sites:{id}:refresh"), sites=MANY_SITES),
        scene("站点：等待输入优先", "/sites", tap("sites:{id}:enable"), "禁用 1", tap("sites:{id}:enable"), "abc", "abc", tap("sites:{id}:enable"), "取消", "1", sites=SITES),
        scene("站点：带参数", "/sites 禁用 1", "/sites   启用   1  2", "/sites 刷新", "/sites 退出", "n", "/sites 随便", sites=SITES),
        scene("站点：编辑失败改为新消息", "/sites", tap("sites:{id}:refresh"), tap("sites:{id}:close"), sites=SITES, edit=False),
        scene("站点：更新账号", "/sites", tap("sites:{id}:cookie"), "1 user pass", "cookie 2 user pass 123456", "更新cookie 3 user pass", "更新 Cookie 9 user pass", "cookie 1 user",
              "cookie x user pass", "cookie 1 a b c d", sites=SITES, history=False),
        *everywhere("订阅列表", "/subscribes", *sub_words, "关闭", "n", subs=SUBS), *everywhere("订阅列表：翻页", "/subscribes", "n", "n", subs=MANY_SUBS),
        scene("订阅列表：没有", "/subscribes", "搜索 all"),
        scene("订阅列表：按钮", "/subscribes", tap("subscribes:{id}:search"), "全部", tap("subscribes:{id}:search"), "1", tap("subscribes:{id}:search"), "x",
              tap("subscribes:{id}:delete"), "2 9", tap("subscribes:{id}:delete"), "x", tap("subscribes:{id}:refresh"), tap("subscribes:{id}:metadata"),
              tap("subscribes:{id}:refresh-list"), tap("subscribes:{id}:page-next"), tap("subscribes:{id}:close"), tap("subscribes:{id}:refresh"), subs=MANY_SUBS),
        scene("订阅列表：带参数", "/subscribes 搜索 1", "/subscribes 刷新", "/subscribes 元数据", "/subscribes 删除 1 2", "/subscribes q", subs=SUBS),
        scene("最近的会话优先", "/sites", "/subscribes", "刷新", "/sites", "刷新", "退出", "刷新", "退出", "刷新", sites=SITES, subs=SUBS),
        scene("媒体会话优先", "/sites", "搜索 海上钢琴师", "n", "1", "退出", "n", sites=MANY_SITES, medias=MANY_MEDIAS, torrents=TORRENTS),
        scene("列表会话接收标题", "电影", "/sites", "海上钢琴师", "退出", "1", sites=SITES, medias=[MOVIE], torrents=TORRENTS),
    ]


def command_scenes() -> list[dict[str, Any]]:
    tasks = [{"title": "a", "size": 1536000000, "progress": 12.345}, {"title": None, "size": None, "progress": 0.0}, {"title": "b", "size": 100, "progress": 99.95},
             {"title": "c", "size": 0, "progress": 100.0}, {"title": "d", "size": 1, "progress": None}]
    redo = ["/redo", "/redo x", "/redo 1 2 3", "/redo 7", "/redo 7 themoviedb|1|电影", "/redo 7 douban|2|电视剧", "/redo 7 plugin_a|1|电影", "/redo 7 来源|1|电影", "/redo 7 TMDB|1|电影", "/redo 7 themoviedb|1|动漫",
            "/redo 7 themoviedb|1", "/redo 7 themoviedb||电影", "/redo -7"]
    taps = [tap("transfer_retry_7"), tap("transfer_regenerate_7"), tap("transfer_ai_queue_7"), tap("transfer_ai_retry_7")]
    return [
        *everywhere("定时服务", "/cookiecloud", "/mediaserver_sync x", "/transfer"), *everywhere("正在下载", "/downloading", downloads=tasks), scene("没有下载任务", "/downloading"),
        *everywhere("清理缓存与重启", "/clear_cache", "/restart", "/restart x"), scene("成员不能清理缓存与重启", "/clear_cache", "/restart", member=member()),
        scene("重新整理", *redo), scene("重新整理失败", *redo[3:6], redo=[False, "源目录不存在：\n /a  b"]), scene("重新整理失败：没有原因", "/redo 7", redo=[False, ""]),
        scene("整理失败按钮", *taps, queue=[True, "整理失败已进入 AI 队列"]), scene("整理失败按钮：有说明", *taps[:2], redo=[True, "已重新  排队"]),
        scene("整理失败按钮：失败", *taps, redo=[False, "未识别到媒体信息"], queue=[False, "整理历史不存在"]), scene("整理失败按钮：没有原因", *taps[:1], redo=[False, ""]),
        scene("AI 队列不可用", taps[2]),
        {**scene("接口触发", *({"command": text} for text in (
            "/cookiecloud", "sites", " /subscribes  ", "", "  ", "/nope", "nope x", "/downloading", "/redo 1", "/sites 禁用 1", "/clear_cache", "/restart")), sites=SITES, subs=SUBS), "member": None},
    ]


RESTART_MARKERS: list[dict[str, Any]] = [
    {"channel": "Telegram", "userid": 5000000000, "source": "电报"}, {"channel": "Telegram", "userid": 7, "source": None}, {"channel": "Telegram", "userid": 1001, "source": "a"},
    {"channel": "Telegram", "userid": 100000, "source": "长" * 100}, {"channel": "微信", "userid": "艾丽丝", "source": "企微"}, {"channel": "微信ClawBot", "userid": "wxid@im", "source": "机器人"},
    {"channel": "Web", "userid": 1, "source": "web"}, {"channel": "Telegram", "userid": -1001234567890, "source": "电报"}, {"channel": "Telegram", "userid": -5, "source": "电报"}]
TITLES = [
    "", " ", "海上钢琴师", "The Legend of 1900", "The.Matrix.1999", "权力的游戏 第八季", "示例剧 S01E02", "S01E02", "2020", "第3季", "第 十二 集", "a", "ab", "啊", "你好", "继续", "继续看", "#话题",
    "请问有什么", "请帮我", "请你", "请回答1988", "是什么？", "what?", "帮我找", "推荐电影", "可以吗", "想看电影", "你好，世界", "a,b", "a;b", "a；b", "hi!", "嗨！", "https://e.example/a", "ftp://x",
    "magnet:?xt=urn:btih:abc", "e.example", "192.168.1.1", "localhost", "one two three four five six seven eight nine ten", "a b c d e f g h i j k", "一二三四五六七八九十",
    "一二三四五六七八九十一", "一二三四五 six seven eight nine ten", "...", "《电影》", "『剧』", "10086", "电影 2020", "e.example\n", "domain.c", "a_b", "Ｓ０１", "鬼灭之刃 无限列车篇", "ＡＢ", "éé", "1a", "S1",
    "  多  空格  ", "wss://x", "WS://x", "搜一下", "怎么办", "x-y", "第一季第二集", "2020年"]
CALLBACKS = ["media:abc:select:1", "media:abc:select", "media:abc", "media:", "media::select:1", "media:abc:select:x", "media:abc:select:1:2", "media:abc:download:００1", "select_1",
             "download_0", "select_", "select_a", "xselect_1", "select_1x", "page_p", "page_n", "page_x", "download_12", "download-dir_1", "", "media:a:download-dir:3", "media:a::1"]


# ---------------------------------------------------------------------------
# 记录器
# ---------------------------------------------------------------------------
class Recorder:
    """一个场景内的输出，按发生顺序排列。"""

    def __init__(self) -> None:
        self.items: list[dict[str, Any]] = []

    def add(self, kind: str, value: Any) -> None:
        self.items.append({kind: value})

    def take(self) -> list[dict[str, Any]]:
        items, self.items = self.items, []
        return items


MESSAGE_FIELDS = ("channel", "source", "mtype", "title", "text", "link", "userid", "buttons", "original_message_id", "original_chat_id", "private_delivery", "save_history")


def child_dialogs(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import datetime as dt  # noqa: PLC0415
    from contextlib import contextmanager  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app import command as command_module  # noqa: PLC0415
    from app.application import commands as commands_module  # noqa: PLC0415
    from app.application.messaging import interaction as store_module  # noqa: PLC0415
    from app.application.messaging import media as media_store  # noqa: PLC0415
    from app.application.messaging import site as site_module  # noqa: PLC0415
    from app.application.messaging import subscribe as subscribe_module  # noqa: PLC0415
    from app.chain import base as base_module  # noqa: PLC0415
    from app.chain import interaction as media_module  # noqa: PLC0415
    from app.chain import message as message_module  # noqa: PLC0415
    from app.chain import system as system_module  # noqa: PLC0415
    from app.chain.base import ChainBase  # noqa: PLC0415
    from app.chain.transfer import retry as retry_module  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.domain import title as title_rules  # noqa: PLC0415
    from app.domain.context import Context, MediaInfo, TorrentInfo  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.foundation import url as url_tools  # noqa: PLC0415
    from app.runtime.cache import DEFAULT_CACHE_REGION  # noqa: PLC0415
    from app.schemas.media import build_media_key, resolve_media_identity  # noqa: PLC0415
    from app.schemas.mediaserver import NotExistMediaInfo  # noqa: PLC0415
    from app.schemas.system import TransferDirectoryConf  # noqa: PLC0415
    from app.schemas.types import EventType, MediaType, NotificationChannel  # noqa: PLC0415

    from app.application.site.protocol import configure_site_protocol_port, site_domain  # noqa: PLC0415
    from app.modules.indexer import IndexerModule  # noqa: PLC0415

    configure_site_protocol_port(SimpleNamespace(get_site_domain=IndexerModule.get_site_domain))  # type: ignore[arg-type]
    log = Recorder()
    now = SimpleNamespace(tick=0)
    world: dict[str, Any] = {}

    class Clock(dt.datetime):
        """每次取时间前进一秒，会话的先后顺序固定。"""

        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: ARG003
            now.tick += 1
            return dt.datetime(2026, 3, 5) + dt.timedelta(seconds=now.tick)  # noqa: DTZ001

    for module in (store_module, media_store):
        for name, value in list(vars(module).items()):
            if value is dt.datetime:
                setattr(module, name, Clock)
    for cls in (store_module.PendingSlashInteraction, media_store.PendingMediaInteraction):
        original = cls.__init__

        def init(self: Any, *args: Any, _original: Any = original, **kwargs: Any) -> None:
            kwargs.setdefault("created_at", Clock.now())
            _original(self, *args, **kwargs)

        cls.__init__ = init  # type: ignore[method-assign]

    def plain(value: Any) -> Any:
        return json.loads(json.dumps(value, ensure_ascii=False, default=lambda v: getattr(v, "value", None) or str(v)))

    def dump(message: Any) -> dict[str, Any]:
        data = message.model_dump(mode="json")
        return {key: data[key] for key in MESSAGE_FIELDS if data.get(key) not in (None, False)}

    # 消息出口
    def post(self: Any, message: Any = None, *_args: Any, **_kwargs: Any) -> None:  # noqa: ARG001
        log.add("post", dump(message))

    def post_medias(self: Any, message: Any, medias: Any) -> None:  # noqa: ARG001
        log.add("post", {**dump(message), "medias": [item.title_year for item in medias]})

    def post_torrents(self: Any, message: Any, torrents: Any) -> None:  # noqa: ARG001
        log.add("post", {**dump(message), "torrents": [item.torrent_info.title for item in torrents]})

    def edit(self: Any, **kwargs: Any) -> bool:  # noqa: ARG001
        log.add("edit", plain({key: value for key, value in kwargs.items() if value is not None}))
        return bool(world.get("edit", True))

    def record(**kwargs: Any) -> None:
        log.add("record", {"text": kwargs["text"], "userid": kwargs["userid"]} if world.get("history", True) else {"userid": kwargs["userid"]})

    def send_event(etype: Any, data: Any = None, *_args: Any, **_kwargs: Any) -> Any:
        if etype == EventType.CommandExcute:
            command.command_event(SimpleNamespace(event_data=data))
        elif isinstance(etype, EventType):
            log.add("event", {"type": etype.name, **plain(data)})

    bus = SimpleNamespace(send_event=send_event)
    urls = {"resource_url": "http://mp/#/resource", "downloading_url": "http://mp/#/downloading", "history_url": "http://mp/#/history"}

    def media_info(raw: dict[str, Any]) -> Any:
        info = MediaInfo()
        info.from_dict({**raw, "seasons": {int(k): v for k, v in raw.get("seasons", {}).items()}})
        for name, source in (("tmdb_id", "themoviedb"), ("douban_id", "douban")):
            if raw.get(name):
                info.media_source, info.media_id = type(info.media_source or resolve_source(source))(source), str(raw[name])
                break
        return info

    def resolve_source(value: str) -> Any:
        from app.schemas.types import MediaSource  # noqa: PLC0415
        return MediaSource(value)

    def call(name: str, **kwargs: Any) -> None:
        log.add("call", {"name": name, **plain(kwargs)})

    def identity(info: Any) -> str:
        source, ident = resolve_media_identity(media=info)
        return f"{source.value}:{ident}"

    def exists_map(raw: dict[str, Any], info: Any) -> dict[Any, Any]:
        seasons = raw.get("seasons") or {}
        if not seasons:
            return {}
        return {build_media_key(*resolve_media_identity(media=info)): {int(season): NotExistMediaInfo(season=int(season), episodes=item["episodes"], total_episode=item["total"], start_episode=item["start"])
                                 for season, item in seasons.items()}}

    def missing_plain(value: Any) -> Any:
        return {key: {str(season): {"episodes": item.episodes, "total": item.total_episode, "start": item.start_episode} for season, item in seasons.items()}
                for key, seasons in (value or {}).items()}

    class Media:
        def search(self, text: str) -> Any:
            return (None if world.get("meta") is False else MetaInfo(text)), [media_info(raw) for raw in world.get("medias", [])]

        def recognize_media(self, **_kwargs: Any) -> Any:
            return media_info(world["recognize"]) if world.get("recognize") else None

    class Download:
        def get_no_exists_info(self, meta: Any, mediainfo: Any) -> Any:  # noqa: ARG002
            raw = world.get("missing") or {}
            return bool(raw.get("exists")), exists_map(raw, mediainfo)

        def download_single(self, context: Any, **kwargs: Any) -> None:
            assert kwargs.pop("user_specified") is True
            kwargs.setdefault("save_path", None)
            call("download", title=context.torrent_info.title, media=identity(context.media_info), origin=context.origin_media and identity(context.origin_media), **kwargs)

        def batch_download(self, contexts: Any, no_exists: Any, **kwargs: Any) -> Any:
            call("batch", torrents=[[item.torrent_info.title, identity(item.media_info), item.meta_info.begin_season] for item in contexts],
                 no_exists=missing_plain(no_exists), **kwargs)
            raw = world.get("batch") or {}
            left = {"x": {1: NotExistMediaInfo(season=1)}} if raw.get("left") else {}
            return contexts[: raw.get("downloads", 0)], left

    class Search:
        def process(self, mediainfo: Any, no_exists: Any) -> Any:
            call("search", media=identity(mediainfo), no_exists=missing_plain(no_exists))
            return [Context(meta_info=MetaInfo(raw["title"]), media_info=mediainfo, torrent_info=TorrentInfo(**raw)) for raw in world.get("torrents", [])]

    class Subscribe:
        def add(self, **kwargs: Any) -> None:
            call("subscribe", **{key: value for key, value in kwargs.items() if value is not None})

    def convert(_chain: Any, _meta: Any, _source: Any, _media_id: Any, source_media: Any) -> Any:
        raw = world.get("convert")
        if not raw:
            return None
        meta = MetaInfo("示例剧")
        meta.begin_season = raw["season"]
        return meta, media_info(raw["media"]), source_media

    media_module.MediaChain, media_module.DownloadChain = Media, Download  # type: ignore[assignment,misc]
    media_module.SearchChain, media_module.SubscribeChain = Search, Subscribe  # type: ignore[assignment,misc]
    media_module.TorrentHelper = lambda: SimpleNamespace(sort_torrents=lambda items: items)  # type: ignore[assignment,misc]
    media_module.convert_download_identity_to_tmdb = convert
    media_module.is_tmdb_recognize_source = lambda: True
    helper = media_module.DirectoryHelper
    helper.get_download_dirs = lambda self: [TransferDirectoryConf(**raw) for raw in world.get("dirs", [])]  # noqa: ARG005

    # 站点与订阅
    sites: dict[int, Any] = {}
    subs: dict[int, Any] = {}

    def update_site(site_id: int, mutation: Any) -> None:
        active = mutation.to_payload()["is_active"]
        call("set_active", id=site_id, active=active)
        sites[site_id].is_active = active

    site_repository = SimpleNamespace(list=lambda: list(sites.values()), get=sites.get, update=update_site)

    def update_cookie(site_info: Any, username: str, password: str, two_step_code: Any = None) -> Any:
        call("cookie", id=site_info.id, username=username, password=password, code=two_step_code)
        return (False, "登录失败") if site_info.id == 2 else (True, "")  # noqa: PLR2004

    class Deleting:
        def execute(self, subscribe_id: int, actor: Any) -> bool:
            assert actor.is_superuser
            call("delete_subscribe", id=subscribe_id)
            return subs.pop(subscribe_id, None) is not None

    @contextmanager
    def delete_scope() -> Any:
        yield Deleting()

    subscribe_chain = message_module.SubscribeChain
    subscribe_chain.refresh = lambda self: call("refresh_subscribes")  # noqa: ARG005
    subscribe_chain.check = lambda self: call("check_subscribes")  # noqa: ARG005

    def search_subscribe(self: Any, sid: Any = None, state: Any = None, manual: Any = None) -> None:  # noqa: ARG001
        assert manual is True
        assert state == (None if sid else "N,R,P")
        call("search_subscribe", id=sid)

    subscribe_chain.search = search_subscribe
    message_module.SiteChain.update_cookie = lambda self, **kwargs: update_cookie(**kwargs)  # noqa: ARG005

    def init_chain(self: Any, *_args: Any, **_kwargs: Any) -> None:
        self.eventmanager, self.messageoper = bus, SimpleNamespace(add=record)
        self.messagehelper = SimpleNamespace(put=lambda *_a, **_k: None)
        self.pluginmanager = SimpleNamespace(get_plugin_commands=list, running_plugins={})
        self.site_repository = site_repository
        self.subscription_repository = SimpleNamespace(list=lambda: list(subs.values()), get=subs.get)
        self.sync_subscription_delete_scope = delete_scope
        self.user_repository = SimpleNamespace(find_name_by_bindings=lambda _bindings: world.get("bound"))
        self._runtime_config = SimpleNamespace(**urls, auto_download_user=world.get("auto_user"))
        self._runtime_config_provider = None

    ChainBase.runtime_config = property(lambda self: self._runtime_config)  # type: ignore[assignment,misc]  # noqa: SLF001
    for cls in (ChainBase, message_module.MessageChain, message_module.SiteChain, subscribe_chain, message_module._MediaInteractionChain, TransferChain):  # noqa: SLF001
        cls.__init__ = init_chain  # type: ignore[method-assign]
        for name, func in {"post_message": post, "post_medias_message": post_medias, "post_torrents_message": post_torrents, "edit_message": edit,
                           "start_message_processing_status": lambda self, **_k: None, "finish_message_processing_status": lambda self, **_k: None,  # noqa: ARG005
                           "register_commands": lambda self, **_k: None}.items():  # noqa: ARG005
            setattr(cls, name, func)

    # 整理
    def redo(self: Any, logid: int, mtype: Any = None, media_source: Any = None, media_id: Any = None) -> Any:  # noqa: ARG001
        if media_source and not media_id:
            return False, "媒体重新识别需要同时提供 media_source 和 media_id"
        call("redo", id=logid, identity=[media_source, media_id, mtype] if media_source else None)
        return tuple(world.get("redo") or (True, ""))

    def enqueue(history_id: int, origin: str) -> Any:
        assert origin == "manual"
        call("enqueue", id=history_id)
        queued, text = world["queue"]
        return SimpleNamespace(queued=queued, message=text)

    TransferChain._re_transfer = redo  # noqa: SLF001
    TransferChain._transfer_ai_queue_service = lambda self: SimpleNamespace(enqueue=enqueue) if world.get("queue") else None  # noqa: SLF001, ARG005
    assert retry_module and base_module

    # 命令
    download_chain = command_module.DownloadChain
    download_chain.__init__ = init_chain  # type: ignore[method-assign]
    download_chain.post_message = post  # type: ignore[method-assign]
    download_chain.list_torrents = lambda self, status: [SimpleNamespace(**raw) for raw in world.get("downloads", [])]  # noqa: ARG005
    system_chain = command_module.SystemChain
    files: dict[str, bytes] = {}
    file_cache = SimpleNamespace(set=files.__setitem__, get=files.get, delete=files.pop)

    def init_system(self: Any, *_args: Any, **_kwargs: Any) -> None:
        init_chain(self)
        self.filecache = file_cache

    system_chain.__init__ = init_system  # type: ignore[method-assign]
    system_chain.post_message = post  # type: ignore[method-assign]
    system_chain.clear_cache = lambda self: call("clear_cache")  # type: ignore[method-assign]  # noqa: ARG005
    system_chain.backup_plugins = staticmethod(lambda: None)  # type: ignore[method-assign]
    system_chain._SystemChain__get_version_message = lambda self: "<版本>"  # type: ignore[attr-defined]  # noqa: SLF001, ARG005

    def restart() -> tuple[bool, str]:
        call("restart", marker=system_chain().load_cache(system_chain._restart_file))  # noqa: SLF001
        files.clear()
        return True, ""

    system_module.SystemHelper = SimpleNamespace(restart=restart)  # type: ignore[assignment,misc]
    command_module.SystemChain.version = lambda self, channel, userid, source=None: log.add("call", {"name": "version"})  # noqa: ARG005
    scheduler = SimpleNamespace(start=lambda job_id: call("job", id=job_id))
    command_module.get_scheduler = lambda: scheduler
    command_module.get_plugin_manager = lambda: SimpleNamespace(get_plugin_commands=list)
    command_module.MessageHelper = lambda: SimpleNamespace(put=lambda **kwargs: (_ for _ in ()).throw(AssertionError(kwargs)))  # type: ignore[assignment,misc]
    command_module.Command.init_commands = lambda self, pid=None: None  # noqa: ARG005
    command = command_module.Command()
    command.get_commands()
    commands_module.register_command_class(lambda: command)

    # 成员授权
    class Access:
        def __init__(self, member: Any) -> None:
            self.member = dict(member) if member else None

        def _view(self) -> Any:
            return SimpleNamespace(id="m1", status=self.member["status"]) if self.member else None

        def find(self, *_args: Any) -> Any:
            if self.member and self.member.get("disabled"):
                raise PermissionError("通知渠道不存在或已停用")
            return self._view()

        def request(self, *args: Any) -> Any:
            self.find()
            call("request", username=args[3])
            self.member = self.member or {"status": "pending", "admin": False, "permissions": FULL}
            return self._view()

        def bind(self, *args: Any) -> Any:
            if args[4] == "throttled":
                raise ValueError("关联尝试过于频繁，请 30 秒后重试")
            if args[4] != "good-code":
                raise ValueError("关联码无效、已使用或已过期，请在 MoviePilot 中重新生成")
            self.member = self.member or {"status": "pending", "admin": False, "permissions": FULL}
            return self._view()

        def principal(self, _member_id: str) -> Any:
            if self.member.get("error"):
                raise PermissionError(self.member["error"])
            if self.member["status"] != "approved":
                raise PermissionError("渠道成员尚未授权或已停用，请联系管理员")
            return SimpleNamespace(name="channel_m1", is_superuser=bool(self.member.get("admin")), permissions=self.member.get("permissions"))

        def is_admin(self, *_args: Any) -> bool:
            member = self.member or {}
            return member.get("status") == "approved" and not member.get("error") and bool(member.get("admin"))

    access = SimpleNamespace(current=Access(None))
    message_module.get_channel_authorization = lambda: access.current

    def run(case: dict[str, Any]) -> dict[str, Any]:
        world.clear()
        world.update(case["world"])
        sites.clear()
        sites.update({raw["id"]: SimpleNamespace(**raw) for raw in world.get("sites", [])})
        subs.clear()
        subs.update({raw["id"]: SimpleNamespace(**raw) for raw in world.get("subs", [])})
        for manager in (site_module.site_interaction_manager, subscribe_module.subscribe_interaction_manager, media_store.media_interaction_manager):
            manager.clear()
        channel = NotificationChannel(case["channel"])
        userid = CHANNELS[case["channel"]]
        access.current = Access(case["member"])
        web = case["member"] == ADMIN
        session, steps = "none", []
        for index, step in enumerate(case["steps"]):
            if "member" in step:
                access.current = Access(step["member"])
            log.take()
            if "command" in step:
                try:
                    result = commands_module.dispatch_command(step["command"], user_id=None, publish_event=send_event)
                except ValueError as error:
                    result = {"error": str(error)}
            else:
                result = None
                attached = [{"ref": "photo"}] if step.get("attachments") else None
                message_module.MessageChain().handle_message(
                    channel=channel, source=SOURCES[case["channel"]], userid=userid, username="艾丽丝", is_channel_admin=web if channel == NotificationChannel.Web else None,
                    text=step.get("text", "").strip(), callback_data=step["callback"].replace("{id}", session) if "callback" in step else None, images=attached,
                    original_message_id=100 + index, original_chat_id=str(userid), reply_to_message_id=step.get("reply_to"))
            output = log.take()
            text = json.dumps(output, ensure_ascii=False)
            found = re.findall(r"(?:media|sites|subscribes):([0-9a-f]{12}):", text)
            if found:
                session = found[-1]
                text = re.sub(r"((?:media|sites|subscribes):)[0-9a-f]{12}:", r"\1<id>:", text)
            steps.append({**step, "output": json.loads(text), **({"result": result} if result is not None else {})})
        picker = media_module.MediaInteractionChain
        dirs = {"none": [], **{raw["title"]: [] for raw in world.get("medias", [])}}
        for raw in world.get("medias", []):
            dirs[raw["title"]] = [{"name": item.name, "save_path": item.save_path} for item in picker._get_download_dirs(media_info(raw))  # noqa: SLF001
                                  if not picker._is_auto_download_dir(item)]  # noqa: SLF001
        return {**case, "userid": userid, "source": SOURCES[case["channel"]], "resolved_dirs": dirs,
                "resolved_domains": {str(raw["id"]): raw["domain"] or site_domain(raw["url"]) for raw in world.get("sites", [])}, "steps": steps}

    def restarted(marker: dict[str, Any]) -> dict[str, Any]:
        """重启标记的文件内容，以及下一次启动、再下一次启动发出的消息。"""
        chain = system_chain()
        chain.save_cache(marker, system_chain._restart_file)  # noqa: SLF001
        content = files[system_chain._restart_file]  # noqa: SLF001
        log.take()
        posts = []
        for _ in range(2):
            chain.restart_finish()
            posts.append([item["post"] for item in log.take()])
        return {"marker": marker, "file": content.hex(), "posts": posts}

    cases = [run(case) for case in (*authorization_scenes(), *media_scenes(), *list_scenes(), *command_scenes())]
    names = [case["name"] for case in cases]
    assert len(names) == len(set(names)), [name for name in names if names.count(name) > 1]
    parse = media_module.MediaInteractionChain.parse_callback
    assert MediaType.TV
    return {"dialogs": cases, "titles": [{"text": text, "title": title_rules.is_media_title_like(text), "link": bool(url_tools.is_link(text))} for text in TITLES],
            "callbacks": [{"data": data, "result": parse(data)} for data in CALLBACKS], "commands": commands_module.build_command_items(),
            "restart": {"path": f"{DEFAULT_CACHE_REGION}/{system_chain._restart_file}", "markers": [restarted(marker) for marker in RESTART_MARKERS]},  # noqa: SLF001
            "menu": command._Command__trigger_register_commands_event()[1] if hasattr(command, "_Command__trigger_register_commands_event") else None}  # noqa: SLF001


API_TOKEN = "test-api-key-0123456789"
CORP = {"WECHAT_TOKEN": "tok", "WECHAT_ENCODING_AESKEY": "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG", "WECHAT_CORPID": "ww01"}
USERS = {"admin": {"id": 1, "name": "admin", "is_superuser": True}, "user": {"id": 3, "name": "user", "is_superuser": False}}


def notification_config(name: str, kind: str = "wechat", enabled: bool = True, **config: Any) -> dict[str, Any]:  # noqa: FBT001, FBT002
    return {"name": name, "type": kind, "enabled": enabled, "config": {**CORP, **config}, "switchs": []}


def api_requests(signed: dict[str, str]) -> list[dict[str, Any]]:
    """接口请求；``signed`` 是企业微信签过名的回调参数。"""
    from urllib.parse import urlencode  # noqa: PLC0415

    def verify(name: str, config: list[dict[str, Any]], **params: str) -> dict[str, Any]:
        query = urlencode({k: v for k, v in {"token": API_TOKEN, **signed, **params}.items() if v})
        return {"name": name, "method": "GET", "path": "/message/", "query": query, "config": config}

    def post(name: str, path: str, **request: Any) -> dict[str, Any]:
        return {"name": name, "method": "POST", "path": path, **request}

    token = f"token={API_TOKEN}"
    form = "application/x-www-form-urlencoded"
    event = json.dumps({"Event": "playback.start", "Item": {"Name": "甲"}}, ensure_ascii=False)
    multipart = f'--b\r\nContent-Disposition: form-data; name="data"\r\n\r\n{event}\r\n--b--\r\n'
    corp = notification_config("微信")
    return [
        verify("验证：全部参数正确", [corp]),
        verify("验证：指定来源", [notification_config("另一个", WECHAT_TOKEN="x"), corp], source="微信"),
        verify("验证：没有这个来源", [corp], source="别的"),
        verify("验证：没有配置", []),
        verify("验证：渠道停用", [notification_config("微信", enabled=False)]),
        verify("验证：智能机器人模式", [notification_config("微信", WECHAT_MODE="bot")]),
        verify("验证：其他类型的渠道", [notification_config("微信", kind="telegram")]),
        verify("验证：签名不符", [corp], msg_signature="0" * 40),
        verify("验证：密文损坏", [corp], echostr="AAAA"),
        verify("验证：企业编号不符", [notification_config("微信", WECHAT_CORPID="ww02")]),
        verify("验证：密钥无效", [notification_config("微信", WECHAT_ENCODING_AESKEY="short")]),
        verify("验证：缺少参数", [corp], nonce=""),
        verify("验证：缺少全部参数", [corp], **dict.fromkeys(signed, "")),
        {"name": "验证：没有令牌", "method": "GET", "path": "/message/"},
        post("消息：没有令牌", "/message/", content_type="application/json", body="{}"),
        post("消息：令牌错误", "/message/", query="token=bad", content_type="application/json", body="{}"),
        post("消息：JSON", "/message/", query=f"{token}&source=tg", content_type="application/json", body='{"message": {"text": "你好"}}'),
        post("消息：没有来源", "/message/", query=token, content_type="application/json", body="{}"),
        post("消息：表单", "/message/", query=f"{token}&source=slack", content_type=form, body="payload=%7B%7D&x=1"),
        post("消息：空正文", "/message/", query=f"{token}&source=tg"),
        post("网页：查询参数", "/message/web", query=urlencode({"text": "搜索 甲"}), user="admin"),
        post("网页：普通用户", "/message/web", query=urlencode({"text": "搜索 甲"}), user="user"),
        post("网页：没有文本", "/message/web", user="user"),
        post("网页：JSON 文本", "/message/web", query="text=old", user="user", content_type="application/json", body='{"text": "订阅 乙"}'),
        post("网页：JSON 没有文本", "/message/web", query="text=old", user="user", content_type="application/json", body='{"image": "data:image/png;base64,AA=="}'),
        post("网页：JSON 文本为 null", "/message/web", query="text=old", user="user", content_type="application/json; charset=utf-8", body='{"text": null}'),
        post("网页：图片列表", "/message/web", user="user", content_type="application/json", body='{"text": "看图", "images": ["a", "b"], "image": "c"}'),
        post("网页：图片文本", "/message/web", user="user", content_type="application/json", body='{"text": "看图", "images": "a"}'),
        post("网页：空图片", "/message/web", user="user", content_type="application/json", body='{"text": "看图", "images": [], "image": ""}'),
        post("网页：JSON 无效", "/message/web", query="text=old", user="user", content_type="application/json", body="{"),
        post("网页：JSON 不是对象", "/message/web", query="text=old", user="user", content_type="application/json", body="[1]"),
        post("网页：其他正文", "/message/web", query="text=old", user="user", content_type="text/plain", body='{"text": "x"}'),
        {"name": "命令：清单", "method": "GET", "path": "/message/commands", "user": "admin"},
        {"name": "命令：清单分页", "method": "GET", "path": "/message/commands", "query": "page=2&count=3", "user": "admin"},
        {"name": "命令：清单分页越界", "method": "GET", "path": "/message/commands", "query": "page=9&count=3", "user": "admin"},
        {"name": "命令：清单页码无效", "method": "GET", "path": "/message/commands", "query": "page=x", "user": "admin"},
        {"name": "命令：普通用户看清单", "method": "GET", "path": "/message/commands", "user": "user"},
        *(post(f"命令：执行 {body}", "/message/commands/run", user="admin", content_type="application/json", body=body) for body in (
            '{"command": "/version"}', '{"command": " version "}', '{"command": "/redo 7 themoviedb|1|电影"}', '{"command": "/none"}', '{"command": ""}',
            '{"command": "  "}', '{"command": "/"}', "{}", '{"command": 1}', '{"command": null}', "[]", "null", "", "{")),
        post("命令：普通用户执行", "/message/commands/run", user="user", content_type="application/json", body='{"command": "/version"}'),
        {"name": "回调：GET 没有令牌", "method": "GET", "path": "/webhook/"},
        {"name": "回调：GET", "method": "GET", "path": "/webhook/", "query": f"{token}&source=emby&Event=playback.start"},
        post("回调：没有令牌", "/webhook/", content_type=form, body="data=1"),
        post("回调：表单", "/webhook/", query=f"{token}&source=emby", content_type=form, body=urlencode({"data": event})),
        post("回调：multipart", "/webhook/", query=token, content_type="multipart/form-data; boundary=b", body=multipart),
        post("回调：JSON", "/webhook/", query=token, content_type="application/json", body=event),
        post("回调：multipart 损坏", "/webhook/", query=token, content_type="multipart/form-data; boundary=b", body="broken"),
        post("回调：空正文", "/webhook/", query=token),
    ]


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    """7 个接口的响应，以及交给消息链、媒体服务器回调链的内容（两条链是记录器）。"""
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import Depends, FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import command as command_module  # noqa: PLC0415
    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.context import get_background_task_registry  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import message as message_endpoint  # noqa: PLC0415
    from app.api.endpoints import webhook as webhook_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application import commands as commands_module  # noqa: PLC0415
    from app.adapters.external import wechat as crypt_module  # noqa: PLC0415
    from app.schemas.system import NotificationConf  # noqa: PLC0415

    config_write = _load("export_config_write_contract")
    calls: list[Any] = []

    class Messages:
        def process(self, body: bytes, form: Any, args: Any) -> None:
            calls.append({"process": {"body": body.decode(), "source": args.get("source")}})

        def handle_message(self, **kwargs: Any) -> None:
            calls.append({"web": {**kwargs, "channel": kwargs["channel"].value}})

    class Webhooks:
        def message(self, body: bytes | None, form: Any, args: Any) -> None:  # noqa: ARG002
            calls.append({"webhook": {"form": dict(form) if form else None, "args": {k: v for k, v in dict(args).items() if k != "token"}}})

    class Tasks:
        def create_sync(self, func: Any, *args: Any, owner: str) -> None:  # noqa: ARG002
            func(*args)

    message_endpoint.MessageChain = Messages  # type: ignore[attr-defined]
    webhook_endpoint.WebhookChain = Webhooks  # type: ignore[attr-defined]
    message_endpoint.resolve_background_task_registry = webhook_endpoint.resolve_background_task_registry = lambda registry: registry  # type: ignore[attr-defined]
    configs: list[Any] = []
    message_endpoint.get_notification_configs = lambda include_disabled=False: [c for c in configs if include_disabled or c.enabled]  # type: ignore[attr-defined]
    access.get_runtime_setting = lambda _name: API_TOKEN  # type: ignore[attr-defined]
    access.validate_api_credential_identity = lambda: None  # type: ignore[attr-defined]
    for name in ("DownloadChain", "SiteChain", "SubscribeChain", "SystemChain", "TransferChain"):
        getattr(command_module, name).__init__ = lambda self, *args, **kwargs: None  # noqa: ARG005
    command_module.get_scheduler = lambda: None
    command_module.get_plugin_manager = lambda: SimpleNamespace(get_plugin_commands=list)
    command_module.Command.init_commands = lambda self, pid=None: None  # type: ignore[method-assign]  # noqa: ARG005
    command = command_module.Command()
    command.get_commands()
    commands_module.register_command_class(lambda: command)
    message_endpoint.eventmanager = SimpleNamespace(send_event=lambda etype, data: calls.append({"command": {"event": etype.name, **data}}))  # type: ignore[attr-defined]

    def principal(request: Request) -> SimpleNamespace:
        name = request.headers.get("x-contract-user")
        if not name:
            raise HTTPException(status_code=401, detail="未登录")
        return SimpleNamespace(is_active=True, permissions={}, **USERS[name])

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(message_endpoint.router, prefix="/api/v1/message")
    app.include_router(webhook_endpoint.router, prefix="/api/v1/webhook")
    assert Depends
    app.dependency_overrides.update({auth_deps.get_current_user: principal, auth_deps.get_current_user_async: principal,
                                     get_background_task_registry: Tasks})
    client = TestClient(app, raise_server_exceptions=False)

    crypt = crypt_module.WXBizMsgCrypt(sToken=CORP["WECHAT_TOKEN"], sEncodingAESKey=CORP["WECHAT_ENCODING_AESKEY"], sReceiveId=CORP["WECHAT_CORPID"])
    crypt_module.Prpcrypt.get_random_str = staticmethod(lambda: b"0123456789abcdef")  # type: ignore[attr-defined]
    _, echo = crypt_module.Prpcrypt(crypt.key).encrypt("echo-7788", CORP["WECHAT_CORPID"])
    echo = echo.decode() if isinstance(echo, bytes) else echo
    _, signature = crypt_module.SHA1.getSHA1(CORP["WECHAT_TOKEN"], "1700000000", "n1", echo)
    signed = {"echostr": echo, "msg_signature": signature, "timestamp": "1700000000", "nonce": "n1"}

    exchanges = []
    for request in api_requests(signed):
        configs[:] = [NotificationConf(**item) for item in request.get("config", [])]
        calls.clear()
        headers = {k: v for k, v in {"x-contract-user": request.get("user"), "content-type": request.get("content_type")}.items() if v}
        url = "/api/v1" + request["path"] + ("?" + request["query"] if "query" in request else "")
        response = client.request(request["method"], url, headers=headers, content=request["body"].encode() if "body" in request else None)
        kind = response.headers.get("content-type", "")
        result = {"json": config_write._clean_all(response.json())} if "json" in kind else {"text": response.text}  # noqa: SLF001
        listed = {k: v for k, v in response.headers.items() if k.startswith("x-")}
        exchanges.append({"request": request, "status": response.status_code, "content_type": kind.split(";")[0], **result,
                          "headers": listed, "calls": json.loads(json.dumps(calls, ensure_ascii=False))})
    names = [item["request"]["name"] for item in exchanges]
    assert len(names) == len(set(names)), [name for name in names if names.count(name) > 1]
    return {"users": USERS, "exchanges": exchanges}


CHILDREN = {"dialogs": child_dialogs, "api": child_api}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0
    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    data = transfer._run_child("dialogs", python_repo)  # noqa: SLF001
    dialogs = data.pop("dialogs")
    steps = sum(len(case["steps"]) for case in dialogs)

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001

    transfer._write(output / "dialogs.json", {"meta": meta({  # noqa: SLF001
        "count": len(dialogs), "steps": steps, "normalization": {"session": "随机的会话编号换成 <id>；步骤里的 {id} 为最近一次输出里的编号"}}), "dialogs": dialogs})
    transfer._write(output / "titles.json", {"meta": meta({"count": len(data["titles"]), "callbacks": len(data["callbacks"])}), **data})  # noqa: SLF001
    api = transfer._run_child("api", python_repo)  # noqa: SLF001
    transfer._write(output / "api.json", {"meta": meta({"count": len(api["exchanges"])}), **api})  # noqa: SLF001
    print(f"接口 {len(api['exchanges'])} 个请求；对话 {len(dialogs)} 组 {steps} 步，标题 {len(data['titles'])} 条，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
