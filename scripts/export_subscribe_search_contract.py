#!/usr/bin/env python3
"""
从 Python 版导出订阅逐页搜索契约（工单 #82）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不访问网络；``flow``、``api`` 在一次性 PostgreSQL 上自建自删数据库：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_search_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_search \\
        --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t82

``--only`` 只导出其中一份。输出：

``scan.json``：在真实 ``SearchChain`` 上运行真实 ``SearchScan``。每个场景由若干轮执行组成，后一轮从前一轮的检查点恢复；
站点应答、预算、识别、下载提交、下载冷却、租约与时钟是按场景应答的替身（站点部分与 ``export_search_contract.py`` 相同）。
每轮记录全部调用、每次写入的检查点、提交的批次、推迟与失败、进度摘要和日志。

``flow.json``：真实的队列、消费者与订阅链按步执行，站点、识别、媒体库与下载是替身；记录每步结果、边界调用、日志与各表的变化。

``api.json``：手动搜索接口的请求、应答、启动的后台任务与写入的表。站点、作品与资源都是合成的。
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import importlib.util
import json
import os
import re
import sys
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_subscribe_search_contract.py"


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, Path(__file__).resolve().parent / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


search = _load("export_search_contract")
transfer, plain, reply, site, r = search.transfer, search.plain, search.reply, search.site, search.r
execution = _load("export_subscribe_execution_contract")
create = _load("export_subscribe_create_contract")
base = execution.base
MOVIE, TV, NOW = search.MOVIE, search.TV, search.NOW

HOUR = 3600
SEASON = {"tmdb:202": {"1": {"episodes": [], "total_episode": 6, "start_episode": 1}}}


def ep(number: int, home: int = 1, version: int = 1, **extra: Any) -> dict[str, Any]:
    """一集的资源；下载地址带票据，重启后必须重取原页。"""
    return r(home, f"Night.Train.S01E{number:02d}.2023.{1080 if version == 1 else 720}p.WEB-DL-GRP{version}", f"第{number}集",
             enclosure=f"https://s{home}.example.org/dl/{number}{version}?passkey=secret-{home}", **extra)


def pack(home: int = 1, title: str = "Night.Train.S01.2023.1080p.WEB-DL-PACK", **extra: Any) -> dict[str, Any]:
    return r(home, title, "全集", enclosure=f"https://s{home}.example.org/dl/9{home}?passkey=secret", **extra)


def missing(*episodes: int) -> dict[str, Any]:
    return {"no_exists": {"tmdb:202": {"1": {"episodes": list(episodes)}}}}


def page(*items: dict[str, Any]) -> dict[str, Any]:
    """后面还有内容的一页。"""
    return reply(*items, more=True)


def last(*items: dict[str, Any]) -> dict[str, Any]:
    return reply(*items, more=False)


def failed(error: str | None = "站点请求失败", outcome: str = "error") -> dict[str, Any]:
    return reply(outcome=outcome, error=error)


def scenarios() -> list[dict[str, Any]]:
    tv: dict[str, Any] = {"media": TV, "by_meta": {"Night Train": TV}, "sites": [site(1), site(2)], "budget": {},
                          "page_sizes": {"1": 50, "2": 50}, "settings": {"limit": 1}, "plan": missing(1, 2, 3)}
    movie: dict[str, Any] = {"media": MOVIE, "sites": [site(1), site(2)], "budget": {}, "page_sizes": {"1": 50, "2": 50}, "settings": {"limit": 1}}
    one = {"sites": [site(1)]}

    def busy(seconds: int, reason: str = "busy", now: int = NOW) -> dict[str, Any]:
        at = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(now + seconds))
        return {"wait_reason": reason, "retry_at": at}

    def failing(number: int, failures: int) -> dict[str, Any]:
        return {"budget": {"unavailable": {str(number): {**busy(HOUR, "failing"), "failures": failures, "last_error": "超时"}}}}

    cooling = {"Night.Train.S01E01.2023.1080p.WEB-DL-GRP1": ["无法打开链接", "2026-01-02 19:30:00"]}
    both = {**cooling, "Night.Train.S01E02.2023.1080p.WEB-DL-GRP1": [None, "2026-01-02 15:00:00"]}
    groups = {"UserFilterRuleGroups": search.RULE_GROUPS}
    star = r(1, "Star.Voyager.2024.1080p.BluRay-GRP", "星海旅人", enclosure="https://s1.example.org/dl?id=77")
    items = [
        # 提交与续页
        {"name": "首页到齐即提交", **tv, "replies": {"1:0": page(ep(1), ep(2)), "2:0": page(ep(3, 2))}},
        {"name": "缺的集继续翻页", **tv, "replies": {"1:0": page(ep(9)), "1:1": page(ep(3), ep(2)), "1:2": last(ep(1)), "2:0": last()}},
        {"name": "站点未收录的集不翻到上限", **tv, "plan": missing(4, 5, 12), "replies": {
            "1:0": page(ep(4), ep(5)), "1:1": page(ep(3)), "1:2": page(ep(2)), "1:3": page(ep(1)), "2:0": page(ep(5, 2)), "2:1": page(ep(4, 2)), "2:2": last(ep(3, 2))}},
        {"name": "没有任何资源", **tv, "replies": {"1:0": last(search.WRONG), "2:0": last()}},
        {"name": "提交失败改用后页", **tv, **one, "plan": missing(1, 2), "fail": [ep(1)["title"]],
         "replies": {"1:0": page(ep(1), ep(2)), "1:1": last(ep(1, version=2))}},
        {"name": "同页多个版本", **tv, **one, "plan": missing(1), "fail": [ep(1)["title"], ep(1, version=2)["title"]],
         "replies": {"1:0": page(ep(1), ep(1, version=2)), "1:1": last()}},
        {"name": "完整搜索翻完再选", **tv, "options": {"full": True}, "replies": {
            "1:0": page(ep(1, version=2)), "1:1": last(ep(1), ep(2)), "2:0": last(ep(3, 2), ep(1, 2))}},
        {"name": "整季缺失首页凑不齐", **tv, "plan": {"no_exists": SEASON}, "replies": {"1:0": page(ep(1), ep(2)), "2:0": page(), "2:1": last(pack(2)), "1:1": last()}},
        {"name": "整季缺失首页有整包", **tv, "plan": {"no_exists": SEASON}, "replies": {"1:0": page(ep(1), ep(2)), "2:0": page(pack(2))}},
        {"name": "整季集数未知", **tv, "plan": {"no_exists": {"tmdb:202": {"1": {"episodes": [], "total_episode": 0}}}}, "replies": {"1:0": last(ep(1)), "2:0": last(pack(2))}},
        {"name": "没有缺集范围", **tv, "plan": {}, "replies": {"1:0": last(pack())}},
        {"name": "整包优先", **tv, "options": {"prefer_complete": True}, "replies": {"1:0": last(ep(1), ep(2), ep(3)), "2:0": last(pack(2, seeders=1))}},
        {"name": "整包优先没有整包", **tv, "options": {"prefer_complete": True}, "replies": {"1:0": page(ep(1), ep(2), ep(3)), "1:1": last(), "2:0": last()}},
        {"name": "来源页数上限", **tv, **one, "options": {"page_limit": 2}, "plan": missing(1), "replies": {"1:0": page(ep(9)), "1:1": page(ep(8)), "1:2": page(ep(1))}},
        {"name": "不支持翻页", **tv, **one, "page_sizes": {}, "plan": missing(1, 9), "replies": {"1:0": reply(ep(1)), "1:1": reply(ep(9))}},
        {"name": "重复页视为末页", **tv, **one, "plan": missing(1), "replies": {"1:0": page(ep(9)), "1:1": page(ep(9)), "1:2": last(ep(1))}},
        {"name": "插件资源", **tv, **one, "plan": missing(1, 2), "plugins": {"长夜列车": [ep(2, 7)]}, "replies": {"1:0": last(ep(1))}},
        {"name": "逐个名称", **tv, **one, "settings": {"limit": 3}, "plan": missing(1, 2), "replies": {"1:0:长夜列车": last(ep(2)), "1:0:Night Train": last(ep(1))}},
        {"name": "同时搜索全部名称", **tv, **one, "settings": {"limit": 3, "multiple": True}, "plan": missing(1, 2), "replies": {"1:0:长夜列车": last(ep(1)), "1:0:Night Train": last(ep(2))}},
        {"name": "按编号搜索一直不匹配", **movie, **one, "plan": {"area": "imdbid"}, "replies": {
            f"1:{number}": page(r(1, f"Another.Movie.{number}.2024.1080p")) for number in range(12)}},
        {"name": "按编号搜索命中", **movie, "plan": {"area": "imdbid"}, "replies": {
            "1:0": last(r(1, "Whatever.2020", None, media_source="imdb", media_id="tt0000101"))}},
        {"name": "电影", **movie, "replies": {"1:0": page(search.LOW, star), "2:0": last(search.UHD)}},
        {"name": "规则淘汰后继续", **movie, "config": groups, "plan": {"rule_groups": ["清晰度"]}, "replies": {"1:0": page(search.LOW), "1:1": last(search.GOOD), "2:0": last()}},
        {"name": "订阅筛选淘汰", **tv, **one, "reject": [ep(1)["title"]], "plan": missing(1), "replies": {"1:0": page(ep(1)), "1:1": last(ep(1, version=2))}},
        {"name": "识别未知不算缺席", **tv, **one, "media": {**TV, "year": None, "season_years": {}}, "by_meta": {}, "plan": missing(1),
         "replies": {"1:0": page(r(1, "Night.Train.S01E01.2023.1080p")), "1:1": last(r(1, "Night.Train.S01E01.2023.1080p"))}},
        # 站点失败与等待
        {"name": "一个站点失败", **tv, "replies": {"1:0": failed(), "2:0": last(ep(1, 2))}},
        {"name": "后页失败", **tv, **one, "replies": {"1:0": page(ep(1)), "1:1": failed("读取超时", "timeout")}},
        {"name": "全部站点失败", **tv, "replies": {"1:0": failed(), "2:0": failed(None, "forbidden")}},
        {"name": "全部失败但插件有结果", **tv, "plugins": {"长夜列车": [ep(2, 7)]}, "fail": [ep(2)["title"]], "replies": {"1:0": failed(), "2:0": failed()}},
        {"name": "站点未请求", **tv, "replies": {"1:0": failed(None, "skipped"), "2:0": last()}},
        {"name": "短等待后继续", **tv, "rounds": [
            {"budget": {"unavailable": {"1": busy(90)}}, "replies": {"2:0": last(ep(1, 2))}},
            {"now": NOW + 95, "replies": {"1:0": last(ep(2), ep(3))}}]},
        {"name": "明显等待写明原因", **tv, **one, "rounds": [
            {"budget": {"unavailable": {"1": busy(300, reason)}}} for reason in ("busy", "cooldown", "rate_limit")]},
        {"name": "两站等待取最早", **tv, "rounds": [
            {"budget": {"unavailable": {"1": busy(500), "2": busy(200, "cooldown")}}},
            {"now": NOW + 210, "budget": {"unavailable": {"1": busy(290, now=NOW + 210)}}, "replies": {"2:0": last(ep(1, 2))}},
            {"now": NOW + 505, "replies": {"1:0": last(ep(2))}}]},
        {"name": "长等待先用其他站", **tv, "budget": {"unavailable": {"1": busy(HOUR, "rate_limit")}}, "replies": {"2:0": last(ep(1, 2))}},
        {"name": "长等待且没有结果", **tv, "rounds": [
            {"budget": {"unavailable": {"1": busy(HOUR, "rate_limit")}}, "replies": {"2:0": last()}},
            {"now": NOW + HOUR + 5, "replies": {"1:0": last(ep(1))}}]},
        {"name": "出错暂停的站点", **tv, **failing(1, 2), "settings": {"limit": 2, "multiple": True}, "replies": {"2:0": last(ep(1, 2))}},
        {"name": "出错暂停较久", **tv, "sites": [site(1), site(31)], "page_sizes": {"1": 50, "31": 50}, **failing(31, 4), "replies": {"1:0": last(ep(1))}},
        {"name": "只有出错暂停的站点", **tv, **one, **failing(1, 1)},
        {"name": "本地流控", **tv, "sites": [site(1, limit_seconds=30), site(2)], "rounds": [
            {"replies": {"1:0": failed("访问间隔不得小于 30 秒，上次访问时间：2026-01-02 10:59:50", "deferred"), "2:0": last(ep(1, 2))}},
            {"now": NOW + 31, "replies": {"1:0": last(ep(2))}}]},
        # 时间片、取消与租约
        {"name": "时间片用完后续搜", **tv, "slice_after": 1, "replies": {
            "1:0": page(ep(1)), "1:1": last(ep(2)), "2:0": page(ep(1, 2)), "2:1": last(ep(3, 2))}, "rounds": [{"now": NOW + 12 * n} for n in range(8)]},
        {"name": "续搜时重取下载票据", **tv, "rounds": [
            {"slice_after": 1, "replies": {"1:0": page(ep(1), ep(2))}},
            {"now": NOW + 11, "replies": {"1:0": page(ep(1), ep(2), ep(7)), "2:0": last(ep(3, 2))}}]},
        {"name": "公开地址无需重取", **movie, "rounds": [
            {"slice_after": 1, "replies": {"1:0": page(star)}}, {"now": NOW + 11, "replies": {"2:0": last()}}]},
        {"name": "重取时资源已不在", **tv, "rounds": [
            {"slice_after": 1, "replies": {"1:0": page(ep(1), ep(2))}},
            {"now": NOW + 11, "replies": {"1:0": page(ep(2)), "1:1": last(), "2:0": last()}}]},
        {"name": "重取连续失败后放弃", **tv, "rounds": [
            {"slice_after": 1, "replies": {"1:0": page(ep(1))}},
            *[{"now": NOW + 11 * n, "replies": {"1:0": failed("读取超时", "timeout"), "2:0": last(ep(2, 2)), "1:1": last()}} for n in (1, 2, 3)]]},
        {"name": "重取时站点短等待", **tv, "rounds": [
            {"slice_after": 1, "replies": {"1:0": page(ep(1))}},
            {"now": NOW + 11, "slice_after": 1, "replies": {"2:0": last()}},
            {"now": NOW + 22, "budget": {"unavailable": {"1": busy(60, now=NOW + 22)}}, "replies": {"2:0": last()}},
            {"now": NOW + 30},
            {"now": NOW + 90, "replies": {"1:0": page(ep(1)), "1:1": last()}}]},
        {"name": "重取时站点长等待", **tv, "rounds": [
            {"slice_after": 2, "options": {"full": True}, "replies": {"1:0": last(ep(1)), "2:0": page(ep(2, 2))}},
            {"now": NOW + 11, "options": {"full": True}, "budget": {"unavailable": {"1": busy(HOUR, "rate_limit")}}, "replies": {"2:0": page(ep(2, 2)), "2:1": last()}}]},
        {"name": "页面边界停止", **tv, "stop_after": 2, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))},
         "rounds": [{}, {"stop_after": None, "now": NOW + 60}]},
        {"name": "开始前已停止", **tv, "stop_after": 0},
        {"name": "失去租约", **tv, "lose_after": 1, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}},
        {"name": "已提交后失去租约", **tv, **one, "lose_after": 2, "plan": missing(1), "replies": {"1:0": page(ep(1)), "1:1": last()}},
        # 下载冷却
        {"name": "候选全在冷却时不深翻", **tv, **one, "plan": missing(1, 2), "cooling": both, "fail": list(both), "replies": {"1:0": page(ep(1), ep(2)), "1:1": last()}},
        {"name": "还有未冷却的版本时继续", **tv, **one, "plan": missing(1), "cooling": cooling, "fail": [ep(1)["title"], ep(1, version=2)["title"]],
         "replies": {"1:0": page(ep(1), ep(1, version=2)), "1:1": last()}},
        {"name": "完整搜索不因冷却停止", **tv, **one, "options": {"full": True}, "plan": missing(1), "cooling": cooling, "fail": list(cooling),
         "replies": {"1:0": page(ep(1)), "1:1": last()}},
        {"name": "整季搜索智能模式", **tv, **one, "options": {"full": True, "complete_scan": False}, "plan": missing(1, 2), "cooling": cooling, "fail": list(cooling),
         "replies": {"1:0": page(ep(1), ep(2)), "1:1": last(ep(1, version=2))}},
        {"name": "冷却清除后重新提交", **tv, "plan": missing(1, 2), "fail": list(cooling), "replies": {"1:0": page(ep(1)), "2:0": last(), "1:1": page(ep(5)), "1:2": last()},
         "rounds": [{"cooling": cooling, "slice_after": 2}, {"cooling": cooling, "slice_after": 1, "now": NOW + 11}, {"fail": [], "now": NOW + 22}]},
        {"name": "电影冷却", **movie, **one, "cooling": {search.GOOD["title"]: [None, None]}, "fail": [search.GOOD["title"]], "replies": {"1:0": page(search.GOOD), "1:1": last()}},
        # 条件变化
        {"name": "规则变化后重新搜索", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}, "rounds": [
            {"slice_after": 2}, {"now": NOW + 11, "options": {"rules": {"groups": ["甲"]}}, "slice_after": 1}, {"now": NOW + 22, "options": {"rules": {"groups": ["甲"]}}}]},
        {"name": "规则变化保留已提交的集", **tv, **one, "plan": missing(1, 9), "replies": {"1:0": page(ep(9)), "1:1": last(ep(1))}, "rounds": [
            {"slice_after": 1}, {"now": NOW + 11, "options": {"rules": {"groups": ["甲"]}}}]},
        {"name": "作品变化不保留已提交的集", **tv, **one, "plan": missing(1, 9), "replies": {"1:0": page(ep(9)), "1:1": last(ep(1))}, "rounds": [
            {"slice_after": 1}, {"now": NOW + 11, "media": {**TV, "media_id": "203", "tmdb_id": 203}}]},
        {"name": "停用站点后重新搜索", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}, "rounds": [{"slice_after": 1}, {"now": NOW + 11, "sites": [site(2)]}]},
        {"name": "进度过旧", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}, "rounds": [
            {"slice_after": 2}, {"now": NOW + 36 * HOUR, "slice_after": 1}, {"now": NOW + 72 * HOUR + 1}]},
        {"name": "新增缺集", **tv, "plan": missing(1, 9), "replies": {"1:0": page(ep(1), ep(2)), "1:1": page(ep(3)), "1:2": last(ep(9)), "2:0": last()}, "rounds": [
            {"slice_after": 3}, {"now": NOW + 11, "plan": missing(1, 2, 9)}]},
        {"name": "缺集减少", **tv, "plan": missing(1, 2, 9), "replies": {"1:0": page(ep(1), ep(2)), "1:1": last(), "2:0": last()}, "rounds": [
            {"slice_after": 1}, {"now": NOW + 11, "plan": missing(1, 9)}]},
        {"name": "缺集补齐", **tv, "plan": missing(1, 9), "replies": {"1:0": page(ep(1)), "2:0": last()}, "rounds": [{"slice_after": 2}, {"now": NOW + 11, "plan": missing(1)}]},
        {"name": "换成另一季", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}, "rounds": [
            {"slice_after": 2}, {"now": NOW + 11, "media": {**TV, "season": 2}, "plan": {"no_exists": {"tmdb:202": {"2": {"episodes": [1]}}}}}]},
        {"name": "头部刷新", **tv, **one, "plan": missing(1), "rounds": [
            {"slice_after": 2, "replies": {"1:0": page(ep(9)), "1:1": page(ep(8))}},
            {"now": NOW + 2 * HOUR, "slice_after": 1, "replies": {"1:0": page(ep(10), ep(9))}},
            {"now": NOW + 4 * HOUR, "replies": {"1:0": page(ep(10), ep(1)), "1:2": last()}}]},
        {"name": "头部刷新失败", **tv, **one, "plan": missing(1), "rounds": [
            {"slice_after": 2, "replies": {"1:0": page(ep(9)), "1:1": page(ep(8))}},
            {"now": NOW + 2 * HOUR, "replies": {"1:0": failed(), "1:2": last(ep(1))}}]},
        # 旧格式
        {"name": "第 2 版检查点", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2)), "1:1": last()}, "rounds": [{"slice_after": 2}, {"now": NOW + 11, "legacy": True}]},
        {"name": "第 2 版检查点换了搜索范围", **movie, **one, "replies": {"1:0": page(search.WRONG), "1:1": last()}, "rounds": [
            {"slice_after": 1}, {"now": NOW + 11, "legacy": True, "plan": {"area": "imdbid"}}]},
        {"name": "不认识的格式", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2))}, "rounds": [{"slice_after": 1}, {"now": NOW + 11, "edit": {"format": 4}}]},
        {"name": "旧检查点缺少新字段", **tv, "replies": {"1:0": page(ep(1)), "2:0": last(ep(2, 2)), "1:1": last()}, "rounds": [
            {"slice_after": 1}, {"now": NOW + 11, "drop": ["attempted", "first_pass_done", "long_waits", "cooldowns", "submitted", "recovery_failures", "retry_reasons"]}]},
    ]
    return items


def merged(scenario: dict[str, Any], step: dict[str, Any]) -> dict[str, Any]:
    return {**{key: value for key, value in scenario.items() if key != "rounds"}, **step}


def covered(meta: Any, movie: bool, goals: set[str]) -> set[str]:
    """替身下载链按标题识别出的集结算目标。"""
    if movie:
        return set(goals)
    seasons, episodes = meta.season_list, meta.episode_list
    return {goal for goal in goals if int(goal.split(":")[0]) in seasons
            and (not episodes or (goal.split(":")[1].isdigit() and int(goal.split(":")[1]) in episodes))}


def without_meta(payload: str) -> dict[str, Any]:
    """检查点内容；识别属性的写法两边不同，由恢复后的行为核对。"""
    data = json.loads(payload)
    for record in data["identity"].values():
        del record["meta"]
    return data


def restorer(runtime: Any) -> Any:
    """按检查点里的记录重建资源，不补站点凭据。"""
    def restore(_name: str, *, site: Any, record: Any, allow_missing: bool) -> Any:  # noqa: ARG001
        torrent = runtime.context.TorrentInfo()
        torrent.from_dict(record)
        return torrent

    return restore


def run_round(runtime: Any, step: dict[str, Any], checkpoint: str | None) -> tuple[dict[str, Any], str | None]:
    from app.application.search.session import SearchSessionSnapshot, encode_search_state
    from app.application.subscription import execution, sitebudget

    search.NOW = step.get("now", NOW)
    stage = search.Stage(runtime, step)
    chain, scan_module, options = stage.chain, runtime.scan, dict(step.get("options", {}))
    out: dict[str, Any] = {"checkpoints": [], "batches": [], "logs": []}
    store: dict[str, Any] = {"payload": checkpoint, "saves": 0, "version": 1}
    counts = {"clock": -1, "stop": 0}

    def monotonic() -> float:
        counts["clock"] += 1
        limit = step.get("slice_after")
        return 60.0 if limit is not None and counts["clock"] >= limit > 0 else 0.0

    def should_stop() -> bool:
        counts["stop"] += 1
        limit = step.get("stop_after")
        return limit is not None and counts["stop"] > limit

    def save(payload: str) -> Any:
        store["saves"] += 1
        if step.get("lose_after") is not None and store["saves"] > step["lose_after"]:
            return None
        store["version"] += 1
        store["payload"] = payload
        out["checkpoints"].append(without_meta(payload))
        return SearchSessionSnapshot("task", store["version"], payload)

    def delete(**_: Any) -> None:
        store["payload"] = None
        out["cleared"] = True

    repository = SimpleNamespace(create=lambda *, task_id, payload, task_lease: save(payload),
                                 save=lambda *, snapshot, payload, task_lease: save(payload), delete=delete)
    log = SimpleNamespace(debug=lambda _message: None, info=lambda message: out["logs"].append(["info", message]),
                          warning=lambda message: out["logs"].append(["warning", message]))
    scan_module.logger = runtime.provider.logger = log
    scan_module.time = SimpleNamespace(time=lambda: float(search.NOW), monotonic=monotonic)

    def cooldowns(contexts: list[Any]) -> dict[str, Any]:
        cooling = step.get("cooling", {})
        stage.calls.append(["cooldowns", [c.torrent_info.title for c in contexts]])
        return {c.torrent_info.search_resource_id: SimpleNamespace(error_message=cooling[c.torrent_info.title][0], next_retry_at=cooling[c.torrent_info.title][1])
                for c in contexts if c.torrent_info.title in cooling}

    chain.run_module = restorer(runtime)
    plan = stage.plan()
    rejected = step.get("reject", [])
    plan = dataclasses.replace(plan, rule_groups_signature=options.pop("rules", None), candidate_filter=lambda contexts: [
        c for c in contexts if c.torrent_info.title not in rejected])
    if scope := options.get("target_scope"):
        options["target_scope"] = tuple(scope)

    def submit(contexts: list[Any], goals: set[str]) -> set[str]:
        fail, movie = step.get("fail", []), plain(plan.mediainfo.type) == "电影"
        settled: set[str] = set()
        for context in contexts:
            if context.torrent_info.title not in fail:
                settled |= covered(context.meta_info, movie, goals)
        out["batches"].append({"goals": sorted(goals), "settled": sorted(settled), "items": [
            [c.torrent_info.title, c.torrent_info.enclosure, c.torrent_info.pri_order, c.torrent_info.search_resource_id] for c in contexts]})
        return settled

    snapshot = SearchSessionSnapshot("task", 1, checkpoint) if checkpoint else None
    context = SimpleNamespace(task_id="task", task_lease="lease", should_stop=should_stop, is_cancel_requested=lambda: False)
    scan = scan_module.SearchScan(owner=chain, plan=plan, execution=context, repository=repository, snapshot=snapshot,
                                  candidate_cooldowns=cooldowns, **options)
    out["restart"] = scan.restart
    try:
        scan.run(submit)
        out["end"] = {"ended": scan.ended}
    except sitebudget.SubscriptionSearchDeferred as error:
        out["end"] = {"deferred": {"retry_at": error.retry_at, "site_ids": list(error.site_ids), "wait_reason": error.wait_reason, "message": str(error)}}
    except execution.SubscriptionSiteSearchFailed as error:
        out["end"] = {"failed": str(error)}
    except RuntimeError as error:
        out["end"] = {"lost": str(error)}
    out.update(remaining=sorted(scan.collection.remaining), submitted=sorted(scan.submitted), progress=scan.progress_text(),
               cooldown=scan.cooldown_text(), calls=[[*call[:4], None] if call[0] == "by_meta" else call for call in stage.calls],
               contract=scan._contract, legacy_contract=scan._contract_signature(include_area=False))
    if store["payload"]:
        json.loads(store["payload"])
        assert encode_search_state(json.loads(store["payload"])) == store["payload"]
    return out, store["payload"]


def child_scan(payload: dict[str, Any]) -> dict[str, Any]:
    runtime = search.Runtime(payload)
    cases = []
    for scenario in scenarios():
        checkpoint, rounds, previous = None, [], None
        for extra in scenario.get("rounds", [{}]):
            step = merged(scenario, extra)
            if extra.get("legacy") or extra.get("edit") or extra.get("drop"):
                data = json.loads(checkpoint)
                if extra.get("legacy"):
                    data.update(format=2, contract=previous["legacy_contract"])
                data.update(extra.get("edit", {}))
                for name in extra.get("drop", []):
                    del data[name]
                checkpoint = json.dumps(data, ensure_ascii=False, sort_keys=True)
            given = checkpoint
            result, checkpoint = run_round(runtime, step, given)
            previous = result
            rounds.append({"step": search.normalized(step, runtime), "checkpoint": given, "result": result})
        cases.append({"name": scenario["name"], "rounds": rounds})
    return {"timezone": search.TZ, "now": NOW, "scans": cases}


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
def api_seed() -> list[str]:
    """管理员与两个用户的订阅；含暂停、待定、无归属与电影，以及一个排队任务和一个执行中的任务。"""
    sub, movie = create.sub, base.MOVIE
    rows = [
        sub(1, "剧甲", "100"), sub(2, "剧乙", "101", username=base.USER), sub(3, "电影甲", "200", movie, username=base.USER),
        sub(4, "剧丙", "102", username=base.USER, state="S"), sub(5, "剧丁", "103", username=base.USER, state="N"),
        sub(6, "剧戊", "104", username=base.USER, state="P"), sub(7, "剧己", "105", username=None), sub(8, "剧庚", "106", username=""),
    ]
    return base.site._rows_sql("subscribe", rows)  # noqa: SLF001


def req(method: str, path: str = "", user: str | None = None, **query: str) -> dict[str, Any]:
    out = {"method": method, "path": f"/subscribe/search{path}", "user": user or base.ADMIN}
    return {**out, "query": query} if query else out


def api_scenarios() -> list[dict[str, Any]]:
    seed, user, other = api_seed(), base.USER, base.OTHER
    active = [*seed, *base.site._rows_sql("subscriptionsearchbatch", [execution.batch_row(1, total=2, state="running")]),  # noqa: SLF001
              *base.site._rows_sql("subscriptionsearchtask", [execution.task_row(1), execution.task_row(2, state="running")])]  # noqa: SLF001
    cancelling = [*seed, *base.site._rows_sql("subscriptionsearchbatch", [execution.batch_row(1, state="running", cancel_requested=1)]),  # noqa: SLF001
                  *base.site._rows_sql("subscriptionsearchtask", [execution.task_row(2, state="running", cancel_requested=1)])]  # noqa: SLF001
    finished = [*seed, *base.site._rows_sql("subscriptionsearchbatch", [execution.batch_row(1, state="completed")]),  # noqa: SLF001
                *base.site._rows_sql("subscriptionsearchtask", [execution.task_row(1, state="completed")])]  # noqa: SLF001
    requests = [
        ("all_admin", seed, [req("POST"), req("GET")]),
        ("all_by_type", seed, [req("POST", type="电影"), req("POST", type="电视剧"), req("GET", type="电影", user=user)]),
        ("all_user", seed, [req("POST", user=user), req("POST", user=user)]),
        ("nothing_to_search", seed, [req("POST", user=other), req("GET", user=other, type="电影")]),
        ("empty_library", [], [req("POST"), req("GET", "/1")]),
        ("bad_type", seed, [req("POST", type="综艺"), req("POST", "/1", type=""), req("GET", "/1", type="movie")]),
        ("one", seed, [req("POST", "/1"), req("POST", "/1"), req("GET", "/2")]),
        ("one_user", seed, [req("POST", "/2", user), req("GET", "/1", user), req("POST", "/7", user), req("POST", "/8", user), req("POST", "/2", other)]),
        ("one_missing", seed, [req("POST", "/99"), req("POST", "/0"), req("POST", "/-1"), req("POST", "/abc")]),
        ("one_by_type", seed, [req("POST", "/3", type="电影"), req("POST", "/3", type="电视剧"), req("GET", "/2", user, type="电视剧")]),
        ("one_in_other_states", seed, [req("POST", "/4"), req("POST", "/5", user), req("POST", "/6"), req("POST", "/7")]),
        ("joins_active_tasks", active, [req("POST"), req("POST", "/1"), req("POST", "/2"), req("POST", "/3")]),
        ("cancelling_task", cancelling, [req("POST", "/2"), req("POST")]),
        ("after_finished", finished, [req("POST", "/1")]),
    ]
    return [{"name": name, "seed": rows, "requests": items} for name, rows, items in requests]


def child_api(payload: dict[str, Any]) -> dict[str, Any]:
    execution._setup(payload["python_repo"])  # noqa: SLF001
    from fastapi import FastAPI, HTTPException, Request
    from fastapi.exceptions import RequestValidationError
    from fastapi.testclient import TestClient

    from app import factory as app_factory
    from app.api.dependencies import auth as auth_deps
    from app.api.dependencies import subscription as deps
    from app.api.endpoints import submaintenance
    from app.api.response import ResponseAPIRoute
    from app.db.adapters.subscription import SessionSubscriptionRepository
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository
    from app.runtime.tasks import get_task_registry

    rt = base.Runtime(payload["db_url"])
    started: list[Any] = []
    deps.start_scheduler_job = lambda job, **kwargs: started.append([job, plain(kwargs)])
    host = SimpleNamespace(subscription=SimpleNamespace(
        repository=SessionSubscriptionRepository, search_repository=TransactionalSubscriptionSearchRepository(rt.factory)))

    async def session():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with rt.afactory() as value:
            yield value

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(submaintenance.router, prefix="/api/v1/subscribe")
    app.dependency_overrides.update({
        auth_deps.get_current_active_user: principal, auth_deps.get_current_active_user_async: principal,
        deps.get_host_runtime: lambda: host, deps.get_async_session: session, deps.get_background_task_registry: get_task_registry})
    client = TestClient(app, raise_server_exceptions=False)

    scenarios = []
    for scenario in api_scenarios():
        execution.Clock.reset()
        execution._reset(rt.engine, scenario["seed"])  # noqa: SLF001
        mask, exchanges = execution.Mask(), []
        for request in scenario["requests"]:
            started.clear()
            response = client.request(request["method"], "/api/v1" + request["path"], params=request.get("query"),
                                      headers={"x-contract-user": request["user"]})
            body = response.json()
            submitted = body.get("success") and body["data"]["target_count"]
            deadline = time.monotonic() + 10
            while submitted and not started and time.monotonic() < deadline:
                time.sleep(0.01)
            shown, tables = mask(body, execution._tables(rt.engine))  # noqa: SLF001
            exchanges.append({"request": request, "started": list(started), "response": {"status": response.status_code, "json": shown}})
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "exchanges": exchanges, "tables": tables})
    rt.close()
    return {"start": execution.START, "principals": base.PRINCIPALS, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 队列任务
# ---------------------------------------------------------------------------
SHOW, FILM = "themoviedb:202", "themoviedb:101"
FLOW_TV = {**{k: v for k, v in TV.items() if k not in ("seasons", "number_of_seasons")}, "seasons": {"1": [1, 2, 3], "2": [1, 2]}}
FLOW_MEDIA = {SHOW: FLOW_TV, FILM: MOVIE}
FLOW_TABLES = (*execution.TABLES, *base.TABLES)
ELAPSED = re.compile(r"用时 [0-9.]+ 秒")


def local(seconds: int) -> str:
    """起始时刻之后若干秒的本地时间文本。"""
    return time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(base.FIXED_EPOCH + seconds))


def left(*episodes: int) -> list[Any]:
    """批量下载之后仍缺的集。"""
    return [["tmdb:202", [[1, {"season": 1, "episodes": list(episodes), "total_episode": 3, "start_episode": 1}]]]]


def take(*indexes: int, lefts: Any = (), **extra: Any) -> dict[str, Any]:
    return {"take": list(indexes), "lefts": list(lefts), **extra}


def flow_scenarios() -> list[dict[str, Any]]:  # noqa: PLR0915
    movie_kind = base.MOVIE

    def show(sid: int = 1, **cols: Any) -> dict[str, Any]:
        return create.sub(sid, cols.pop("name", "长夜列车"), "202", **{"total_episode": 3, "lack_episode": 3, "date": local(-30 * 24 * HOUR), "activity_key": f"key-{sid}", **cols})

    def film(sid: int = 1, **cols: Any) -> dict[str, Any]:
        return create.sub(sid, "星海旅人", "101", movie_kind, **{"date": local(-30 * 24 * HOUR), "activity_key": f"key-{sid}", **cols})

    def step(op: str, **args: Any) -> dict[str, Any]:
        return {"op": op, "args": args}

    def scenario(name: str, subscribes: list[dict[str, Any]], steps: list[dict[str, Any]], **extra: Any) -> dict[str, Any]:
        return {"name": name, "seed": create.rows(*subscribes) if subscribes else [], "sites": [site(1), site(2)],
                "page_sizes": {"1": 50, "2": 50}, "settings": {"limit": 1}, "steps": steps, **extra}

    def budget(number: int, seconds: int, outcome: str, failures: int = 0, error: str | None = None) -> list[str]:
        """站点预算表中的一条等待记录。"""
        return base.site._rows_sql("subscriptionsitebudget", [{  # noqa: SLF001
            "id": number, "site_id": number, "next_allowed_at": execution.at(seconds), "updated_at": execution.at(-10),
            "consecutive_failures": failures, "success_streak": 0, "last_error": error, "last_outcome": outcome}])

    def again(times: int = 1) -> list[dict[str, Any]]:
        """站点两次请求之间的间隔过后继续。"""
        return [step("advance", seconds=12), step("resume", limit=50)] * times

    full = {"replies": {"1:0": last(ep(1), ep(2), ep(3)), "2:0": last()}}
    scheduled = step("search", state="R", scheduled_interval=24)
    manual, resume, new = step("search", sid=1, manual=True), step("resume", limit=50), step("new", id=1)
    checked = [scheduled, step("advance", seconds=7), resume]
    star = {"replies": {"1:0": last(search.GOOD), "2:0": last()}}

    def advance(seconds: int) -> dict[str, Any]:
        return step("advance", seconds=seconds)

    def sql(statement: str) -> dict[str, Any]:
        return step("sql", statement=statement)

    def during(reply_key: str, *actions: Any) -> dict[str, Any]:
        """访问某站某页时发生的事：SQL、``cancel`` 或 ``stop``。"""
        return {"during": {reply_key: list(actions)}}

    pause = "UPDATE subscribe SET state = 'S' WHERE id = 1"
    done = {"batches": [take(0, 1, 2)]}
    three = {"replies": {"1:0": page(ep(3), ep(2)), "1:1": last(ep(1)), "2:0": last()}}
    return [
        # 正常流程
        scenario("定时检查补齐并完成", [show()], checked, **full, **done),
        scenario("分两页提交", [show()], [manual, *again(5)], **three, batches=[take(0, lefts=left(2, 3)), take(0, 1)]),
        scenario("只下到一部分", [show()], [manual], **full, batches=[take(0, lefts=left(2, 3))]),
        scenario("没有找到资源", [show()], [manual], replies={"1:0": last(), "2:0": last()}),
        scenario("电影下载后完成", [film()], [manual], **star, batches=[take(0)]),
        scenario("下载没有添加成功", [film()], [manual], **star, batches=[take()]),
        scenario("下载结算出错", [film()], [manual], **star, batches=[{"error": True}]),
        scenario("插件否决完成", [film()], [manual], **star, batches=[take(0)], veto={"cancel": True, "reason": "等待更好的版本", "source": "插件"}),
        scenario("媒体库已齐", [show()], [manual], library={SHOW: {"1": [1, 2, 3]}}),
        scenario("媒体库已有一部分", [show()], [manual], library={SHOW: {"1": [1]}}, replies={"1:0": last(ep(1), ep(2)), "2:0": last()},
                 batches=[take(0, lefts=left(3))]),
        # 入口
        scenario("没有到期的订阅", [show(last_search=execution.at(-60))], [scheduled]),
        scenario("定时检查只处理到期的", [show(last_search=execution.at(-60)), film(2)], checked, **star, batches=[take(0)]),
        scenario("定时检查包含待定的", [show(state="P"), film(2, state="S")], checked, replies={"1:0": last(), "2:0": last()}),
        scenario("手动搜索全部", [show(), film(2)], [step("search", state="R", manual=True), *again()], replies={
            "1:0:长夜列车": last(ep(1), ep(2), ep(3)), "1:0:星海旅人": last(search.GOOD)}, batches=[take(0, 1, 2), take()]),
        scenario("手动搜索多条", [show(), film(2)], [step("search", sids=[2, 1, 9], manual=True)], replies={"1:0": last(), "2:0": last()}),
        scenario("指定多条自动搜索", [show(), film(2)], [step("search", sids=[2, 1])], replies={"1:0": last(), "2:0": last()}),
        scenario("手动搜索不存在的订阅", [], [manual, step("resume", limit=1, manual_sids=[7])]),
        scenario("接口提交后执行", [show(), film(2)], [step("enqueue", ids=[1, 2], priority=100), step("resume", limit=2, manual_sids=[1, 2])],
                 replies={"1:0": last(), "2:0": last()}),
        scenario("接口提交一条后执行", [show()], [step("enqueue", ids=[1], priority=120), step("resume", limit=1, manual_sids=[1])],
                 replies={"1:0": last(), "2:0": last()}),
        scenario("队列为空", [show()], [resume]),
        # 新订阅
        scenario("新订阅先等编辑时间", [show(state="N", date=local(-10))], [new, resume, advance(51), resume, new], **full, **done),
        scenario("新订阅定时检查遇到编辑时间", [show(state="N", date=local(-10))], [step("search", state="N"), advance(51), resume],
                 replies={"1:0": last(), "2:0": last()}),
        scenario("新订阅添加时间无法识别", [show(state="N", date="昨天")], [new, resume], replies={"1:0": last(), "2:0": last()}),
        scenario("不是新订阅不自动安排", [show()], [new, step("new", id=9)]),
        scenario("新订阅编辑时改为暂停", [show(state="N", date=local(-10))], [new, sql(pause), advance(60), resume]),
        # 暂停、删除、取消与停机
        scenario("暂停的订阅不自动搜索", [show()], [step("enqueue", ids=[1], source="fallback", priority=10), sql(pause), resume]),
        scenario("暂停的订阅可以手动搜索", [show(state="S")], [manual], **full, **done),
        scenario("暂停的订阅可以指定搜索", [show(state="S")], [step("search", sid=1)], replies={"1:0": last(), "2:0": last()}),
        scenario("自动搜索期间暂停", [show()], checked, **three, **during("1:0", pause)),
        scenario("手动搜索期间暂停", [show()], [manual], **full, **done, **during("1:0", pause)),
        scenario("自动搜索期间删除", [show()], checked, **three, **during("1:0", "DELETE FROM subscribe WHERE id = 1")),
        scenario("排队时删除", [show()], [step("enqueue", ids=[1]), sql("DELETE FROM subscribe WHERE id = 1"), resume]),
        scenario("搜索期间取消", [show()], [manual], **three, **during("1:0", "cancel")),
        scenario("排队时取消", [show()], [step("enqueue", ids=[1]), step("cancel"), resume]),
        scenario("停机后继续", [show()], [manual, step("start"), advance(30), resume, *again(5)], **three, **during("1:0", "stop"),
                 batches=[take(0, lefts=left(2, 3)), take(0, 1)]),
        # 站点等待与失败
        scenario("短等待后续搜", [show(), film(2)], [step("search", sids=[1, 2], manual=True), advance(65), resume, *again(4)], before=budget(1, 60, "deferred"),
                 replies={"1:0:长夜列车": last(ep(2), ep(3)), "2:0:长夜列车": last(ep(1, 2)), "2:0:星海旅人": last(search.UHD)},
                 batches=[take(0), take(0, 1, 2)]),
        scenario("长等待不挡住其他站点", [show()], [manual], before=budget(1, 7200, "deferred"), replies={"2:0": last(ep(1, 2), ep(2, 2), ep(3, 2))}, **done),
        scenario("只有长等待的站点", [show()], [manual, advance(7205), resume], sites=[site(1)], before=budget(1, 7200, "deferred"), **full, **done),
        scenario("出错暂停的站点", [show()], [manual], before=budget(1, 7200, "error", 5, "超时"), replies={"2:0": last(ep(1, 2), ep(2, 2), ep(3, 2))}, **done),
        scenario("一个站点失败", [show()], [manual], replies={"1:0": failed(), "2:0": last(ep(1, 2), ep(2, 2), ep(3, 2))}, **done),
        scenario("全部站点失败", [show(), film(2)], [step("search", sids=[1, 2], manual=True), advance(400), resume],
                 replies={"1:0:长夜列车": failed(), "2:0:长夜列车": failed("读取超时", "timeout"), "2:0:星海旅人": last(search.UHD)}),
        scenario("站点限流", [show()], [manual, advance(4000), resume], replies={"1:0": failed("请求过多", "rate_limited"), "2:0": last()}),
        scenario("时间片用完后续搜", [show()], [manual, *again(8)], search_seconds=40,
                 replies={"1:0": page(ep(3)), "1:1": page(ep(2)), "1:2": last(ep(1)), "2:0": last()},
                 batches=[take(0, lefts=left(2, 3)), take(0, lefts=left(3)), take(0)]),
        # 缺集未知
        scenario("媒体库查询失败", [show()], [manual], library={SHOW: "fail"}, **full),
        scenario("识别不到媒体", [show(media_id="404"), film(2)], [step("search", sids=[1, 2], manual=True)], **star, batches=[take(0)]),
        scenario("识别出错", [show(media_id="500"), film(2)], [step("search", sids=[1, 2], manual=True)], **star, batches=[take(0)],
                 media={"themoviedb:500": "error"}),
        # 待确认下载与冷却
        scenario("电影等待确认", [film()], [manual], **star, pending=[{"subscription_id": 1, "media_type": movie_kind, "target": FILM}]),
        scenario("剧集等待确认时不深翻", [show()], [manual, *again(4)], replies={"1:0": page(ep(1), ep(2), ep(3)), "1:1": last(), "2:0": last()}, batches=[take(lefts=left(1, 2, 3))],
                 listed=[{"subscription_id": 1, "season": 1, "episodes": [1, 2, 3], "media_type": base.TV, "target": SHOW}]),
        scenario("候选都在冷却", [show()], [manual, *again(4)], replies={"1:0": page(ep(1), ep(2), ep(3)), "1:1": last(), "2:0": last()}, batches=[take(lefts=left(1, 2, 3))],
                 cooling={ep(number)["title"]: ["无法打开链接", "2026-12-10 19:30:00"] for number in (1, 2, 3)}),
        # 策略、规则与洗版
        scenario("单页搜索", [show()], [manual, *again()], config={"SubscribeSearchStrategy": "single_page"}, **three, batches=[take(0, 1, lefts=left(1))]),
        scenario("完整搜索", [show()], [manual, *again(7)], config={"SubscribeSearchStrategy": "full"}, **three, batches=[take(0, lefts=left(2, 3)), take(0, 1)]),
        scenario("订阅的筛选条件", [show(include="GRP2", quality="WEB", resolution="720p", custom_words="甲\n乙", keyword="长夜", search_imdbid=1, save_path="/tv", downloader="qb",
                                  username="user")], [manual],
                 replies={"1:0:长夜": last(ep(1), ep(1, version=2), ep(2, version=2), ep(3, version=2)), "2:0": last()}, **done),
        scenario("默认站点与规则组", [film(sites="[]")], [manual], config={"RssSites": [2], "SubscribeFilterRuleGroups": ["清晰度"], "UserFilterRuleGroups": search.RULE_GROUPS},
                 replies={"1:0": last(search.GOOD), "2:0": last(search.UHD, {**search.LOW, "site": 2})}, batches=[take(0)]),
        scenario("订阅自己的站点", [film(sites="[1]")], [manual], config={"RssSites": [1, 2]}, **star, batches=[take(0)]),
        scenario("电影按编号搜索", [film(search_imdbid=1)], [manual], replies={"1:0": last(r(1, "Whatever.2020", None, media_source="imdb", media_id="tt0000101")), "2:0": last()},
                 batches=[take(0)]),
        scenario("电影洗版", [film(best_version=1, current_priority=90)], [manual], config={"BestVersionFilterRuleGroups": ["清晰度"], "UserFilterRuleGroups": search.RULE_GROUPS},
                 replies={"1:0": last(search.GOOD, search.LOW), "2:0": last(search.UHD)}, batches=[take(0)]),
        scenario("分集洗版", [show(best_version=1, episode_priority=json.dumps({"1": 80, "2": 100}), note="[1, 2]")], [manual],
                 config={"BestVersionFilterRuleGroups": ["清晰度"], "UserFilterRuleGroups": search.RULE_GROUPS},
                 replies={"1:0": last(ep(1), ep(2), ep(3), ep(3, version=2)), "2:0": last()}, batches=[take(0)]),
        scenario("全集洗版", [show(best_version=1, best_version_full=1)], [manual],
                 config={"BestVersionFilterRuleGroups": ["清晰度"], "UserFilterRuleGroups": search.RULE_GROUPS},
                 replies={"1:0": last(ep(1), pack(title="Night.Train.S01.Complete.2023.1080p.WEB-DL-PACK")), "2:0": last()}, batches=[take(0, full=[0])]),
        # 与其他任务的关系
        scenario("手动提升已排队的任务", [show(), film(2)], [step("enqueue", ids=[2, 1], source="fallback", priority=10), step("search", sid=1, manual=True), resume],
                 replies={"1:0": last(), "2:0": last()}),
        scenario("定时检查刷新等待中的任务", [show()], [manual, advance(10), scheduled, advance(60), resume], before=budget(1, 60, "deferred"), sites=[site(1)], **full, **done),
        scenario("订阅正在处理时手动搜索", [show()], [step("occupy", id=1), manual, step("release"), advance(6), resume], replies={"1:0": last(), "2:0": last()}),
        scenario("订阅正在处理时定时检查", [show()], [step("occupy", id=1), *checked, step("release"), resume]),
        scenario("新订阅正在处理", [show(state="N")], [step("occupy", id=1), new, resume, step("release"), advance(11), resume], replies={"1:0": last(), "2:0": last()}),
        scenario("总集数增加", [show(total_episode=2, lack_episode=2)], [manual], replies={"1:0": last(ep(1), ep(2), ep(3)), "2:0": last()},
                 batches=[take(0, 1, 2)]),
    ]


def child_flow(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    completion = _load("export_subscribe_completion_contract")
    harness = completion.Harness(payload["python_repo"], payload["db_url"])
    completion.create.MEDIA.clear()
    completion.create.MEDIA.update(FLOW_MEDIA)
    completion.MEDIA.clear()
    completion.MEDIA.update({**FLOW_MEDIA, completion.SHOW: FLOW_TV})
    runtime = search.Runtime(payload)
    from app.application.download.pending import DownloadPendingSnapshot
    from app.application.subscription import activity as activity_module
    from app.application.subscription import sitebudget
    from app.chain.download.pending import _build_pending_target_key as build_pending_target_key
    from app.chain.subscribe import metadata, searchtask
    from app.chain.subscribe import search as module
    from app.db.adapters.subscriptionactivity import TransactionalSubscriptionActivityRepository
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository
    from app.runtime.stop import runtime_stop_state
    from sqlalchemy import text

    Clock = execution.Clock
    seconds = {"monotonic": 0.0}

    class MovingDateTime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            now = Clock.now.astimezone(tz)
            return now if tz else now.replace(tzinfo=None)

    class MovingTime:
        """跟随场景时钟；单调时钟只在访问站点时推进。"""

        def __getattr__(self, name: str) -> Any:
            return getattr(time, name)

        def time(self) -> float:
            return Clock.now.timestamp()

        def monotonic(self) -> float:
            return seconds["monotonic"]

        def localtime(self, secs: float | None = None) -> Any:
            return time.localtime(self.time() if secs is None else secs)

        def strftime(self, fmt: str, value: Any = None) -> str:
            return time.strftime(fmt, value or self.localtime())

    kept = ("app.runtime.log", "app.runtime.config")
    for name, loaded in list(sys.modules.items()):
        if not name.startswith(("app.application.", "app.chain.", "app.db.")) or loaded is None or name in kept:
            continue
        current = getattr(loaded, "datetime", None)
        if isinstance(current, type) and issubclass(current, dt.datetime):
            loaded.datetime = MovingDateTime
        if getattr(loaded, "time", None) is not None and not callable(loaded.time) and hasattr(loaded.time, "time"):
            loaded.time = MovingTime()

    chain, calls, logs = harness.chain, harness.record, []
    queue = chain.subscription_search_repository = TransactionalSubscriptionSearchRepository(harness.factory)
    chain.subscription_activity = activity_module.SubscriptionActivityService(TransactionalSubscriptionActivityRepository(harness.factory, None))
    chain.messagehelper = SimpleNamespace(put=lambda message, title, role, mtype, level="info": calls("notify", message, title, role, plain(mtype), level))
    del chain._SubscribeChain__queue_new_subscription_search  # noqa: SLF001
    module.random = SimpleNamespace(randint=lambda low, high: 7)

    def log(level: str) -> Any:
        return lambda message, *_args, **_kwargs: logs.append([level, ELAPSED.sub("用时 - 秒", message)])

    logger = SimpleNamespace(debug=lambda *_a, **_k: None, info=log("info"), scoped_info=log("info"), warning=log("warning"), error=log("error"))
    module.logger = searchtask.logger = runtime.scan.logger = runtime.provider.logger = logger
    # 元数据模块的其余日志在新增与检查的契约里已比较，这里只取缺集未知的提醒
    metadata.logger = SimpleNamespace(**{**vars(logger), "info": lambda *_a, **_k: None, "error": lambda *_a, **_k: None,
                                         "warning": lambda message, *_a, **_k: log("warning")(message) if "本轮跳过搜索" in message else None})

    media_chain = module.MediaChain

    class FakeMediaChain(sys.modules["app.chain.subscribe.create"].MediaChain):
        def _finalize_recognition_result(self, mediainfo: Any, *, effective_override: Any = None, refresh: bool = False) -> Any:
            return media_chain._finalize_recognition_result(object.__new__(media_chain), mediainfo, effective_override=effective_override, refresh=refresh)  # noqa: SLF001

    module.MediaChain = metadata.MediaChain = FakeMediaChain

    def pending(spec: dict[str, Any]) -> Any:
        data = {"pending_key": "k", "target_key": build_pending_target_key(harness.media(spec["target"])), "submitted_at": "x", "expires_at": "y",
                **{key: value for key, value in spec.items() if key != "target"}}
        return DownloadPendingSnapshot(**{**data, "episodes": tuple(data["episodes"]) if data.get("episodes") else None})

    class FakeDownloadChain(harness.FakeDownloadChain):
        def reconcile_pending_downloads(self, *, target_keys: Any = None, subscription_id: Any = None) -> Any:
            result = super().reconcile_pending_downloads(target_keys=target_keys, subscription_id=subscription_id)
            waiting = tuple(pending(item) for item in harness.scenario.get("pending", []))
            return dataclasses.replace(result, still_pending=waiting) if waiting else result

        def list_pending_downloads(self, target_keys: Any = None) -> Any:
            calls("pending_list", target_keys)
            return [pending(item) for item in harness.scenario.get("listed", [])]

        def _active_download_failure_fingerprints(self, *, contexts: Any, source: str, downloader: Any) -> Any:
            calls("cooldowns", [c.torrent_info.title for c in contexts], source, downloader)
            return {title: SimpleNamespace(error_message=found[0], next_retry_at=found[1]) for title, found in harness.scenario.get("cooling", {}).items()}

        def _build_download_failure_fingerprint(self, context: Any) -> Any:
            return context.torrent_info.title

    for loaded in (module, sys.modules["app.chain.subscribe.completion"], sys.modules["app.chain.subscribe.policy"], sys.modules["app.chain.subscribe.query"]):
        loaded.DownloadChain = FakeDownloadChain
    chain.reconcile_pending_downloads = FakeDownloadChain().reconcile_pending_downloads
    # 新增契约的替身按字符串键取配置，这里与搜索一样读数据库
    sys.modules["app.chain.subscribe.query"].get_configured_system_config = module.get_configured_system_config

    def snapshot() -> dict[str, Any]:
        tables = {**execution._tables(harness.engine), **base._tables(harness.engine)}  # noqa: SLF001
        sessions = tables["searchsession"]
        at = sessions["columns"].index("payload")
        for row in sessions["rows"]:
            row[at] = json.dumps(without_meta(row[at]), ensure_ascii=False, sort_keys=True)
        return {name: tables[name] for name in FLOW_TABLES}

    class Mask(execution.Mask):
        def __call__(self, value: Any, tables: dict[str, Any]) -> tuple[Any, dict[str, Any]]:
            for table in FLOW_TABLES:
                for row in tables[table]["rows"]:
                    for cell in row:
                        for found in base.HEX.findall(cell or ""):
                            self.order.setdefault(found, f"<hex:{len(self.order) + 1}>")
            return self.walk(value), self.walk(tables)

    def progress(value: Any = None, text: Any = None, data: Any = None) -> None:
        calls("progress", value, text, data)

    def run_sql(statement: str) -> None:
        with harness.engine.begin() as conn:
            conn.execute(text(statement.replace(":", "\\:")))

    def cancel() -> bool:
        with harness.engine.connect() as conn:
            batch = conn.execute(text("SELECT batch_id FROM subscriptionsearchbatch ORDER BY id DESC LIMIT 1")).scalar()
        return queue.request_cancel(batch)

    held: list[Any] = []

    def run_step(op: str, args: dict[str, Any]) -> Any:
        admission = chain._subscription_execution_admission  # noqa: SLF001
        if op == "search":
            return chain.search(progress_callback=progress, **{**args, **({"sids": tuple(args["sids"])} if "sids" in args else {})})
        if op == "resume":
            return chain.resume_search_queue(progress_callback=progress, **{**args, "manual_sids": tuple(args.get("manual_sids", ())) or None})
        if op == "new":
            return chain._SubscribeChain__queue_new_subscription_search(args["id"])  # noqa: SLF001
        if op == "enqueue":
            queue.enqueue(subscription_ids=tuple(args["ids"]), source=args.get("source", "manual"), priority=args.get("priority", 120))
        elif op == "advance":
            Clock.advance(args["seconds"])
        elif op == "sql":
            run_sql(args["statement"])
        elif op == "cancel":
            return cancel()
        elif op == "start":
            runtime_stop_state._system_event.clear()  # noqa: SLF001
        elif op == "occupy":
            held.append(admission.try_acquire(subscription_id=args["id"], operation="match", ttl_seconds=60))
        else:
            assert op == "release" and admission.release(held.pop())
        return None

    scenarios, unused = [], []
    for scenario in flow_scenarios():
        Clock.reset()
        seconds["monotonic"] = 0.0
        execution._reset(harness.engine, scenario.get("before", []))  # noqa: SLF001
        before = scenario.get("before", [])
        harness.begin(scenario)
        config = scenario.get("config", {})
        run_sql("DELETE FROM systemconfig")
        for statement in completion.system(**config):
            run_sql(statement)
        stage = search.Stage(runtime, {**scenario, "media": TV, "by_meta": {"Night Train": TV}})
        stage.calls = harness.calls
        happened = dict(scenario.get("during", {}))
        inner = stage.search

        def answer(*, site: Any, keyword: str, mtype: Any, page: int, inner: Any = inner, happened: Any = happened, scenario: Any = scenario) -> Any:
            stage.calls = harness.calls
            seconds["monotonic"] += scenario.get("search_seconds", 0)
            for action in happened.pop(f"{site['id']}:{page}", []):
                if action == "cancel":
                    assert cancel()
                elif action == "stop":
                    runtime_stop_state.stop_system()
                else:
                    run_sql(action)
            return inner(site=site, keyword=keyword, mtype=mtype, page=page)

        stage.chain.search_site_torrents, stage.chain.run_module = answer, restorer(runtime)
        module.SearchChain = lambda stage=stage: stage.chain
        mask, steps, previous = Mask(), [], snapshot()
        for raw in scenario["steps"]:
            harness.calls, stage.calls = [], []
            stage.calls = harness.calls
            logs.clear()
            try:
                result = run_step(raw["op"], raw["args"])
            except Exception as error:  # noqa: BLE001
                result = base._error(error)  # noqa: SLF001
            current = snapshot()
            shown, tables = mask({"result": result, "calls": [call for call in harness.calls if call[0] != "by_meta"], "logs": list(logs)}, current)
            steps.append({**raw, **json.loads(json.dumps(shown, ensure_ascii=False, default=str)),
                          "changed": {name: tables[name]["rows"] for name in FLOW_TABLES if current[name] != previous[name]}})
            previous = current
        runtime_stop_state._system_event.clear()  # noqa: SLF001
        if harness.batches or "out of range" in json.dumps(steps):
            unused.append([scenario["name"], len(harness.batches), [[step["op"], [call[:5] for call in step["calls"] if call[0] in ("search", "batch")]] for step in steps]])
        scenarios.append({**{key: value for key, value in scenario.items() if key != "steps"}, "before": before, "steps": steps})
    assert not unused, "下载脚本数不符：" + "\n".join(json.dumps(item, ensure_ascii=False, default=str) for item in unused)
    columns = {name: value["columns"] for name, value in snapshot().items()}
    harness.close()
    return {"start": execution.START, "media": FLOW_MEDIA, "by_meta": {"Night Train": search.fields(runtime.media(TV))}, "policy": base.POLICY, "app_domain": create.APP_DOMAIN, "columns": columns, "scenarios": scenarios}


CHILDREN = {"scan": child_scan, "api": child_api, "flow": child_flow}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t82")
    parser.add_argument("--only", choices=sorted(CHILDREN))
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        os.environ["TZ"] = search.TZ
        time.tzset()
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def write(mode: str, data: dict[str, Any], items: dict[str, int]) -> None:
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{mode}.json").write_text(search.dump({"meta": meta, **data}), encoding="utf-8")
        print(f"{mode}：{items}")

    def run(mode: str) -> Any:
        return base.site._with_database(args.pg_url, args.pg_prefix, lambda url, env: base.transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))

    base.transfer.__file__ = os.path.abspath(__file__)
    modes = [args.only] if args.only else list(CHILDREN)
    if "scan" in modes:
        data = transfer._run_child("scan", python_repo)  # noqa: SLF001
        steps = [step["result"] for case in data["scans"] for step in case["rounds"]]
        write("scan", data, {"scans": len(data["scans"]), "rounds": len(steps), "checkpoints": sum(len(step["checkpoints"]) for step in steps),
                             "batches": sum(len(step["batches"]) for step in steps)})
    if "flow" in modes:
        data = run("flow")
        write("flow", data, {"scenarios": len(data["scenarios"]), "steps": sum(len(case["steps"]) for case in data["scenarios"])})
    if "api" in modes:
        data = run("api")
        write("api", data, {"scenarios": len(data["scenarios"]), "exchanges": sum(len(case["exchanges"]) for case in data["scenarios"])})
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
