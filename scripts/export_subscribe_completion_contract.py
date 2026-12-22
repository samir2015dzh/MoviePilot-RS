#!/usr/bin/env python3
"""
从 Python 版导出订阅完成判定、下载治理与文件明细契约（工单 #80）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_completion_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_completion \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``completion.json``：在一次性 PostgreSQL 库上执行真实 ``SubscribeChain`` 的完成判定、现存媒体检查、待确认下载结算、
  进度刷新、入库同步、站点与规则组引用清理、候选提交与来源关键字。订阅仓储、写命令、完成命令与引用清理都是真实实现
  （事务作用域取自 ``app/startup/composition/subscription.py``）；识别、媒体库、下载链、事件与通知换成按场景返回并
  记录调用的替身。每步记录返回值或异常与调用，场景结束记录四张表全部列的 ``::text`` 原文。带 ``deviation`` 的场景
  是 Rust 有意不照搬的行为，文件里保留 Python 的结果作对照。
- ``files.json``：用 ``TestClient`` 调用 ``GET /subscribe/files/{subscribe_id}``：``x-contract-user`` 指定主体；TMDB 分集、
  识别、媒体库文件与媒体服务器按场景返回，下载历史与文件取真实仓储。

时钟、随机标识与边界替身的写法同 ``export_subscribe_create_contract.py``。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_completion_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


create = _load("export_subscribe_create_contract")
base, site, transfer = create.base, create.site, create.transfer
sub, rows, tmdb, seasons = create.sub, create.rows, create.tmdb, create.seasons
MOVIE, TV, ADMIN, USER = base.MOVIE, base.TV, base.ADMIN, base.USER

SHOW, FILM = "themoviedb:100", "themoviedb:200"
SHOW_KEY = "tmdb:100"  # 缺集字典的媒体键
MEDIA: dict[str, dict[str, Any]] = {
    SHOW: tmdb("100", "剧甲", TV, seasons=seasons(s0=3, s1=12, s2=8)),
    "themoviedb:100@g1": tmdb("100", "剧甲", TV, seasons=seasons(s1=6), episode_group="g1"),
    "themoviedb:110": tmdb("110", "剧丙", TV, seasons=seasons(s1=4)),
    FILM: tmdb("200", "电影甲", MOVIE),
    "themoviedb:201": tmdb("201", "电影乙", MOVIE, year=None, poster_path=None, backdrop_path=None, vote_average=None, overview=None),
    "douban:35": {**tmdb("35", "剧乙", TV, seasons=seasons(s1=3)), "media_source": "douban", "year": "2025"},
}
CONFIG_KEYS = ("RssSites", "UserFilterRuleGroups", "SearchFilterRuleGroups", "SubscribeFilterRuleGroups",
               "BestVersionFilterRuleGroups", "DefaultMovieSubscribeConfig", "DefaultTvSubscribeConfig")


# ---------------------------------------------------------------------------
# 样例：完成判定
# ---------------------------------------------------------------------------
def ctx(title: str, media: str | None = SHOW, pri: int = 80, **cols: Any) -> dict[str, Any]:
    """一个候选或已下载的资源：``selected`` 为实际选集，``full`` 为已确认覆盖完整目标，``kind`` 覆盖识别出的类型。"""
    return {"title": title, "media": media, "pri": pri, **cols}


def left(episodes: list[int], season: int = 1, total: int = 12, start: int = 1, key: str = SHOW_KEY, whole: bool = False) -> list[Any]:
    return [[key, [[season, {"season": season, "episodes": episodes, "total_episode": total, "start_episode": start,
                            "require_complete_coverage": whole}]]]]


def step(op: str, sid: int | None = None, **args: Any) -> dict[str, Any]:
    return {"op": op, "args": args if sid is None else {"id": sid, **args}}


def finish(sid: int, *downloads: dict[str, Any], lefts: Any = None, **args: Any) -> dict[str, Any]:
    return step("finish", sid, downloads=list(downloads), lefts=lefts, **args)


def record(key: str, sid: int | None, context: dict[str, Any] | None, media: str = SHOW, **cols: Any) -> dict[str, Any]:
    """下载器已确认的一条待确认记录及其上下文。"""
    data = {"pending_key": key, "target_key": f"电视剧:{media}", "submitted_at": "2026-12-10 10:00:00",
            "expires_at": "2026-12-10 18:00:00", "torrent_name": f"{key} 种子", "subscription_id": sid, **cols}
    return {"record": data, "context": context, "downloader": "qb", "download_hash": "a" * 40}


def deliver(title: str, media: str = SHOW) -> dict[str, Any]:
    return step("transfer", title=title, media=media)


def submit(sid: int, *contexts: dict[str, Any], no_exists: Any = None, **args: Any) -> dict[str, Any]:
    return step("submit", sid, contexts=list(contexts), no_exists=no_exists or [], **args)


def system(**values: Any) -> list[str]:
    """清空并写入系统配置。"""
    keys = ", ".join(f"'{key}'" for key in CONFIG_KEYS)
    items = [f"('{key}', '{json.dumps(value)}'::json)" for key, value in values.items()]
    return [f"DELETE FROM systemconfig WHERE key IN ({keys})"] + (
        [f"INSERT INTO systemconfig (key, value) VALUES {', '.join(items)}"] if items else [])


def numbers(*bounds: int) -> list[int]:
    return list(range(bounds[0], bounds[1] + 1))


FULL = "剧甲 S01 1080p WEB-DL"
BEST = {"best_version": 1}
WHOLE = {"best_version": 1, "best_version_full": 1}


def finish_scenarios() -> list[dict[str, Any]]:
    small = {"total_episode": 4, "lack_episode": 4}
    return [
        {"name": "finish_tv", "seed": rows(sub(1, "剧甲", "100", **small)), "steps": [
            finish(1, ctx("剧甲 S01E01-E02"), lefts=left([3, 4], total=4)),
            finish(1, ctx("剧甲 S01E03", pri=90), lefts=left([4], total=4)),
            finish(1, ctx("剧甲 S01E04"), lefts=[]),
        ]},
        {"name": "finish_tv_coverage", "seed": rows(sub(1, "剧甲", "100", **small), sub(2, "剧甲", "100", season=2, note=["1", "x", 2], **small)),
         "steps": [
             finish(1, ctx("剧甲 S01E01-E04", selected=[2]), lefts=left([1, 3, 4], total=4)),
             finish(1, ctx("剧甲 S01E09"), ctx("剧甲 S01"), ctx("剧甲 S01E03", FILM), lefts=left([1, 3, 4], total=4)),
             finish(1, ctx("剧甲 S01E03", pri=10), ctx("剧甲 S01E03", pri=70), ctx("剧甲 S01E02", pri=5), lefts=left([1, 4], total=4)),
             finish(2, ctx("剧甲 S02", full=True), lefts=[]),
         ]},
        {"name": "finish_tv_without_downloads", "seed": rows(sub(1, "剧甲", "100", **small), sub(2, "剧甲", "100", season=2, username=USER)),
         "steps": [finish(1, lefts=left([1, 2], total=4)), finish(1, lefts=left([1, 2], total=4)), finish(1, lefts=left([], total=4)),
                   finish(2, lefts=[]), finish(1, force=True)]},
        {"name": "finish_tv_scope", "seed": rows(
            sub(1, "特别季", "100", season=0, total_episode=3, lack_episode=3),
            sub(2, "开始集", "100", total_episode=12, start_episode=10, lack_episode=3),
            sub(3, "手动总集数", "100", season=2, total_episode=20, manual_total_episode=1, lack_episode=20, note=numbers(1, 8)),
            sub(4, "无季", "100", season=None, total_episode=2, lack_episode=2, username=USER)),
         "steps": [
             finish(1, ctx("剧甲 S00E01-E03"), lefts=[]),
             finish(2, ctx("剧甲 S01E08-E11"), lefts=left([12], start=10)), finish(2, ctx("剧甲 S01E12"), lefts=[]),
             finish(3, ctx("剧甲 S02E09"), lefts=left(numbers(10, 20), season=2, total=20)), finish(4, ctx("剧甲 S01E01-E02"), lefts=[]),
         ]},
        {"name": "finish_tv_state", "seed": rows(sub(1, "待定", "100", state="P", **small), sub(2, "暂停", "100", season=2, state="S", **small),
                                                sub(3, "新建", "100", season=0, state="N", **small)),
         "steps": [finish(1, ctx("剧甲 S01E01-E04"), lefts=[]), finish(2, ctx("剧甲 S02E01-E04"), lefts=[]),
                   finish(3, ctx("剧甲 S00E01-E04"), lefts=[])]},
        {"name": "finish_vetoed", "veto": {"cancel": True, "source": "策略", "reason": "再等等"}, "seed": rows(
            sub(1, "剧甲", "100", **small), sub(2, "电影甲", "200", MOVIE)),
         "steps": [finish(1, ctx("剧甲 S01E01-E04"), lefts=[]), finish(2, ctx("电影甲", FILM)), finish(2, force=True)]},
        {"name": "finish_not_vetoed", "veto": {"cancel": False, "source": "策略"}, "seed": rows(sub(2, "电影甲", "200", MOVIE)),
         "steps": [finish(2, force=True)]},
        {"name": "finish_movie", "seed": rows(sub(1, "电影甲", "200", MOVIE), sub(2, "电影乙", "201", MOVIE, username=None, note=[1]),
                                             sub(3, "电影甲", "200", MOVIE, username=USER)),
         "steps": [finish(1), finish(1, ctx("电影甲", FILM, pri=60), ctx("电影甲", FILM, pri=70)), finish(2, ctx("电影乙", SHOW)), finish(3, force=True)]},
        {"name": "finish_movie_best_version", "seed": rows(sub(1, "电影甲", "200", MOVIE, **BEST), sub(2, "电影乙", "201", MOVIE, current_priority=100, **BEST)),
         "steps": [finish(1), finish(1, ctx("电影甲", FILM, pri=60)), finish(1, force=True), finish(1, ctx("电影甲", FILM, pri=100)), finish(2)]},
        {"name": "finish_best_version", "seed": rows(sub(1, "剧甲", "100", **small, **BEST), sub(2, "剧甲", "100", season=2, episode_priority={"1": 100, "2": 100}, **{
            **BEST, "total_episode": 3, "lack_episode": 1})), "steps": [
             finish(1, ctx("剧甲 S01E01-E02", pri=100), lefts=[]), finish(1, ctx("剧甲 S01E03-E04", pri=80), lefts=[]), finish(1, force=True),
             finish(1, ctx("剧甲 S01E03", pri=100), lefts=left([4], total=4)), finish(1, ctx("剧甲 S01E04", pri=100), lefts=left([4], total=4)),
             finish(2, ctx("剧甲 S02E03", pri=100)),
         ]},
        {"name": "finish_best_version_full", "seed": rows(sub(1, "剧甲", "100", **small, **WHOLE), sub(2, "剧甲", "100", season=2, current_priority=50, **small, **WHOLE)),
         "steps": [
             finish(1, ctx("剧甲 S01", pri=80, full=True), lefts=[]), finish(1, ctx("剧甲 S01E01-E04", pri=100), lefts=[]),
             finish(1, ctx("剧甲 S01", pri=70, full=True), lefts=[]), finish(1, ctx("剧甲 S01", pri=100, full=True), lefts=[]),
             finish(2, ctx("剧甲 S02", pri=50, full=True), lefts=[]),
         ]},
        {"name": "finish_category", "seed": rows(sub(1, "电影丁", "210", MOVIE, media_category_id="movie.cn", media_category="旧/路径"),
                                                sub(2, "电影甲", "200", MOVIE, media_category_id="movie.cn", media_category="旧/路径")),
         "media": {"themoviedb:210": tmdb("210", "电影丁", MOVIE, library_category="华语电影")},
         "steps": [finish(1, force=True), finish(2, force=True)]},
        {"name": "finish_publish_failure", "publish": "fail", "seed": rows(sub(1, "电影甲", "200", MOVIE)), "steps": [finish(1, force=True)]},
        {"name": "finish_other_media_lefts", "deviation": "缺集结果里只有其他媒体时，Python 当作没有缺集而完成；Rust 视为未知", "seed": rows(
            sub(1, "剧甲", "100", **small)), "steps": [finish(1, ctx("剧甲 S01E01"), lefts=left([2], key="tmdb:110"))]},
        {"name": "finish_unknown_lefts", "deviation": "没有给出剩余缺集时，Python 当作没有缺集而完成；Rust 视为未知", "seed": rows(
            sub(1, "剧甲", "100", **small)), "steps": [finish(1, ctx("剧甲 S01E01"))]},
    ]


def existing_scenarios() -> list[dict[str, Any]]:
    return [
        {"name": "existing_tv", "library": {SHOW: {"1": [1, 2, 3], "2": numbers(1, 8), "0": [1]}}, "seed": rows(
            sub(1, "部分入库", "100"), sub(2, "全部入库", "100", season=2, total_episode=8), sub(3, "特别季", "100", season=0, total_episode=3),
            sub(4, "已记录", "100", username=USER, note=numbers(4, 12)), sub(5, "未入库", "110", total_episode=4)),
         "steps": [step("existing", i) for i in (1, 1, 2, 3, 4, 5)]},
        {"name": "existing_total_changed", "library": {SHOW: {"1": numbers(1, 10), "2": numbers(1, 6)}}, "seed": rows(
            sub(1, "总集数增加", "100", total_episode=10, lack_episode=1), sub(2, "手动总集数", "100", username=USER, total_episode=10, manual_total_episode=1),
            sub(3, "手动总集数更大", "100", season=2, total_episode=20, manual_total_episode=1),
            sub(4, "总集数未知", "100", season=2, username=USER, total_episode=0, lack_episode=0)),
         "steps": [step("existing", i) for i in (1, 2, 3, 4)]},
        {"name": "existing_total_event", "override": {"updated": True, "total_episode": 24}, "library": {SHOW: {"1": numbers(1, 12)}}, "seed": rows(
            sub(1, "剧甲", "100", lack_episode=0)), "steps": [step("existing", 1), step("reconcile", 1)]},
        {"name": "existing_start_episode", "library": {SHOW: {"1": numbers(5, 12)}}, "seed": rows(
            sub(1, "开始集", "100", start_episode=5), sub(2, "更早", "100", username=USER, start_episode=4)),
         "steps": [step("existing", 1), step("existing", 2)]},
        {"name": "existing_movie", "library": {FILM: {}}, "seed": rows(
            sub(1, "已入库", "200", MOVIE), sub(2, "未入库", "201", MOVIE), sub(3, "已下载", "201", MOVIE, username=USER, note=[1])),
         "steps": [step("existing", i) for i in (1, 2, 3)]},
        {"name": "existing_best_version", "library": {SHOW: {"1": numbers(1, 12)}, FILM: {}}, "seed": rows(
            sub(1, "洗版中", "100", episode_priority={"1": 100, "2": 80}, **BEST),
            sub(2, "已洗完", "100", season=2, total_episode=8, episode_priority={str(i): 100 for i in numbers(1, 8)}, **BEST),
            sub(3, "全集洗版", "100", username=USER, current_priority=90, **WHOLE),
            sub(4, "电影洗版", "200", MOVIE, current_priority=90, **BEST), sub(5, "电影洗完", "200", MOVIE, username=USER, current_priority=100, **BEST)),
         "steps": [step("existing", i) for i in (1, 2, 3, 4, 5)]},
        {"name": "existing_library_failure", "library": {SHOW: "fail", FILM: "fail"}, "seed": rows(
            sub(1, "剧甲", "100", note=numbers(1, 11), lack_episode=1), sub(2, "电影甲", "200", MOVIE)),
         "steps": [step("existing", 1), step("existing", 2), step("reconcile", 1), step("reconcile", 2)]},
        {"name": "existing_state", "library": {SHOW: {"1": numbers(1, 12)}}, "seed": rows(sub(1, "待定", "100", state="P"), sub(2, "暂停", "100", username=USER, state="S")),
         "steps": [step("existing", 1), step("reconcile", 2)]},
        {"name": "existing_vetoed", "veto": {"cancel": True}, "library": {FILM: {}}, "seed": rows(sub(1, "电影甲", "200", MOVIE)),
         "steps": [step("existing", 1), step("reconcile", 1)]},
        {"name": "reconcile", "library": {SHOW: {"1": [1], "2": numbers(1, 8)}}, "seed": rows(
            sub(1, "未完成", "100"), sub(2, "已完成", "100", season=2, total_episode=8), sub(3, "无身份", "100", media_source=None, media_id=None)),
         "steps": [step("reconcile", 1), step("reconcile", 2)]},
        {"name": "progress", "library": {SHOW: {"1": [1, 2, 3], "2": numbers(1, 8)}}, "seed": rows(
            sub(1, "剧甲", "100"), sub(2, "识别不到", "999"), sub(3, "电影甲", "200", MOVIE),
            sub(4, "洗版", "100", season=2, total_episode=8, lack_episode=8, episode_priority={"1": 100, "2": 60}, **BEST),
            sub(5, "已齐", "100", season=2, username=USER, total_episode=8)),
         "steps": [step("progress", i, scene="update") for i in (1, 1, 2, 3, 4, 5)]},
        {"name": "progress_library_failure", "library": {SHOW: "fail"}, "seed": rows(sub(1, "剧甲", "100", lack_episode=5)),
         "steps": [step("progress", 1, scene="update")]},
    ]


def pending_scenarios() -> list[dict[str, Any]]:
    episode = {"media_type": TV, "season": 1}
    return [
        {"name": "pending", "seed": rows(
            sub(1, "剧甲", "100"), sub(2, "剧甲", "100", season=2, total_episode=8, lack_episode=8), sub(3, "剧丙", "110", total_episode=4, lack_episode=4),
            sub(4, "电影甲", "200", MOVIE), sub(5, "换了目标", "110", username=USER, total_episode=4)),
         "confirmed": [
             record("p1", 1, ctx("剧甲 S01E01-E03"), episodes=[1, 2, 3], **episode), record("p2", 2, ctx("剧甲 S02", full=True), media_type=TV, season=2),
             record("p3", 3, ctx("剧丙 S01-S02", "themoviedb:110", full=True), media_type=TV, payload={"seasons": [1, 2]}),
             record("p4", 4, ctx("电影甲", FILM, pri=70, kind=MOVIE), FILM, media_type=MOVIE), record("p5", 5, ctx("剧甲 S01E01"), episodes=[1], **episode),
             record("p6", None, ctx("剧甲 S01E05"), episodes=[5], **episode), record("p7", 99, ctx("剧甲 S01E05"), episodes=[5], **episode),
             record("p8", 1, None, episodes=[6], **episode), record("p9", 1, ctx("剧甲 S01E07", None), episodes=[7], **episode),
         ], "steps": [step("reconcile_pending"), step("reconcile_pending", target_keys=["电视剧:x"], subscription_id=3)]},
        {"name": "pending_partial", "library": {SHOW: {"1": numbers(1, 10)}}, "seed": rows(sub(1, "剧甲", "100", lack_episode=2)),
         "confirmed": [record("p1", 1, ctx("剧甲 S01E11"), episodes=[11], **episode)], "steps": [step("settle"), step("settle")]},
        {"name": "pending_completes", "library": {SHOW: {"1": numbers(1, 10)}}, "seed": rows(sub(1, "剧甲", "100", lack_episode=2)),
         "confirmed": [record("p1", 1, ctx("剧甲 S01E11-E12"), episodes=[11, 12], **episode), record("p2", 1, ctx("剧甲 S01E12"), episodes=[12], **episode)],
         "steps": [step("settle")]},
        {"name": "pending_total_grew", "seed": rows(sub(1, "剧甲", "100", total_episode=2, lack_episode=2, start_episode=1)),
         "confirmed": [record("p1", 1, ctx("剧甲 S01", full=True), episodes=[1, 2], **episode)], "steps": [step("settle")]},
        {"name": "pending_best_version", "seed": rows(
            sub(1, "电影甲", "200", MOVIE, current_priority=80, **BEST), sub(2, "电影乙", "201", MOVIE, **BEST),
            sub(3, "剧甲", "100", total_episode=2, manual_total_episode=1, lack_episode=2, episode_priority={"1": 100}, **BEST)),
         "confirmed": [record("p1", 1, ctx("电影甲", FILM, pri=80, kind=MOVIE), FILM, media_type=MOVIE), record("p2", 1, ctx("电影甲", FILM, pri=90, kind=MOVIE), FILM, media_type=MOVIE),
                       record("p3", 2, ctx("电影乙", "themoviedb:201", pri=100, kind=MOVIE), "themoviedb:201", media_type=MOVIE),
                       record("p4", 3, ctx("剧甲 S01E02", pri=100), episodes=[2], **episode)], "steps": [step("settle")]},
        {"name": "pending_no_identity", "seed": rows(sub(1, "电影甲", "200", MOVIE, media_source=None, media_id=None),
                                                    sub(2, "电影乙", "201", MOVIE, media_source=None, media_id=None)),
         "confirmed": [record("p1", 1, ctx("电影甲", FILM, kind=MOVIE), FILM, media_type=MOVIE), record("p2", 2, ctx("电影甲", FILM, kind=MOVIE), FILM, media_type=MOVIE)],
         "steps": [step("settle")]},
        {"name": "pending_library_failure", "deviation": "核对时媒体库查询失败，Python 把未知当作没有缺集而完成；Rust 只记录下载", "library": {SHOW: "fail"},
         "seed": rows(sub(1, "剧甲", "100")), "confirmed": [record("p1", 1, ctx("剧甲 S01E01"), episodes=[1], **episode)], "steps": [step("settle")]},
        {"name": "pending_other_season", "deviation": "确认任务属于其他季时，Python 仍把集号记进本季；Rust 不结算", "seed": rows(
            sub(1, "剧甲", "100", season=2, total_episode=8, lack_episode=8)),
         "confirmed": [record("p1", 1, ctx("剧甲 S01E01"), episodes=[1], **episode)], "steps": [step("settle")]},
    ]


def library_scenarios() -> list[dict[str, Any]]:
    extra = "后会友期.花絮.S01E05.Extra.2026.1080p-ADWeb.mkv"
    return [
        {"name": "transfer_tv", "seed": rows(sub(1, "剧甲", "100", note=[1]), sub(2, "剧甲", "100", season=2, total_episode=8, lack_episode=0)),
         "steps": [deliver(title) for title in ("剧甲 S01E02", "剧甲 S01E02", "剧甲 S01E01-E04", "剧甲 S01E13", "剧甲 S02E01-E02", "剧甲 S03E01", "剧甲 S01")]},
        {"name": "transfer_scope", "seed": rows(
            sub(1, "开始集", "100", start_episode=5, lack_episode=8), sub(2, "总集数未知", "100", season=2, total_episode=0, lack_episode=3),
            sub(3, "缺集偏小", "110", total_episode=4, lack_episode=1), sub(4, "特别季", "100", season=0, total_episode=3, lack_episode=3)),
         "steps": [deliver("剧甲 S01E04-E06"), deliver("剧甲 S02E01"), deliver("剧丙 S01E01-E03", "themoviedb:110"), deliver("剧甲 S00E02"),
                   deliver("剧甲 S01E07", "douban:35")]},
        {"name": "transfer_best_version", "seed": rows(sub(1, "剧甲", "100", episode_priority={"1": 80, "2": 0, "x": 9, "3": "a"}, note=["4", "y"], **BEST)),
         "steps": [deliver("剧甲 S01E01-E05")]},
        {"name": "transfer_no_season", "seed": rows(sub(1, "剧甲", "100", season=None, total_episode=5, lack_episode=5)),
         "steps": [deliver("剧甲 S01E01"), deliver("剧甲 S02E02"), deliver("剧甲 E03")]},
        {"name": "transfer_movie", "seed": rows(sub(1, "电影甲", "200", MOVIE), sub(2, "电影乙", "201", MOVIE, note=[1])),
         "steps": [deliver("电影甲 2024", FILM), deliver("电影甲 2024", FILM), deliver("电影乙", "themoviedb:201")]},
        {"name": "transfer_variant", "seed": rows(sub(1, "剧甲", "100"), sub(2, "剧丙", "110", include="花絮|Extra"), sub(3, "剧乙", "35", media_source="douban", include="(extra")),
         "steps": [deliver(extra), deliver(extra, "themoviedb:110"), deliver(extra, "douban:35"), deliver("剧甲 S01E05 1080p")]},
        {"name": "transfer_unknown_season", "deviation": "交付没有季号且没有第 1 季订阅时，Python 记进任意一季；Rust 按第 1 季处理，不写入其他季", "seed": rows(
            sub(1, "剧甲", "100", season=2, total_episode=8, lack_episode=8)), "steps": [deliver("剧甲 E03")]},
    ]


def reference_scenarios() -> list[dict[str, Any]]:
    subscribes = rows(sub(1, "甲", "100", sites=[1, 2, "2"], filter_groups=["规则一", "规则二", "规则一"]), sub(2, "乙", "200", MOVIE, sites=[2], filter_groups=[]),
                      sub(3, "丙", "201", MOVIE, sites=None, filter_groups=None), sub(4, "丁", "110", sites=[3], filter_groups=["规则三"]))
    groups = [{"name": "规则一", "rule_string": "a"}, {"name": "规则三", "rule_string": "b", "media_type": TV}]
    configs = {"SearchFilterRuleGroups": ["规则二", "规则一"], "SubscribeFilterRuleGroups": ["规则一"], "BestVersionFilterRuleGroups": "规则一",
               "DefaultMovieSubscribeConfig": {"quality": "x", "filter_groups": ["规则二"]}, "DefaultTvSubscribeConfig": {"sites": [1]}}
    return [
        {"name": "remove_site", "seed": subscribes + system(RssSites=[1, 2, 3, "2"]), "steps": [
            step("remove_site", site_id=value) for value in (2, 9, "2", None, 0)]},
        {"name": "remove_site_all", "seed": subscribes + system(RssSites=[1, 2]), "steps": [step("remove_site", site_id="*"), step("remove_site", site_id="*")]},
        {"name": "remove_site_without_config", "seed": subscribes + system(), "steps": [step("remove_site", site_id=1), step("remove_site", site_id="*")]},
        {"name": "rule_groups", "seed": subscribes + system(UserFilterRuleGroups=groups, **configs), "steps": [
            step("rule_groups", value=groups), step("rule_groups", value=groups), step("rule_groups", value=groups[:1]), step("rule_groups", value=None)]},
        {"name": "rule_groups_removed", "seed": subscribes + system(**configs), "steps": [step("rule_groups", value=[]), step("rule_groups", value=None)]},
        {"name": "rule_groups_other_key", "seed": subscribes + system(UserFilterRuleGroups=groups, **configs), "steps": [
            step("rule_groups", value=[], key="RssSites")]},
    ]


def submit_scenarios() -> list[dict[str, Any]]:
    one = {"take": [0], "selected": {"0": [2, 3]}, "lefts": left([2, 3])}
    details = {"save_path": "/media/tv", "downloader": "qb", "custom_words": "甲 => 乙", "episode_group": "g1"}
    return [
        {"name": "submit", "library": {SHOW: {"1": [1]}}, "seed": rows(sub(1, "剧甲", "100", total_episode=6, year="2024", **details), sub(2, "电影甲", "200", MOVIE)),
         "batches": [one, {"take": [1]}, {"error": True}], "steps": [
             submit(1, ctx("剧甲 S01E02-E03"), ctx("剧甲 S01E04")), submit(2, ctx("电影甲 1080p", FILM), ctx("电影甲 2160p", FILM)),
             submit(2, ctx("电影甲 1080p", FILM)), submit(2)]},
        {"name": "submit_abandoned", "seed": rows(sub(1, "暂停", "200", MOVIE, state="S"), sub(2, "已改", "201", MOVIE, keyword="新词", sites=[1])),
         "batches": [{"take": [0]}], "steps": [
             submit(1, ctx("电影甲", FILM)), submit(1, ctx("电影甲", FILM), allow_paused=True), submit(2, ctx("电影乙", "themoviedb:201"), prepared={"id": 9}),
             submit(2, ctx("电影乙", "themoviedb:201"), prepared={"keyword": "旧词"}), submit(2, ctx("电影乙", "themoviedb:201"), prepared={"sites": [2]}),
             submit(2, ctx("电影乙", "themoviedb:201"), prepared={"media_id": "200"}), submit(2, ctx("电影乙", None))]},
        {"name": "submit_satisfied", "library": {SHOW: {"1": numbers(1, 12)}}, "seed": rows(sub(1, "剧甲", "100")), "steps": [submit(1, ctx("剧甲 S01E12"))]},
        {"name": "submit_total_changed", "deviation": "总集数修正后，Python 仍以修正前的订阅记录本次提交的来源；Rust 用修正后的", "library": {SHOW: {"1": numbers(1, 10)}}, "seed": rows(sub(1, "剧甲", "100", total_episode=10)),
         "batches": [{"take": [0], "lefts": left([12])}], "steps": [submit(1, ctx("剧甲 S01E11"))]},
        {"name": "submit_library_failure", "library": {SHOW: "fail"}, "seed": rows(sub(1, "剧甲", "100")), "steps": [submit(1, ctx("剧甲 S01E12"))]},
        {"name": "submit_first_full_pack", "seed": rows(sub(1, "剧甲", "100")),
         "batches": [{"take": [0], "full": [0], "lefts": []}, {"take": []}, {"take": [0], "lefts": left([2])}],
         "steps": [submit(1, ctx("剧甲 S01E01"), ctx(FULL)), submit(1, ctx("剧甲 S01E01"), ctx(FULL))]},
        {"name": "submit_full_pack_pending", "seed": rows(sub(1, "剧甲", "100")), "batches": [{"take": []}],
         "listed": [{"season": 1, "media_type": TV}], "steps": [submit(1, ctx("剧甲 S01E01"), ctx(FULL))]},
        {"name": "submit_full_pack_other_pending", "seed": rows(sub(1, "剧甲", "100")), "batches": [{"take": []}, {"take": []}],
         "listed": [{"season": 2, "media_type": TV}], "steps": [submit(1, ctx("剧甲 S01E01"), ctx(FULL))]},
        {"name": "submit_best_version", "seed": rows(sub(1, "剧甲", "100", total_episode=4, manual_total_episode=1, note=[1, 2], current_priority=0,
                                                        episode_priority={"1": 100, "2": 80}, **BEST)),
         "batches": [{"take": [0], "selected": {"0": [2]}, "lefts": []}, {"take": []}, {"take": [0]}], "steps": [
             submit(1, ctx("剧甲 S01E02", pri=90), ctx("剧甲 S01E01", pri=100), ctx("剧甲 S01E02", pri=80), ctx("剧甲 S01E03", pri=10)),
             submit(1, ctx(FULL, pri=90), ctx("剧甲 S01E04", pri=20)), submit(1, ctx(FULL, pri=100)), submit(1, ctx("剧甲 S01E01", pri=100))]},
        {"name": "submit_best_version_full", "seed": rows(sub(1, "剧甲", "100", current_priority=80, **WHOLE)),
         "batches": [{"take": [0], "full": [0], "lefts": []}], "steps": [
             submit(1, ctx("剧甲 S01E01", pri=100), ctx(FULL, pri=80)), submit(1, ctx("剧甲 S01E01", pri=100), ctx(FULL, pri=90))]},
        {"name": "submit_best_version_movie", "seed": rows(sub(1, "电影甲", "200", MOVIE, current_priority=80, **BEST), sub(2, "电影乙", "201", MOVIE, **BEST)),
         "batches": [{"take": [0]}, {"take": [0]}], "steps": [
             submit(1, ctx("电影甲 1080p", FILM, pri=80), ctx("电影甲 2160p", FILM, pri=90)), submit(1, ctx("电影甲 1080p", FILM, pri=80)),
             submit(2, ctx("电影乙", "themoviedb:201", pri=1))]},
        {"name": "submit_targets", "library": {SHOW: {"1": [1]}}, "seed": rows(sub(1, "剧甲", "100", total_episode=4, manual_total_episode=1),
                                                                             sub(2, "剧甲", "100", season=2, total_episode=3, manual_total_episode=1),
                                                                             sub(3, "电影甲", "200", MOVIE)),
         "batches": [{"take": []}] * 7, "steps": [
             submit(1, ctx("剧甲 S01E02"), targets=["1:2", "1:3"]), submit(1, ctx("剧甲 S01E02"), targets=["1:2", "1:3", "1:4"]),
             submit(2, ctx("剧甲 S02E02"), targets=["2:2"]), submit(2, ctx("剧甲 S02E02"), targets=["2:season"]), submit(2, ctx("剧甲 S02E02"), targets=["2:1", "2:2", "2:3"]),
             submit(3, ctx("电影甲", FILM), targets=["movie"]), submit(1, ctx("剧甲 S01E02"), targets=[])]},
        {"name": "keywords", "seed": rows(sub(1, "剧\"甲\"", "100", episode_group="g1"), sub(2, "电影", "200", MOVIE, year=None, media_source=None, media_id=None)), "steps": [
            step("keyword", 1), step("keyword", 2), *(step("parse_keyword", text=text) for text in (
                "Subscribe|{\"id\": 1, \"name\": \"甲|乙\"}", "Subscribe|[1]", "Subscribe|{", "Subscribe|", "Subscribe", "", "Other|{\"id\": 1}")),
            *(step("states", state=state) for state in ("R", "P", "N", "S", "R,P", ""))]},
        {"name": "words", "seed": rows(
            sub(1, "剧甲", "100", custom_words="甲 => 乙\n第 <> 话 >> EP+1"), sub(2, "剧甲", "100", season=2, custom_words="第二季"),
            sub(3, "电影甲", "200", MOVIE, custom_words=""), sub(4, "剧甲", "100", season=3, episode_group="g1", custom_words="剧集组")), "steps": [
            *(step("words", note={"source": "Subscribe|" + json.dumps(source, ensure_ascii=False)}) for source in (
                {"type": TV, "media_source": "themoviedb", "media_id": "100", "season": 1}, {"type": TV, "media_source": "themoviedb", "media_id": 100, "season": 2},
                {"type": TV, "media_source": "themoviedb", "media_id": "100", "season": 4}, {"type": TV, "tmdbid": 100, "season": 1}, {"type": TV, "tmdbid": 0, "season": 1},
                {"type": MOVIE, "tmdbid": 100}, {"type": MOVIE, "media_source": "themoviedb", "media_id": "200"}, {"tmdbid": 100, "season": 1}, {},
                {"type": TV, "media_source": "themoviedb", "media_id": "100", "season": 3, "episode_group": "g1"},
                {"type": TV, "media_source": "themoviedb", "media_id": "100", "season": 3, "episode_group": "g2"})),
            *(step("words", note=note) for note in (None, {}, {"source": None}, {"source": ""}, {"source": "Manual"}, {"source": "Subscribe|{"}, [1])),
            step("words", words="快照 => 优先\n第二行", note={"source": "Subscribe|" + json.dumps({"type": TV, "tmdbid": 100, "season": 1})})]},
    ]


def completion_scenarios() -> list[dict[str, Any]]:
    return [*finish_scenarios(), *existing_scenarios(), *pending_scenarios(), *library_scenarios(), *reference_scenarios(), *submit_scenarios()]


# ---------------------------------------------------------------------------
# 样例：文件明细
# ---------------------------------------------------------------------------
def get(sid: Any, user: str = ADMIN) -> dict[str, Any]:
    return {"method": "GET", "path": f"/subscribe/files/{sid}", "user": user}


def history(*downloads: tuple[int, str, str, str | None], files: list[tuple[str, str, int]]) -> list[str]:
    """下载历史与文件；文件路径的目录为 ``/downloads``。"""
    records = [{"id": i, "path": "/downloads", "type": TV, "title": "剧甲", "media_source": source, "media_id": mid, "download_hash": hash_,
                "torrent_name": f"种子{i}", "torrent_site": "站点甲", "username": USER, "date": f"2026-12-0{i} 10:00:00"} for i, source, mid, hash_ in downloads]
    items = [{"id": i, "downloader": "qb", "download_hash": hash_, "fullpath": f"/downloads/{path}", "savepath": "/downloads", "filepath": path,
              "torrentname": "种子", "state": state} for i, (hash_, path, state) in enumerate(files, 1)]
    return ["TRUNCATE downloadhistory, downloadfiles RESTART IDENTITY", *site._rows_sql("downloadhistory", records),  # noqa: SLF001
            *site._rows_sql("downloadfiles", items)]  # noqa: SLF001


def files_scenarios() -> list[dict[str, Any]]:
    clear = history(files=[])
    listed = [{"episode_number": i, "name": f"第{i}话", "overview": f"简介{i}", "still_path": f"/still{i}.jpg"} for i in (1, 2, 3)]
    listed += [{"episode_number": 4}, {"episode_number": None, "name": "无号"}]
    small = {"total_episode": 3, "lack_episode": 3}
    return [
        {"name": "permission", "seed": clear + rows(sub(1, "管理员的", "200", MOVIE), sub(2, "普通用户的", "200", MOVIE, username=USER), sub(3, "没有归属", "200", MOVIE, username=None)),
         "requests": [get(sid, user) for user in (ADMIN, USER, "other") for sid in (1, 2, 3, 9, 0)] + [get("x"), get("1.5", USER)]},
        {"name": "invalid", "seed": clear + rows(sub(1, "", "100"), sub(2, "坏类型", "100", "音乐"), sub(3, "  ", "200", MOVIE), sub(4, "无类型", "100", type=None)),
         "requests": [get(sid) for sid in (1, 2, 3, 4)]},
        {"name": "episodes", "episodes": {"100:1:None": listed, "100:1:g1": listed[:1]}, "seed": clear + rows(
            sub(1, "剧甲", "100"), sub(2, "剧甲", "100", episode_group="g1", total_episode=6), sub(3, "剧甲", "100", season=2, **small),
            sub(4, "剧甲", "100", season=None, username=USER), sub(5, "剧乙", "35", media_source="douban", start_episode=2, **small),
            sub(6, "没有身份", "100", media_source=None, media_id=None, start_episode=5, **small), sub(7, "总集数未知", "110", total_episode=None, lack_episode=0)),
         "requests": [get(sid) for sid in range(1, 8)]},
        {"name": "downloads", "seed": rows(sub(1, "剧甲", "100", **small), sub(2, "电影甲", "200", MOVIE), sub(3, "剧甲", "100", season=2, **small)) + history(
            (1, "themoviedb", "100", "h1"), (2, "themoviedb", "100", "h2"), (3, "themoviedb", "200", "h3"), (4, "themoviedb", "100", None),
            files=[("h1", "剧甲.S01E01.mkv", 1), ("h1", "剧甲.S01E02.mkv", 0), ("h1", "剧甲.S01E09.mkv", 1), ("h1", "剧甲.S01.nfo", 1), ("h2", "剧甲.S02E01.mkv", 1),
                   ("h2", "剧甲/E03.mkv", 1), ("h3", "电影甲.mkv", 1), ("h3", "", 1)]),
         "requests": [get(sid) for sid in (1, 2, 3)]},
        {"name": "library", "files": {SHOW: [["local", "/媒体/剧甲/Season 1/剧甲 - S01E01.mkv"], ["alist", "/网盘/剧甲/剧甲.S01E02.mkv"], ["local", ""], ["local", "/媒体/剧甲/Season 2/剧甲 - S02E01.mkv"]],
                                     FILM: [["local", "/媒体/电影甲.mkv"]]},
         "seed": clear + rows(sub(1, "剧甲", "100", **small), sub(2, "电影甲", "200", MOVIE), sub(3, "剧丙", "110", **small)), "requests": [get(sid) for sid in (1, 2, 3)]},
        {"name": "servers", "servers": {
            "emby1": {SHOW: {"server": "emby1", "server_type": "emby", "itemid": "s1", "seasons": {"1": [1, 2, 9], "2": [1]}, "ids": {"1": "e1"}}, FILM: {
                "server": "emby1", "server_type": "emby", "itemid": "m1", "seasons": {}}},
            "plex": {SHOW: {"server": None, "server_type": "plex", "itemid": None, "seasons": {"1": [2]}}, FILM: {"server": "plex", "server_type": None, "itemid": 7, "seasons": {}}},
            "空": {SHOW: {"server": None, "server_type": None, "itemid": "x", "seasons": {"1": [1]}}},
            "别名": {SHOW: {"server": "emby1", "server_type": "emby", "itemid": "s2", "seasons": {"1": [1, 3]}, "ids": {"3": "e3"}}}},
         "files": {SHOW: [["local", "/媒体/剧甲.S01E01.mkv"]]},
         "seed": clear + rows(sub(1, "剧甲", "100", **small), sub(2, "电影甲", "200", MOVIE), sub(3, "剧甲", "100", season=None, username=USER, **small)),
         "requests": [get(sid) for sid in (1, 2, 3)]},
        {"name": "fallback", "media": {SHOW: None, "douban:35": None, "bangumi:9": None}, "files": {SHOW: [["local", "/x/剧甲.S01E01.mkv"]], "douban:35": [["local", "/x/剧乙.S01E02.mkv"]]},
         "seed": clear + rows(sub(1, "剧甲", "100", **small), sub(2, "剧乙", "35", media_source="douban", **small), sub(3, "动画", "9", media_source="bangumi", **small),
                              sub(4, "没有身份", "100", media_source=None, media_id=None, **small)), "requests": [get(sid) for sid in (1, 2, 3, 4)]},
    ]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
class Harness(create.Harness):
    """在新增订阅的替身之上接回真实的完成判定、结算与引用清理，并替换下载链。"""

    def __init__(self, python_repo: str, db_url: str) -> None:  # noqa: C901, PLR0915
        super().__init__(python_repo, db_url)
        from types import SimpleNamespace  # noqa: PLC0415

        import app.application.subscription.write as write_module  # noqa: PLC0415
        import app.chain.subscribe.completion as completion_module  # noqa: PLC0415
        import app.chain.subscribe.library as library_module  # noqa: PLC0415
        import app.chain.subscribe.policy as policy_module  # noqa: PLC0415
        import app.chain.subscribe.query as query_module  # noqa: PLC0415
        import app.chain.subscribe.refresh as refresh_module  # noqa: PLC0415
        import app.startup.composition.subscription as composition  # noqa: PLC0415
        from app.application.download.pending import (  # noqa: PLC0415
            ConfirmedPendingDownload, DownloadPendingSnapshot, PendingReconciliationResult)
        from app.chain.download.pending import _build_pending_target_key as build_pending_target_key  # noqa: PLC0415
        from app.domain.context import Context, TorrentInfo  # noqa: PLC0415
        from app.domain.metainfo import MetaInfo  # noqa: PLC0415
        from app.schemas.mediaserver import NotExistMediaInfo  # noqa: PLC0415
        from app.schemas.types import MediaType  # noqa: PLC0415

        create.MEDIA.clear()
        create.MEDIA.update(MEDIA)
        completion_module.datetime = library_module.datetime = write_module.datetime
        self.modules = SimpleNamespace(query=query_module, refresh=refresh_module)
        self.batches: list[Any] = []
        calls, chain, outer = self.record, self.chain, self
        del chain.reconcile_pending_downloads, chain.reconcile_subscription_completion

        def media(key: str | None) -> Any:
            table = {**MEDIA, **outer.scenario.get("media", {})}
            return None if key is None else outer.media_info(table[key])

        def context(spec: dict[str, Any]) -> Any:
            meta = MetaInfo(spec["title"])
            meta.type = MediaType(spec["kind"]) if "kind" in spec else meta.type
            return Context(meta_info=meta, media_info=media(spec["media"]), selected_episodes=spec.get("selected"),
                           torrent_info=TorrentInfo(title=spec["title"], pri_order=spec["pri"]), confirmed_full_coverage=spec.get("full", False))

        def scope(raw: Any) -> Any:
            """缺集列表转成 Python 的嵌套字典。"""
            return None if raw is None else {key: {season: NotExistMediaInfo(**info) for season, info in items} for key, items in raw}

        def scope_view(found: Any) -> Any:
            return [[str(key), [[season, {
                "season": info.season, "episodes": sorted(info.episodes or []), "total_episode": info.total_episode,
                "start_episode": info.start_episode, "require_complete_coverage": bool(info.require_complete_coverage)}]
                for season, info in items.items()]] for key, items in (found or {}).items()]

        def pending(spec: dict[str, Any]) -> Any:
            data = {"pending_key": "k", "target_key": build_pending_target_key(media(SHOW)), "submitted_at": "x", "expires_at": "y", **spec}
            data["episodes"] = tuple(data["episodes"]) if data.get("episodes") else None
            return DownloadPendingSnapshot(**data)

        def episodes_view(episodes: Any) -> Any:
            return None if episodes is None else sorted(episodes)

        self.media, self.context, self.scope, self.scope_view = media, context, scope, scope_view

        def confirmed() -> list[Any]:
            items = []
            for spec in outer.scenario.get("confirmed", []):
                found = context(spec["context"]) if spec["context"] else Context()
                items.append(ConfirmedPendingDownload(record=pending(spec["record"]), context=found, downloader=spec["downloader"],
                                                      download_hash=spec["download_hash"]))
            return items

        self.confirmed = confirmed

        class FakeDownloadChain:
            _build_pending_target_key = staticmethod(build_pending_target_key)

            def reconcile_pending_downloads(self, *, target_keys: Any = None, subscription_id: Any = None) -> Any:
                calls("pending_reconcile", target_keys, subscription_id)
                found = [item for item in confirmed() if subscription_id in (None, item.record.subscription_id)]
                return PendingReconciliationResult(confirmed=found)

            def list_pending_downloads(self, target_keys: Any = None) -> Any:
                calls("pending_list", target_keys)
                return [pending(item) for item in outer.scenario.get("listed", [])]

            def clear_pending_downloads_for_media(self, mediainfo: Any) -> None:
                calls("pending_clear", mediainfo.title)

            def batch_download(self, *, contexts: Any, no_exists: Any, username: Any, save_path: Any, downloader: Any, source: Any,
                               custom_words: Any, governance: Any, allowed_episodes: Any) -> Any:
                calls("batch", [[c.torrent_info.title, episodes_view(c.allowed_episodes)] for c in contexts], scope_view(no_exists),
                      [username, save_path, downloader, source, custom_words], episodes_view(allowed_episodes))
                script = outer.batches.pop(0)
                if script.get("error"):
                    raise RuntimeError("下载结算失败")
                downloads = []
                for index in script["take"]:
                    taken = contexts[index]
                    selected = script.get("selected", {}).get(str(index))
                    if selected:
                        taken.selected_episodes = selected
                    taken.confirmed_full_coverage = index in script.get("full", [])
                    governance.prepare_submission(taken)
                    calls("submission", taken.torrent_info.title, taken.subscription_download)
                    downloads.append(taken)
                return downloads, scope(script["lefts"]) if "lefts" in script else no_exists

        self.FakeDownloadChain = FakeDownloadChain
        for module in (completion_module, policy_module, query_module):
            module.DownloadChain = FakeDownloadChain

        # 完成与引用清理的事务作用域取生产组合，只换会话工厂与事件总线
        bus = chain.eventmanager
        inner = bus.send_event

        def send_event(kind: Any, data: Any) -> Any:
            if getattr(kind, "value", kind) != "subscribe.completion.check":
                return inner(kind, data)
            calls("completion_check", json.loads(json.dumps(data.subscribe.to_dict(), default=str)), data.mediainfo.title, data.meta.title)
            for name, value in outer.scenario.get("veto", {}).items():
                setattr(data, name, value)
            return SimpleNamespace(event_data=data)

        bus.send_event = send_event
        composition.SessionFactory = self.factory
        composition.eventmanager = bus
        chain.subscription_completion_scope = composition.subscription_completion_scope
        chain.site_reference_mutation_scope = lambda: composition.site_reference_mutation_scope(lambda changes: None)
        chain.rule_group_mutation_scope = lambda: composition.rule_group_mutation_scope(lambda changes: None)

    def begin(self, scenario: dict[str, Any]) -> None:
        super().begin(scenario)
        self.batches = list(self.scenario.get("batches", []))

    def configs(self) -> dict[str, Any]:
        from sqlalchemy import text  # noqa: PLC0415

        with self.engine.connect() as conn:
            found = conn.execute(text("SELECT key, value::text FROM systemconfig ORDER BY key")).all()
        return {key: json.loads(value) for key, value in found if key in CONFIG_KEYS}


def child_completion(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    import dataclasses  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    import app.chain.transfer.records as records  # noqa: PLC0415
    from app.application.subscription.contract import build_subscribe_meta, subscribe_media_key  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.runtime.events import Event  # noqa: PLC0415
    from app.schemas.types import EventType  # noqa: PLC0415

    chain = harness.chain

    def target(args: dict[str, Any]) -> Any:
        subscribe = chain.subscription_repository.get(args["id"])
        key = f"{subscribe.media_source}:{subscribe.media_id}"
        return subscribe, build_subscribe_meta(subscribe), harness.media(key if subscribe.media_id else SHOW)

    def run_finish(args: dict[str, Any]) -> None:
        subscribe, meta, media = target(args)
        chain.finish_subscribe_or_not(subscribe=subscribe, meta=meta, mediainfo=media, downloads=[harness.context(d) for d in args["downloads"]],
                                      lefts=harness.scope(args["lefts"]), force=args.get("force", False))

    def run_existing(args: dict[str, Any]) -> Any:
        subscribe, meta, media = target(args)
        satisfied, found = chain.check_and_handle_existing_media(subscribe, meta, media, subscribe_media_key(subscribe))
        return [satisfied, harness.scope_view(found)]

    def run_reconcile(args: dict[str, Any]) -> Any:
        subscribe, meta, media = target(args)
        return chain.reconcile_subscription_completion(subscribe, meta, media)

    def run_pending(args: dict[str, Any]) -> Any:
        return len(chain.reconcile_pending_downloads(**args).confirmed)

    def run_transfer(args: dict[str, Any]) -> None:
        chain._sync_library_progress_after_transfer(Event(EventType.TransferComplete, {  # noqa: SLF001
            "mediainfo": harness.media(args["media"]), "meta": MetaInfo(args["title"])}))

    def run_progress(args: dict[str, Any]) -> Any:
        found = chain.refresh_subscribe_progress(chain.subscription_repository.get(args["id"]), scene=args["scene"])
        return [found["fields"], found["reason"]]

    def run_remove_site(args: dict[str, Any]) -> Any:
        try:
            chain._remove_site(Event(EventType.SiteDeleted, args))  # noqa: SLF001
        except ValueError as err:
            return {"rejected": str(err), "configs": harness.configs()}
        return harness.configs()

    def run_rule_groups(args: dict[str, Any]) -> Any:
        try:
            chain._reconcile_rule_group_references(  # noqa: SLF001
                Event(EventType.ConfigChanged, {"key": {args.get("key", "UserFilterRuleGroups")}, "value": args["value"], "change_type": "update"}))
        except Exception as err:  # noqa: BLE001
            return {"rejected": str(err), "configs": harness.configs()}
        return harness.configs()

    def run_submit(args: dict[str, Any]) -> Any:
        subscribe = chain.subscription_repository.get(args["id"])
        prepared = dataclasses.replace(subscribe, **args.get("prepared", {}))
        execution = SimpleNamespace(lease=SimpleNamespace(operation="search"), allow_paused_search=args.get("allow_paused", False),
                                    should_stop=lambda: False, mark_download_started=lambda: None)
        downloads, found = chain._SubscribeChain__download_best_version_with_full_pack_first(  # noqa: SLF001
            [harness.context(c) for c in args["contexts"]], harness.scope(args["no_exists"]), prepared, subscribe_media_key(subscribe),
            execution_context=execution, eligible_targets=set(args["targets"]) if "targets" in args else None)
        return [[item.torrent_info.title for item in downloads], harness.scope_view(found)]

    operations = {
        "finish": run_finish, "existing": run_existing, "reconcile": run_reconcile, "reconcile_pending": run_pending,
        "settle": lambda args: chain.settle_confirmed_pending_downloads(harness.confirmed()), "transfer": run_transfer, "progress": run_progress,
        "remove_site": run_remove_site, "rule_groups": run_rule_groups, "submit": run_submit,
        "keyword": lambda args: chain.get_subscribe_source_keyword(chain.subscription_repository.get(args["id"])),
        "parse_keyword": lambda args: chain.parse_subscribe_source_keyword(args["text"]),
        "states": lambda args: chain.get_states_for_search(args["state"]),
        "words": lambda args: records.ManualHistoryMixin._get_subscribe_custom_words(  # noqa: SLF001
            SimpleNamespace(custom_words=args.get("words"), note=args["note"])),
    }
    records.SubscribeChain = lambda: chain
    scenarios = []
    for scenario in completion_scenarios():
        harness.begin(scenario)
        steps = []
        for raw in scenario["steps"]:
            current = base._sorted(raw)  # noqa: SLF001
            harness.calls = []
            try:
                outcome = {"result": json.loads(json.dumps(operations[current["op"]](current["args"]), default=str))}
            except Exception as err:  # noqa: BLE001
                outcome = base._error(err)  # noqa: SLF001
                assert outcome["error"] != "AttributeError", (scenario["name"], current, outcome)
            steps.append({**current, "outcome": outcome, "calls": json.loads(json.dumps(harness.calls, default=str))})
        assert not harness.batches, (scenario["name"], harness.batches)
        steps, tables = harness.finish(steps)
        scenarios.append({**scenario, "steps": steps, "tables": tables})
    harness.close()
    return {"media": MEDIA, "policy": base.POLICY, "app_domain": create.APP_DOMAIN, "scenarios": scenarios}


def child_files(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import subscribe as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.mediaserver import ExistMediaInfo  # noqa: PLC0415
    from app.schemas.tmdb import TmdbEpisode  # noqa: PLC0415

    calls, chain, query = harness.record, harness.chain, harness.modules.query

    def key(mediainfo: Any) -> str:
        return f"{getattr(mediainfo.media_source, 'value', mediainfo.media_source)}:{mediainfo.media_id}"

    class FakeTmdbChain:
        def tmdb_episodes(self, *, tmdbid: int, season: int, episode_group: Any) -> Any:
            calls("tmdb_episodes", tmdbid, season, episode_group)
            return [TmdbEpisode(**e) for e in harness.scenario.get("episodes", {}).get(f"{tmdbid}:{season}:{episode_group}", [])]

    class FakeMediaServerChain:
        def get_season_episode_ids(self, *, server: str, item_id: Any, season: int, query: Any) -> dict[int, str]:  # noqa: ARG002
            calls("episode_ids", server, str(item_id), season)
            table = harness.scenario.get("servers", {})
            found = [entry for items in table.values() for entry in items.values() if entry["itemid"] == item_id]
            return {int(k): v for k, v in found[0].get("ids", {}).items()} if found else {}

    def media_files(mediainfo: Any) -> Any:
        calls("media_files", key(mediainfo))
        return [FileItem(storage=storage, path=path) for storage, path in harness.scenario.get("files", {}).get(key(mediainfo), [])]

    def media_exists(*, mediainfo: Any, server: str, query: Any) -> Any:  # noqa: ARG001
        calls("server", server, key(mediainfo))
        found = harness.scenario["servers"][server].get(key(mediainfo))
        if not found:
            return None
        return ExistMediaInfo(type=mediainfo.type, seasons={int(k): v for k, v in found["seasons"].items()}, server=found["server"],
                              server_type=found["server_type"], itemid=found["itemid"])

    query.TmdbChain, query.MediaServerChain = FakeTmdbChain, FakeMediaServerChain
    query.MediaChain = harness.modules.refresh.MediaChain
    query.MediaServerHelper = lambda: SimpleNamespace(get_services=lambda: {name: None for name in harness.scenario.get("servers", {})})
    chain.media_files, chain.media_exists = media_files, media_exists
    chain.download_history_repository = TransactionalDownloadHistoryRepository(sync_session=harness.factory, async_session=None)

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    endpoint.SubscribeChain = lambda: chain
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user: principal,
        endpoint.get_sync_subscription_repository: lambda: chain.subscription_repository})
    client = TestClient(app, raise_server_exceptions=False)
    scenarios = []
    for scenario in files_scenarios():
        harness.begin(scenario)
        exchanges = []
        for request in scenario["requests"]:
            harness.calls = []
            response = client.get("/api/v1" + request["path"], headers={"x-contract-user": request["user"]})
            exchanges.append({"request": request, "response": {"status": response.status_code, "headers": {}, "json": response.json()},
                              "calls": harness.calls})
        kept = {k: v for k, v in scenario.items() if k != "requests"}
        scenarios.append({**kept, "exchanges": exchanges})
    harness.close()
    return {"media": MEDIA, "by_title": create.BY_TITLE, "policy": base.POLICY, "app_domain": create.APP_DOMAIN, "scenarios": scenarios}


CHILDREN = {"completion": child_completion, "files": child_files}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t80")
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
    for mode, unit in (("completion", "steps"), ("files", "exchanges")):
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
