#!/usr/bin/env python3
"""
从 Python 版导出订阅逐页搜索契约（工单 #82）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连数据库、不访问网络：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_search_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_search

输出 ``scan.json``：在真实 ``SearchChain`` 上运行真实 ``SearchScan``。每个场景由若干轮执行组成，后一轮从前一轮的检查点恢复；
站点应答、预算、识别、下载提交、下载冷却、租约与时钟是按场景应答的替身（站点部分与 ``export_search_contract.py`` 相同）。
每轮记录全部调用、每次写入的检查点、提交的批次、推迟与失败、进度摘要和日志。站点、作品与资源都是合成的。
"""

from __future__ import annotations

import argparse
import dataclasses
import importlib.util
import json
import os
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

    def restore(_name: str, *, site: Any, record: Any, allow_missing: bool) -> Any:
        torrent = runtime.context.TorrentInfo()
        torrent.from_dict(record)
        return torrent

    chain.run_module = restore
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


CHILDREN = {"scan": child_scan}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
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
    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    data = transfer._run_child("scan", python_repo)  # noqa: SLF001
    items = {"scans": len(data["scans"]), "rounds": sum(len(case["rounds"]) for case in data["scans"]),
             "checkpoints": sum(len(step["result"]["checkpoints"]) for case in data["scans"] for step in case["rounds"]),
             "batches": sum(len(step["result"]["batches"]) for case in data["scans"] for step in case["rounds"])}
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
    (output / "scan.json").write_text(search.dump({"meta": meta, **data}), encoding="utf-8")
    print(f"scan：{items}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
