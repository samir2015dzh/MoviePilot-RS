#!/usr/bin/env python3
"""
从 Python 版导出新增订阅、元数据检查与相关接口契约（工单 #79）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_create_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_create \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

运行真实的 ``SubscribeChain``（新增、检查、总集数回落、缺集范围）、``DownloadChain.get_no_exists_info``、订阅仓储与命令，
以及接口函数。替换的边界：``MediaChain`` 的识别、身份转换与补图（按场景的媒体表返回）、媒体库存在性、事件总线、消息发送、
自动搜索入队（#82）、待确认核对与完成对账（#80）。每次越过边界都按次序记入 ``calls``。元数据检查读取的订阅固定为
主键次序（原查询没有排序，更新后的行序由存储决定）。

输出：

- ``chain.json``：订阅链的操作序列，每步的返回值与 ``calls``，场景结束后订阅、历史、活动与 Outbox 四张表的原文；
- ``api.json``：``POST /subscribe/``、``POST /subscribe/seerr``、``GET|POST /subscribe/check`` 的响应与 ``calls``。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_create_contract.py"
SCRIPTS = Path(__file__).resolve().parent
API_TOKEN = "test-api-key-0123456789"
APP_DOMAIN = "mp.example.com"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


base = _load("export_subscribe_contract")
site, transfer = base.site, base.transfer
MOVIE, TV, ADMIN, USER = base.MOVIE, base.TV, base.ADMIN, base.USER


# ---------------------------------------------------------------------------
# 样例：媒体
# ---------------------------------------------------------------------------
def tmdb(mid: str, title: str, mtype: str, **cols: Any) -> dict[str, Any]:
    return {"media_source": "themoviedb", "media_id": mid, "title": title, "type": mtype, "year": "2024", "vote_average": 8.1,
            "overview": f"{title}简介", "poster_path": f"https://image.example/original/{mid}.jpg",
            "backdrop_path": f"https://image.example/original/{mid}-b.jpg", **cols}


def seasons(**counts: int) -> dict[str, list[int]]:
    return {key[1:]: list(range(1, count + 1)) for key, count in counts.items()}


MEDIA: dict[str, dict[str, Any]] = {
    "themoviedb:100": tmdb("100", "剧甲", TV, seasons=seasons(s0=3, s1=12, s2=8)),
    "themoviedb:100@g1": tmdb("100", "剧甲", TV, seasons=seasons(s1=6), episode_group="g1"),
    "themoviedb:200": tmdb("200", "电影甲", MOVIE),
    "themoviedb:201": tmdb("201", "电影乙", MOVIE, year=None, poster_path=None, backdrop_path=None, vote_average=None, overview=None),
    "themoviedb:300": tmdb("300", "无季剧", TV),
    "themoviedb:400": tmdb("400", "系列片", "系列"),
    "douban:35": {**tmdb("35", "剧乙 第二季", TV, seasons=seasons(s1=10, s2=10)), "media_source": "douban", "year": "2025"},
    "douban:36": {**tmdb("36", "电影丙", MOVIE), "media_source": "douban"},
    "bangumi:9": {**tmdb("9", "动画丁 第3季", TV, seasons=seasons(s3=24)), "media_source": "bangumi"},
    "imdb:tt7": {**tmdb("tt7", "Movie Seven", MOVIE), "media_source": "imdb"},
    "themoviedb:350": tmdb("350", "剧乙", TV, seasons=seasons(s1=20, s2=11)),
    "themoviedb:360": tmdb("360", "电影丙", MOVIE),
    "themoviedb:370": tmdb("370", "第七部", MOVIE),
}
BY_TITLE = {"剧甲": "themoviedb:100", "电影甲": "themoviedb:200", "剧乙": "douban:35", "电影丙": "douban:36", "系列片": "themoviedb:400"}
PROJECTIONS = {"douban:35": {"id": 350, "season": 2}, "douban:36": {"id": 360}, "imdb:tt7": {"id": "370"}}


# ---------------------------------------------------------------------------
# 样例：订阅链
# ---------------------------------------------------------------------------
def add(title: str, **args: Any) -> dict[str, Any]:
    return {"op": "add", "args": {"title": title, "username": ADMIN, **args}}


def check(**args: Any) -> dict[str, Any]:
    return {"op": "check", "args": {"reconcile": False, **args}}


def missing(sid: int, **args: Any) -> dict[str, Any]:
    return {"op": "missing", "args": {"id": sid, **args}}


def precheck(sid: int, media: str) -> dict[str, Any]:
    return {"op": "precheck", "args": {"id": sid, "media": media}}


def sub(sid: int, name: str, mid: str, mtype: str = TV, **cols: Any) -> dict[str, Any]:
    row = {"id": sid, "name": name, "year": "2023", "type": mtype, "media_source": "themoviedb", "media_id": mid, "state": "R",
           "username": ADMIN, "best_version": 0, "best_version_full": 0, "last_update": "2026-01-02 03:04:05"}
    if mtype == TV:
        row.update({"season": 1, "total_episode": 12, "start_episode": 0, "lack_episode": 12})
    return {**row, **cols}


def rows(*subscribes: dict[str, Any]) -> list[str]:
    return site._rows_sql("subscribe", list(subscribes))  # noqa: SLF001


TMDB100 = {"media_source": "themoviedb", "media_id": "100"}
TMDB200 = {"media_source": "themoviedb", "media_id": "200"}
DOUBAN35 = {"media_source": "douban", "media_id": "35"}
DEFAULTS = {
    "DefaultTvSubscribeConfig": {
        "quality": "WEB-DL", "resolution": "1080p", "effect": "", "include": "内嵌", "exclude": "枪版", "best_version": 1,
        "best_version_full": 0, "search_imdbid": 1, "sites": [3, 4], "downloader": "qb", "save_path": "/media/tv",
        "filter_groups": ["规则一"], "unknown": "x"},
    "DefaultMovieSubscribeConfig": {"quality": "BluRay", "best_version": 1, "sites": []},
}


def chain_scenarios() -> list[dict[str, Any]]:
    return [
        {"name": "add_identity", "steps": [
            add("剧甲", year="2024", season=2, **TMDB100), add("剧甲", **TMDB100), add("剧甲", **TMDB100),
            add("剧甲", season=0, **TMDB100), add("剧甲", season=9, **TMDB100), add("剧甲", episode_group="g1", season=1, **TMDB100),
            add("电影甲", mtype=MOVIE, season=1, **TMDB200), add("电影甲", username="u2", channel="Telegram", source="机器人",
                                                             userid="42", **TMDB200),
            add("随便", message=False, media_source="themoviedb", media_id="201"),
            add("没有", media_source="themoviedb", media_id="999"), add("剧甲", media_source="themoviedb"),
            add("剧甲", media_id="100"), add("剧甲", media_source="", media_id=""), add("剧甲", media_source="themoviedb", media_id="0"),
        ]},
        {"name": "add_title", "steps": [
            add("剧甲 第2季 (2024)"), add("电影甲", year="2024", mtype=MOVIE), add("剧甲", mtype=TV, year=""), add("查无此片"),
            add("系列片"), add("剧甲", season=1, username=None), add("剧甲", season=1, username=""),
        ]},
        {"name": "add_episodes", "steps": [
            add("无季剧", media_source="themoviedb", media_id="300"),
            add("无季剧", media_source="themoviedb", media_id="300", options={"total_episode": 5}),
            add("剧甲", season=1, options={"total_episode": 20, "lack_episode": 3, "start_episode": 2}, **TMDB100),
            add("剧甲", season=2, options={"total_episode": 0, "lack_episode": 2}, **TMDB100),
        ]},
        {"name": "add_episodes_event", "override": {"updated": True, "total_episode": 30}, "steps": [
            add("剧甲", season=1, **TMDB100), add("剧甲", season=9, **TMDB100)]},
        {"name": "add_episodes_event_lower", "override": {"updated": True, "total_episode": 3}, "steps": [add("剧甲", **TMDB100)]},
        {"name": "add_episodes_event_ignored", "override": {"updated": False, "total_episode": 30}, "steps": [add("剧甲", **TMDB100)]},
        {"name": "add_defaults", "config": DEFAULTS, "steps": [
            add("剧甲", season=1, **TMDB100),
            add("剧甲", season=2, options={"quality": "HDTV", "best_version": 0, "best_version_full": 1, "sites": [9], "search_imdbid": 0,
                                       "filter_groups": [], "save_path": "", "effect": "HDR"}, **TMDB100),
            add("电影甲", options={"best_version": False, "sites": [], "keyword": "关键词"}, **TMDB200),
            add("系列片"),
        ]},
        {"name": "add_category", "steps": [
            add("剧甲", season=1, options={"media_category_id": "tv.anime"}, **TMDB100),
            add("剧甲", season=2, options={"media_category": "旧/路径"}, **TMDB100),
            add("剧甲", season=0, options={"media_category_id": "movie.cn"}, **TMDB100),
            add("剧甲", season=0, exist_ok=True, options={"media_category_id": "none"}, **TMDB100),
            add("剧甲", season=0, message=False, options={"media_category": "../x"}, **TMDB100),
            add("电影甲", userid="42", channel="Telegram", options={"media_category_id": "tv.off"}, **TMDB200),
        ]},
        {"name": "add_convert", "steps": [
            add("剧乙", **DOUBAN35), add("电影丙", media_source="douban", media_id="36"), add("Movie Seven", media_source="imdb", media_id="tt7"),
            add("动画丁", media_source="bangumi", media_id="9"),
        ]},
        {"name": "add_convert_title", "steps": [add("剧乙"), add("电影丙", mtype=MOVIE)]},
        {"name": "add_convert_season", "steps": [add("剧乙", season=1, **DOUBAN35)]},
        {"name": "add_convert_projected_season", "media": {"douban:35": {**MEDIA["douban:35"], "title": "剧乙"}},
         "steps": [add("剧乙", **DOUBAN35)]},
        {"name": "add_convert_projected_season_zero", "media": {"douban:35": {**MEDIA["douban:35"], "title": "剧乙"}},
         "projections": {"douban:35": {"id": 350, "season": 0}}, "steps": [add("剧乙", **DOUBAN35)]},
        {"name": "add_convert_disabled", "recognize_source": "douban", "steps": [
            add("剧乙", **DOUBAN35), add("电影丙", media_source="douban", media_id="36")]},
        {"name": "add_convert_missing", "projections": {"douban:35": None, "douban:36": {"id": 999}}, "steps": [
            add("剧乙", **DOUBAN35), add("电影丙", media_source="douban", media_id="36")]},
        {"name": "add_convert_error", "projections": {"douban:35": "error"}, "steps": [add("剧乙", **DOUBAN35)]},
        {"name": "add_recognize_error", "media": {"themoviedb:100": "error"}, "steps": [add("剧甲", **TMDB100)]},
        {"name": "add_existing_cross_source", "recognize_source": "douban",
         "seed": rows(sub(1, "剧乙", "350", season=2), sub(2, "电影丙", "360", MOVIE, username=USER)), "steps": [
             add("剧乙", season=2, **DOUBAN35), add("剧乙", season=1, **DOUBAN35), add("电影丙", media_source="douban", media_id="36"),
             add("电影丙", username=USER, media_source="douban", media_id="36"),
             add("电影丙", username="", media_source="douban", media_id="36"),
         ]},
        {"name": "add_owner_scope", "seed": rows(sub(1, "剧甲", "100")), "steps": [
            add("剧甲", season=1, username="u3", options={"owner_scope": False}, **TMDB100),
            add("剧甲", season=1, username=USER, options={"owner_scope": True}, **TMDB100),
            add("剧甲", season=1, username=USER, options={"owner_scope": True}, **TMDB100),
        ]},
        {"name": "add_search_failure", "search": "fail", "steps": [add("电影甲", **TMDB200)]},
        {"name": "add_publish_failure", "publish": "fail", "steps": [add("电影甲", **TMDB200)]},
        {"name": "check_update", "seed": rows(
            sub(1, "旧名", "100"), sub(2, "旧名二", "100", season=2, total_episode=6, lack_episode=1, note=[1, 2, 3, 4, 5]),
            sub(3, "旧电影", "200", MOVIE), sub(4, "手动", "100", season=1, total_episode=30, lack_episode=20, manual_total_episode=1, username=USER),
            sub(5, "没有该季", "100", season=7, total_episode=5, lack_episode=5), sub(6, "识别不到", "999"),
            sub(7, "", "100"), sub(8, "坏类型", "100", "音乐"), sub(9, "合集", "201", MOVIE, state="P"),
            sub(10, "剧集组", "100", season=1, episode_group="g1", total_episode=4, lack_episode=4, state="S"),
        ), "steps": [check(), check(mtype=MOVIE), check(mtype=TV, reconcile=True), check(mtype="音乐")]},
        {"name": "check_best_version", "seed": rows(
            sub(1, "洗版", "100", best_version=1, total_episode=10, lack_episode=3, note=[1, 2], episode_priority={"1": 100, "2": 80},
                current_priority=80),
            sub(2, "洗版不变", "100", best_version=1, username=USER, episode_priority={"1": 100, "2": 100}, current_priority=0),
            sub(3, "全集洗版", "100", season=2, best_version=1, best_version_full=1, total_episode=20, lack_episode=20, current_priority=90),
            sub(4, "电影洗版", "200", MOVIE, best_version=1, current_priority=80),
            sub(5, "回落", "100", season=2, best_version=1, total_episode=12, lack_episode=12, note=[1, 2, 10],
                episode_priority={"1": 100, "10": 60}, username=USER),
        ), "steps": [check(reconcile=True), check()]},
        {"name": "check_decrease", "seed": rows(
            sub(1, "回落入库", "100", season=2, total_episode=12, lack_episode=2), sub(2, "回落无库", "350", season=2, total_episode=15),
            sub(3, "回落带开始集", "350", season=1, total_episode=25, start_episode=5, note=[22]),
        ), "library": {"themoviedb:100": {"2": list(range(1, 11))}, "themoviedb:350": {"1": [1, 2, 23]}}, "steps": [check()]},
        {"name": "check_decrease_satisfied", "seed": rows(sub(1, "全部入库", "100", season=2, total_episode=9)),
         "library": {"themoviedb:100": {"2": list(range(1, 10))}}, "steps": [check()]},
        {"name": "check_decrease_library_failure", "seed": rows(sub(1, "库故障", "100", season=2, total_episode=9)),
         "library": {"themoviedb:100": "fail"}, "steps": [check()]},
        {"name": "check_event", "override": {"updated": True, "total_episode": 24}, "seed": rows(
            sub(1, "旧名", "100"), sub(2, "手动", "100", season=2, manual_total_episode=1, total_episode=50)), "steps": [check(), check()]},
        {"name": "check_identity", "seed": rows(
            sub(1, "剧乙", "35", media_source="douban", season=None, total_episode=10, lack_episode=10),
            sub(2, "电影丙", "36", MOVIE, media_source="douban"), sub(3, "七", "tt7", MOVIE, media_source="imdb"),
            sub(4, "动画丁", "9", media_source="bangumi", season=3, total_episode=24),
        ), "steps": [check(), check()]},
        {"name": "check_identity_conflict", "seed": rows(
            sub(1, "剧乙", "350", season=2, total_episode=11), sub(2, "剧乙", "35", media_source="douban", season=2, total_episode=10)),
         "steps": [check()]},
        {"name": "check_identity_kept", "projections": {"douban:35": None, "douban:36": "error"}, "seed": rows(
            sub(1, "剧乙", "35", media_source="douban", season=2, total_episode=10),
            sub(2, "电影丙", "36", MOVIE, media_source="douban"), sub(3, "七", "tt7", MOVIE, media_source="imdb")),
         "media": {"themoviedb:370": None}, "steps": [check()]},
        {"name": "check_identity_disabled", "recognize_source": "douban", "seed": rows(
            sub(1, "剧乙", "35", media_source="douban", season=2, total_episode=10)), "steps": [check()]},
        {"name": "check_error", "media": {"themoviedb:100": "error"}, "seed": rows(sub(1, "甲", "200", MOVIE), sub(2, "乙", "100"),
                                                                                 sub(3, "丙", "201", MOVIE)), "steps": [check()]},
        {"name": "check_conflict", "completion_conflicts": [1], "seed": rows(sub(1, "甲", "200", MOVIE), sub(2, "乙", "201", MOVIE)),
         "steps": [check(reconcile=True)]},
        {"name": "check_empty", "steps": [check(reconcile=True)]},
        {"name": "precheck", "seed": rows(
            sub(1, "甲", "100", total_episode=10), sub(2, "乙", "100", season=2, total_episode=12, note=[11]),
            sub(3, "手动", "100", season=2, username=USER, manual_total_episode=1), sub(4, "电影", "200", MOVIE),
            sub(5, "无季", "100", season=None), sub(6, "没有该季", "100", season=9), sub(7, "不变", "100", username=USER),
            sub(8, "洗版", "100", season=2, username="u3", best_version=1, total_episode=12, episode_priority={"1": 100, "9": 80, "12": 60}),
        ), "steps": [precheck(1, "themoviedb:100"), precheck(2, "themoviedb:100"), precheck(3, "themoviedb:100"), precheck(4, "themoviedb:200"),
                     precheck(5, "themoviedb:100"), precheck(6, "themoviedb:100"), precheck(7, "themoviedb:100"), precheck(8, "themoviedb:100")]},
        {"name": "missing_scope", "seed": rows(
            sub(1, "甲", "100", total_episode=12, start_episode=3, note=[3, 4, 4.0, "5", True]), sub(2, "乙", "100", season=2, total_episode=0),
            sub(3, "丙", "100", season=2, total_episode=20, manual_total_episode=1, start_episode=15, username=USER),
            sub(4, "电影", "200", MOVIE), sub(5, "电影下过", "201", MOVIE, note=[1]), sub(6, "特别季", "100", season=0, total_episode=3),
            sub(7, "无季", "100", season=None, total_episode=5), sub(8, "起点过大", "100", username=USER, start_episode=20),
            sub(9, "全下过", "100", username="u3", note=list(range(1, 13))), sub(10, "没有身份", "100", media_source=None, media_id=None),
        ), "library": {"themoviedb:100": {"0": [1, 2], "2": [1, 2, 3]}}, "steps": [missing(i) for i in range(1, 11)]},
        {"name": "missing_best_version", "seed": rows(
            sub(1, "分集", "100", best_version=1, start_episode=2, note=[2], episode_priority={"2": 100, "3": 80, "4": 0}),
            sub(2, "全集", "100", season=2, best_version=1, best_version_full=1, start_episode=2, note=[2]),
            sub(3, "完成", "100", season=2, best_version=1, username=USER, total_episode=2, manual_total_episode=1,
                episode_priority={"1": 100, "2": 100}),
            sub(4, "电影", "200", MOVIE, best_version=1, current_priority=100), sub(5, "电影未完", "201", MOVIE, best_version=1, current_priority=90),
            sub(6, "下过", "100", season=2, best_version=1, username="u3", total_episode=3, manual_total_episode=1,
                episode_priority={"1": 10, "2": 20, "3": 30}),
            sub(7, "无季", "100", season=None, best_version=1, total_episode=3),
        ), "steps": [missing(i, accept=a) for i in range(1, 8) for a in (False, True)]},
        {"name": "missing_library_failure", "seed": rows(sub(1, "甲", "100"), sub(2, "电影", "200", MOVIE)),
         "library": {"themoviedb:100": "fail", "themoviedb:200": "fail"}, "steps": [missing(1), missing(2)]},
    ]


# ---------------------------------------------------------------------------
# 样例：接口
# ---------------------------------------------------------------------------
def req(method: str, path: str, **extra: Any) -> dict[str, Any]:
    return {"method": method, "path": "/subscribe" + path, **extra}


def create(body: Any, user: str = USER) -> dict[str, Any]:
    return req("POST", "/", user=user, body=body)


def seerr(body: Any, authorization: str | None = API_TOKEN) -> dict[str, Any]:
    extra = {"authorization": authorization} if authorization is not None else {}
    return req("POST", "/seerr", body=body, **extra)


def approved(media: Any, **cols: Any) -> dict[str, Any]:
    return {"notification_type": "MEDIA_APPROVED", "subject": "请求标题", "media": media,
            "request": {"requestedBy_username": "seerr-user"}, **cols}


def requested(value: Any) -> list[dict[str, Any]]:
    return [{"name": "其他", "value": "x"}, {"name": "Requested Seasons", "value": value}, {"name": "Requested Seasons", "value": "2"}]


def api_scenarios() -> list[dict[str, Any]]:
    tv = {"media_type": "tv", "tmdbId": 100}
    movie = {"media_type": "movie", "tmdbId": "200"}
    return [
        {"name": "create", "requests": [
            create({"name": "剧甲", "type": TV, "season": 1, **TMDB100}), create({"name": "剧甲", "type": TV, "season": 1, **TMDB100}),
            create({"name": "剧甲", "type": "tv", "season": 1, "username": USER, **TMDB100}, ADMIN),
            create({"name": "电影甲", "type": "movie", "year": "2024"}), create({"name": "剧甲", "type": " 电视剧 ", "season": 2}),
            create({"name": "x", "type": "音乐会"}), create({"name": "x", "type": "  "}), create({}), create({"name": None, **TMDB200}, ADMIN),
            create({"name": "剧甲", "media_source": None, "media_id": None}),
            create({"name": "剧甲", "media_source": "themoviedb", "media_id": "999"}),
        ]},
        {"name": "create_impersonation", "seed": rows(sub(1, "剧甲", "100")), "requests": [
            create({"name": "剧甲", "type": TV, "season": 1, "username": ADMIN, "owner_scope": False, "userid": 1, "channel": "Telegram",
                    "message": False, "exist_ok": False, **TMDB100}),
            create({"name": "剧甲", "type": TV, "season": 1, "username": ADMIN, **TMDB100}),
            create({"name": "电影甲", "type": MOVIE, "username": None, **TMDB200}),
            create({"name": "电影甲", "type": MOVIE, "username": "", **TMDB200}, "other"),
        ]},
        {"name": "create_fields", "config": DEFAULTS, "requests": [
            create({"id": 77, "name": "剧甲", "type": TV, "season": 1, "year": "2024", "state": "S", "note": [1, 2], "lack_episode": 3, "vote": 1.5,
                    "total_episode": 8, "quality": "HDTV", "sites": [5], "best_version": 0, "date": "2020-01-01 00:00:00", "keyword": "词",
                    "current_priority": 100, "episode_priority": {"1": 100}, "last_update": "2020-01-01 00:00:00", "custom_words": "a => b",
                    "filter_groups": ["规则二"], "search_interval": 12, "classification_source": "x", **TMDB100}, ADMIN),
            create({"name": "剧甲", "type": TV, "season": 2, "media_category_id": "", "media_category": "旧/路径", **TMDB100}, ADMIN),
            create({"name": "剧甲", "type": TV, "season": 0, "media_category_id": "tv.anime", **TMDB100}, ADMIN),
            create({"name": "电影甲", "type": MOVIE, "media_category_id": "tv.anime", **TMDB200}, ADMIN),
            create({"name": "剧甲", "type": TV, "season": 1, "episode_group": "g1", **TMDB100}, ADMIN),
        ]},
        {"name": "create_identity", "requests": [
            create({"name": "剧甲", "media_source": "themoviedb"}), create({"name": "剧甲", "media_id": "100"}),
            create({"name": "剧甲", "media_source": "themoviedb", "media_id": "0"}), create({"name": "剧甲", "media_source": "", "media_id": ""}),
            create({"name": "剧甲", "media_source": "坏 来源", "media_id": "1"}), create({"name": "剧甲", "media_source": "tmdb", "media_id": " 100 "}),
            create({"name": "剧乙 第二季", "type": TV, **DOUBAN35}), create({"name": "动画丁 第3季", "type": TV, "media_source": "bangumi", "media_id": "9"}),
        ]},
        {"name": "create_invalid", "requests": [create([1]), create({"name": "x", "season": "a"}), req("POST", "/", user=USER, raw="{")]},
        {"name": "create_error", "media": {"themoviedb:100": "error"}, "requests": [create({"name": "剧甲", **TMDB100})]},
        {"name": "seerr", "requests": [
            seerr(approved(movie)), seerr(approved({**tv, "tmdbId": "100"}, extra=requested("1, 2"))), seerr(approved(tv)),
            seerr(approved(tv, extra=[])), seerr(approved(tv, extra=requested("0, x, 1,2, 9"))),
            seerr(approved(movie, notification_type="MEDIA_AUTO_APPROVED", request={})),
            seerr(approved({"media_type": "movie", "tmdbId": 201}, subject=7)),
            seerr(approved({"media_type": "movie", "tmdbId": 201}, request={"requestedBy_username": None})),
            seerr(approved({"media_type": "movie", "tmdbId": 999})),
        ]},
        {"name": "seerr_rejected", "requests": [
            seerr(approved(movie), None), seerr(approved(movie), "wrong"), seerr(approved(movie), ""),
            seerr(approved(movie), f"Bearer {API_TOKEN}"), seerr(approved(movie), API_TOKEN.upper()),
            seerr({"notification_type": "TEST_NOTIFICATION"}), seerr({"x": 1}), seerr(approved(movie, subject="")), seerr(approved({})),
            seerr(approved({"media_type": "movie", "tmdbId": 0})), seerr({"notification_type": "MEDIA_APPROVED", "subject": "x"}),
            seerr({}), seerr([]), seerr(None), seerr([1]), seerr(approved(None)), seerr(approved(movie, request=None)),
            seerr(approved(tv, extra=None)), seerr(approved(tv, extra=[1])), seerr(approved(tv, extra=requested(None))),
            req("POST", "/seerr", authorization=API_TOKEN, raw="{"), req("POST", "/seerr", authorization=API_TOKEN, raw=""),
        ]},
        {"name": "check", "requests": [
            req(method, "/check", user=user, **({"query": {"type": mtype}} if mtype is not None else {}))
            for method in ("GET", "POST") for user in (ADMIN, USER) for mtype in (None, TV, MOVIE, "tv", "")
        ]},
    ]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
class Harness:
    """真实订阅链加边界替身；``calls`` 按次序记录每次越界调用。"""

    def __init__(self, python_repo: str, db_url: str) -> None:  # noqa: C901, PLR0915
        base._setup(python_repo)  # noqa: SLF001
        from contextlib import contextmanager  # noqa: PLC0415
        from types import SimpleNamespace  # noqa: PLC0415

        import app.application.subscription.write as write_module  # noqa: PLC0415
        import app.chain.download.existence as existence  # noqa: PLC0415
        import app.chain.subscribe.create as create_module  # noqa: PLC0415
        import app.chain.subscribe.identity as identity_module  # noqa: PLC0415
        import app.chain.subscribe.query as query_module  # noqa: PLC0415
        import app.chain.subscribe.refresh as refresh_module  # noqa: PLC0415
        from app.application.mediaserver import MediaServerQueryError  # noqa: PLC0415
        from app.application.subscription.contract import SubscriptionCompletionConflictError  # noqa: PLC0415
        from app.application.subscription.mutation import SyncSubscriptionMutationService  # noqa: PLC0415
        from app.chain.download import DownloadChain  # noqa: PLC0415
        from app.chain.subscribe.facade import SubscribeChain  # noqa: PLC0415
        from app.db.adapters.outbox import SqlAlchemyOutboxDispatchStore, SqlAlchemyOutboxStager  # noqa: PLC0415
        from app.db.adapters.subscription import SessionSubscriptionRepository, TransactionalSubscriptionRepository  # noqa: PLC0415
        from app.db.uow import SqlAlchemyUnitOfWork  # noqa: PLC0415
        from app.domain.context import MediaInfo  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415
        from app.schemas.mediaserver import ExistMediaInfo  # noqa: PLC0415
        from app.schemas.types import MediaType  # noqa: PLC0415

        # 总集数修正写入的更新时间取固定时钟
        refresh_module.datetime = write_module.datetime
        settings.APP_DOMAIN = APP_DOMAIN
        settings.API_TOKEN = API_TOKEN
        self.settings = settings
        self.engine, factory, _aengine, afactory = site._engines(db_url)  # noqa: SLF001
        self.factory = factory
        self.calls: list[Any] = []
        self.scenario: dict[str, Any] = {}
        calls = self.record

        def media_info(spec: Any) -> Any:
            if spec is None:
                return None
            if spec == "error":
                raise RuntimeError("识别失败")
            data = {**spec, "type": MediaType(spec["type"])}
            if "seasons" in data:
                data["seasons"] = {int(k): list(v) for k, v in data["seasons"].items()}
            media = MediaInfo()
            media.from_dict(data)
            return media

        self.media_info = media_info

        def text(value: Any) -> Any:
            return None if value is None else getattr(value, "value", str(value))

        def meta_view(meta: Any) -> Any:
            return None if meta is None else [meta.name, meta.year, text(meta.type), meta.begin_season]

        def lookup(source: Any, media_id: Any, group: Any) -> Any:
            table = {**MEDIA, **self.scenario.get("media", {})}
            key = f"{text(source)}:{media_id}"
            grouped = f"{key}@{group}"
            return media_info(table[grouped] if grouped in table else table.get(key))

        class FakeMediaChain:
            def recognize_media(self, meta: Any = None, mtype: Any = None, media_source: Any = None, media_id: Any = None,
                                episode_group: Any = None, cache: bool = True) -> Any:
                calls("recognize", meta_view(meta), text(mtype), text(media_source), media_id, episode_group, cache)
                return lookup(media_source, media_id, episode_group)

            def recognize_by_meta(self, meta: Any, media_source: Any = None, episode_group: Any = None,
                                  obtain_images: bool = True) -> Any:
                calls("recognize_by_meta", meta_view(meta), text(media_source), episode_group, obtain_images)
                source, _, media_id = BY_TITLE.get(meta.name, "none:0").partition(":")
                return lookup(source, media_id, episode_group)

            def convert_media_identity(self, *, target_source: Any, media_source: Any, media_id: Any, mtype: Any, season: Any) -> Any:
                assert text(target_source) == "themoviedb"
                calls("convert", text(media_source), media_id, text(mtype), season)
                table = {**PROJECTIONS, **outer.scenario.get("projections", {})}
                found = table.get(f"{text(media_source)}:{media_id}")
                if found == "error":
                    raise RuntimeError("转换失败")
                return found

            async def async_recognize_media(self, **kwargs: Any) -> Any:
                return self.recognize_media(**kwargs)

            async def async_recognize_by_meta(self, meta: Any, **kwargs: Any) -> Any:
                return self.recognize_by_meta(meta, **kwargs)

            async def async_convert_media_identity(self, **kwargs: Any) -> Any:
                return self.convert_media_identity(**kwargs)

        outer = self
        for module in (create_module, identity_module, refresh_module):
            module.MediaChain = FakeMediaChain

        class ExistingMediaChain:
            def recognize_media(self, mtype: Any = None, media_source: Any = None, media_id: Any = None, episode_group: Any = None) -> Any:
                calls("recognize_existing", text(mtype), text(media_source), media_id, episode_group)
                return lookup(media_source, media_id, episode_group)

        existence.MediaChain = ExistingMediaChain
        existence.get_mediaserver_configs = lambda: []

        def media_exists(mediainfo: Any, itemid: Any = None, server: Any = None, *, query: Any = None,  # noqa: ARG001
                         raise_on_query_failure: bool = False) -> Any:
            calls("exists", mediainfo.title, raise_on_query_failure)
            found = self.scenario.get("library", {}).get(f"{text(mediainfo.media_source)}:{mediainfo.media_id}")
            if found == "fail":
                if raise_on_query_failure:
                    raise MediaServerQueryError("媒体库查询失败")
                return None
            if found is None:
                return None
            return ExistMediaInfo(type=mediainfo.type, seasons={int(k): v for k, v in found.items()})

        def download_chain() -> Any:
            chain = object.__new__(DownloadChain)
            chain.media_server_repository = SimpleNamespace(get_item_id=lambda **_: None)
            chain.media_exists = media_exists
            return chain

        refresh_module.DownloadChain = download_chain
        query_module.get_configured_system_config = lambda: self.scenario.get("config", {})

        # 总集数推算是链式事件，其余为广播事件
        def send_event(kind: Any, data: Any) -> Any:
            if text(kind) == "subscribe.episodes.refresh":
                calls("episodes_refresh", text(data.media_source), data.media_id, data.season, data.current_total_episode,
                      data.subscribe_id, data.scene, data.updated, data.total_episode, data.source, data.reason, data.mediainfo.title)
                override = self.scenario.get("override")
                if override is None:
                    return None
                data.updated, data.total_episode = override["updated"], override["total_episode"]
                return SimpleNamespace(event_data=data)
            if self.scenario.get("publish") == "fail":
                raise RuntimeError("事件总线故障")
            calls("event", text(kind), json.dumps(data, ensure_ascii=False, default=text))
            return None

        async def async_send_event(kind: Any, data: Any) -> Any:
            return send_event(kind, data)

        bus = SimpleNamespace(send_event=send_event, async_send_event=async_send_event)
        refresh_module.eventmanager = bus

        chain = self.chain = object.__new__(SubscribeChain)
        chain.eventmanager = bus
        repository = chain.subscription_repository = TransactionalSubscriptionRepository(
            sync_session=factory, async_session=afactory)
        # 查询没有排序，更新后的行序由存储决定；契约固定为主键次序
        unordered = repository.list
        repository.list = lambda *args, **kwargs: sorted(unordered(*args, **kwargs), key=lambda s: s.id)

        @contextmanager
        def mutation_scope() -> Any:
            session = factory()
            try:
                yield SyncSubscriptionMutationService(
                    repository=SessionSubscriptionRepository(session), unit_of_work=SqlAlchemyUnitOfWork(session),
                    outbox=SqlAlchemyOutboxStager(session), dispatch_store=SqlAlchemyOutboxDispatchStore(factory),
                    publish_modified=lambda payload: send_event("subscribe.modified", payload))
            finally:
                session.close()

        chain.sync_subscription_mutation_scope = mutation_scope

        def obtain_images(mediainfo: Any) -> Any:
            calls("images", mediainfo.title)
            if not mediainfo.backdrop_path:
                mediainfo.backdrop_path = "https://image.example/original/fanart.jpg"
            return mediainfo

        async def async_obtain_images(mediainfo: Any) -> Any:
            return obtain_images(mediainfo)

        def post_message(message: Any) -> None:
            calls("message", json.dumps(message.model_dump(mode="json"), ensure_ascii=False))

        async def async_post_message(message: Any) -> None:
            post_message(message)

        def queue(subscribe_id: int) -> None:
            calls("search", subscribe_id)
            if self.scenario.get("search") == "fail":
                raise RuntimeError("入队失败")

        async def async_queue(subscribe_id: int) -> None:
            queue(subscribe_id)

        def reconcile(subscribe: Any, meta: Any, mediainfo: Any) -> bool:
            calls("reconcile", subscribe.id, subscribe.total_episode, meta_view(meta), mediainfo.title)
            if subscribe.id in self.scenario.get("completion_conflicts", []):
                raise SubscriptionCompletionConflictError("失效")
            return False

        chain.obtain_images, chain.async_obtain_images = obtain_images, async_obtain_images
        chain.post_message, chain.async_post_message = post_message, async_post_message
        chain._SubscribeChain__queue_new_subscription_search = queue  # noqa: SLF001
        chain._SubscribeChain__async_queue_new_subscription_search = async_queue  # noqa: SLF001
        chain.reconcile_pending_downloads = lambda: calls("reconcile_pending")
        chain.reconcile_subscription_completion = reconcile

    def record(self, *call: Any) -> None:
        self.calls.append(list(call))

    def begin(self, scenario: dict[str, Any]) -> None:
        self.scenario = base._sorted(scenario)  # noqa: SLF001
        self.settings.RECOGNIZE_SOURCE = scenario.get("recognize_source", "themoviedb")
        base._reset(self.engine, scenario.get("seed", []))  # noqa: SLF001

    def finish(self, value: Any) -> tuple[Any, Any]:
        return base._mask(value, base._tables(self.engine))  # noqa: SLF001

    def close(self) -> None:
        self.engine.dispose()


def child_chain(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    from app.application.subscription.contract import build_subscribe_meta, subscribe_media_key  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType, NotificationChannel  # noqa: PLC0415

    chain = harness.chain

    def run_add(args: dict[str, Any]) -> Any:
        args = dict(args)
        options = args.pop("options", {})
        kinds = {"mtype": MediaType, "channel": NotificationChannel}
        for name, kind in kinds.items():
            if args.get(name):
                args[name] = kind(args[name])
        if args.get("media_source"):
            args["media_source"] = MediaSource(args["media_source"])
        return site.LOOP.run_until_complete(chain.async_add(**{"year": "", **args}, **options))

    def run_check(args: dict[str, Any]) -> Any:
        chain.check(progress_callback=lambda value=None, text=None, data=None: harness.record("progress", value, text, data),
                    reconcile_completion=args["reconcile"], mtype=args.get("mtype"))
        return None

    def target(args: dict[str, Any], key: str | None = None) -> Any:
        subscribe = chain.subscription_repository.get(args["id"])
        source = key or (f"{subscribe.media_source}:{subscribe.media_id}" if subscribe.media_id else "themoviedb:100")
        return subscribe, build_subscribe_meta(subscribe), harness.media_info(MEDIA[source])

    def run_precheck(args: dict[str, Any]) -> Any:
        subscribe, meta, media = target(args, args["media"])
        updated = chain._SubscribeChain__refresh_total_episode_before_completion(  # noqa: SLF001
            subscribe=subscribe, meta=meta, mediainfo=media, mediakey=subscribe_media_key(subscribe))
        return updated.to_dict()

    def run_missing(args: dict[str, Any]) -> Any:
        subscribe, meta, media = target(args)
        satisfied, found = chain.resolve_subscribe_missing(
            subscribe=subscribe, meta=meta, mediainfo=media, best_version_accept_downloaded=args.get("accept", False))
        return [satisfied, [[key, [[season, {
            "season": info.season, "episodes": sorted(info.episodes or []), "total_episode": info.total_episode,
            "start_episode": info.start_episode, "require_complete_coverage": bool(info.require_complete_coverage)}]
            for season, info in items.items()]] for key, items in found.items()]]

    operations = {"add": run_add, "check": run_check, "precheck": run_precheck, "missing": run_missing}
    scenarios = []
    for scenario in chain_scenarios():
        harness.begin(scenario)
        steps = []
        for raw in scenario["steps"]:
            step = base._sorted(raw)  # noqa: SLF001
            harness.calls = []
            try:
                result = operations[step["op"]](step["args"])
                result = list(result) if isinstance(result, tuple) else result
                outcome = {"result": json.loads(json.dumps(result, default=str))}
            except Exception as err:  # noqa: BLE001
                outcome = base._error(err)  # noqa: SLF001
            steps.append({**step, "outcome": outcome, "calls": harness.calls})
        steps, tables = harness.finish(steps)
        scenarios.append({**scenario, "steps": steps, "tables": tables})
    harness.close()
    return {"media": MEDIA, "by_title": BY_TITLE, "projections": PROJECTIONS, "policy": base.POLICY, "app_domain": APP_DOMAIN,
            "scenarios": scenarios}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import submaintenance  # noqa: PLC0415
    from app.api.endpoints import subscribe as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}

    class InlineRegistry:
        """后台任务按提交次序立即执行；失败只影响任务自身。"""

        def create_sync(self, func: Any, *args: Any, owner: str, **kwargs: Any) -> None:
            harness.record("background", owner)
            try:
                func(*args, **kwargs)
            except Exception as err:  # noqa: BLE001
                harness.record("background_error", type(err).__name__)

    endpoint.SubscribeChain = lambda: harness.chain
    endpoint.validate_api_credential_identity = lambda: None
    endpoint.resolve_background_task_registry = lambda registry: registry
    submaintenance.get_scheduler = lambda: SimpleNamespace(start=lambda job, **kwargs: harness.record("start", job, kwargs))
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user: principal, auth_deps.get_current_active_user_async: principal,
        endpoint.get_background_task_registry: InlineRegistry})
    client = TestClient(app, raise_server_exceptions=False)
    scenarios = []
    for scenario in api_scenarios():
        harness.begin(scenario)
        exchanges = []
        for raw in scenario["requests"]:
            request = base._sorted(raw)  # noqa: SLF001
            harness.calls = []
            headers = {}
            if "user" in request:
                headers["x-contract-user"] = request["user"]
            if "authorization" in request:
                headers["authorization"] = request["authorization"]
            kwargs: dict[str, Any] = {"headers": headers}
            if "raw" in request or "body" in request:
                content = request["raw"] if "raw" in request else json.dumps(request["body"], ensure_ascii=False)
                kwargs["content"] = content.encode()
                headers["content-type"] = "application/json"
            if "query" in request:
                kwargs["params"] = request["query"]
            response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
            exchanges.append({"request": request, "response": {
                "status": response.status_code, "json": response.json(),
                "headers": {h: response.headers[h] for h in ("www-authenticate",) if h in response.headers}}, "calls": harness.calls})
        exchanges, tables = harness.finish(exchanges)
        kept = {k: v for k, v in scenario.items() if k != "requests"}
        scenarios.append({**kept, "exchanges": exchanges, "tables": tables})
    harness.close()
    return {"media": MEDIA, "by_title": BY_TITLE, "projections": PROJECTIONS, "policy": base.POLICY, "app_domain": APP_DOMAIN,
            "principals": base.PRINCIPALS, "scenarios": scenarios}


CHILDREN = {"chain": child_chain, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t79")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    counts = []
    for mode, unit in (("chain", "steps"), ("api", "exchanges")):
        document = site._with_database(args.pg_url, args.pg_prefix, lambda url, env, mode=mode: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))
        total = sum(len(s[unit]) for s in document["scenarios"])
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "fixed_utc": base.FIXED_UTC,  # noqa: SLF001
                                            "scenarios": len(document["scenarios"]), unit: total, "normalization": {
                                                "hex": "随机标识按在场景结束时各表中首次出现的次序写成 <hex:n>，不在表里的写成 <hex>"}})
        transfer._write(output / f"{mode}.json", {"meta": meta, **document})  # noqa: SLF001
        counts.append(f"{mode} {total} 项")
    print(f"{'，'.join(counts)}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
