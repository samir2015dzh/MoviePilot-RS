#!/usr/bin/env python3
"""
从 Python 版导出订阅刷新与匹配契约（工单 #81）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_refresh_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_refresh \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``schedule.json``：真实 ``RefreshPolicy`` 与 ``RefreshSchedule``。``slots`` 为各时区（含夏令时切换日）的每日时间片；``runs``
  为按次序执行的排程操作（到期、完成、匹配窗口、经快照重建），每步记录返回值与执行后的快照，含按固定种子生成的多日模拟。
- ``rules.json``：候选路由、外部识别前的裁剪、识别词是否需要重新识别、媒体身份复核、订阅站点范围与附加筛选参数。
- ``match.json``：在一次性 PostgreSQL 库上执行真实 ``SubscribeChain`` 的 ``match`` 与 ``refresh``（手动、站点订阅与按时间片的
  自动刷新）。订阅与活动仓储、准入、完成判定、优先级规则都是真实实现；识别、媒体库、下载链与站点抓取换成按场景返回并记录
  调用的替身，线程池换成立即执行。每步记录异常与调用（含进度）、排程快照，场景结束记录四张表全部列的 ``::text`` 原文。
- ``api.json``：用 ``TestClient`` 调用 ``GET|POST /subscribe/refresh``，``x-contract-user`` 指定主体。

带 ``deviation`` 的场景是 Rust 有意不照搬的行为，文件里保留 Python 的结果作对照。时钟、随机标识与其余替身的写法同
``export_subscribe_completion_contract.py``。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import random
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_refresh_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


completion = _load("export_subscribe_completion_contract")
create, base, site, transfer = completion.create, completion.base, completion.site, completion.transfer
sub, tmdb, seasons = create.sub, create.tmdb, create.seasons
MOVIE, TV, ADMIN = base.MOVIE, base.TV, base.ADMIN
SHOW, FILM, OTHER, THIRD = "themoviedb:100", "themoviedb:200", "themoviedb:210", "themoviedb:110"

MEDIA: dict[str, dict[str, Any]] = {
    SHOW: tmdb("100", "剧甲", TV, seasons=seasons(s0=3, s1=12, s2=8)),
    "themoviedb:100@g1": tmdb("100", "剧甲", TV, seasons=seasons(s1=6), episode_group="g1"),
    THIRD: tmdb("110", "剧丙", TV, year="2023", seasons=seasons(s1=4)),
    FILM: tmdb("200", "电影甲", MOVIE),
    OTHER: tmdb("210", "电影甲", MOVIE),
    "themoviedb:300": tmdb("300", "剧甲", TV, year="2010", seasons=seasons(s1=12)),
    "douban:35": {**tmdb("35", "剧乙", TV, seasons=seasons(s1=3)), "media_source": "douban", "year": "2025"},
}
# 剧丙、电影乙不在表里，识别不到作品
BY_TITLE = {"剧甲": SHOW, "电影甲": FILM, "剧乙": "douban:35", "同名剧": "themoviedb:300", "Show A": SHOW}


# ---------------------------------------------------------------------------
# 样例：排程
# ---------------------------------------------------------------------------
SEED = "0123456789abcdef0123456789abcdef"
SLOT_CASES = [
    ("Asia/Shanghai", "2026-12-10", {}), ("UTC", "2026-01-01", {}), ("Asia/Kolkata", "2026-02-28", {}),
    ("America/New_York", "2026-03-07", {}), ("America/New_York", "2026-03-08", {}), ("America/New_York", "2026-10-31", {}),
    ("America/New_York", "2026-11-01", {}), ("Europe/London", "2026-03-28", {}), ("Australia/Lord_Howe", "2026-04-04", {}),
    ("Asia/Shanghai", "2026-12-10", {"daily_count": 5, "night_count": 0}), ("Asia/Shanghai", "2026-12-10", {"daily_count": 3, "night_count": 3}),
]


def snapshot(sites: dict[str, Any], **cols: Any) -> dict[str, Any]:
    return {"version": 1, "seed": SEED, "needs_match": False, "match_after": 0, "sites": sites, **cols}


def damaged_snapshots() -> list[Any]:
    good = {"slot": 1.5, "next_due": 2, "failures": 1, "last_attempt": 3, "last_success": 4}
    return [
        snapshot({"1": good, "2": {}, "3": {"slot": -1}, "4": {"unknown": 1}, "5": None, "6": [1], "x": good, " 7 ": good, "8": {"slot": "1"}}),
        snapshot({}, needs_match=1, match_after=-5), snapshot({}, needs_match=True, match_after=12.5), snapshot({}, match_after="x"),
        snapshot({}, match_after=None), snapshot([1, 2]), {**snapshot({}), "sites": None},
    ]


def schedule_runs() -> list[dict[str, Any]]:
    """固定样例之外，按固定种子模拟多日运行：随机推进时间、完成到期站点并偶尔重启。"""
    ok, down = {"status": "success", "attempted": True}, {"status": "failed", "attempted": True}
    noon = 1796875200  # 2026-12-10 12:00:00+08:00
    fixed = [
        {"name": "first_check_is_spread", "tz": "Asia/Shanghai", "ops": [
            ["due", [1, 2, 3], noon], ["due", [1, 2, 3], noon + 299], ["finish", 1, noon + 299, ok, noon + 301], ["due", [1, 2, 3], noon + 301],
            ["due", [2], noon + 400], ["due", [1, 2], noon + 401]]},
        {"name": "failures_back_off", "tz": "Asia/Shanghai", "ops": [["due", [1], noon]] + [
            op for index in range(8) for op in (["finish", 1, noon + index * 9000, down, noon + index * 9000 + 30],
                                               ["due", [1], noon + index * 9000 + 7000])]
            + [["finish", 1, noon + 90000, ok, noon + 90001], ["due", [1], noon + 90002]]},
        {"name": "deferred_keeps_the_slot", "tz": "Asia/Shanghai", "ops": [
            ["due", [1], noon], ["finish", 1, noon + 300, {"status": "deferred", "attempted": False, "retry_after": 60}, noon + 300],
            ["due", [1], noon + 359], ["due", [1], noon + 360], ["finish", 1, noon + 360, {"status": "deferred", "attempted": True, "retry_after": 90.5}, noon + 361],
            ["due", [1], noon + 1560], ["finish", 1, noon + 1560, {"status": "deferred", "attempted": True, "retry_after": 5000}, noon + 1561],
            ["finish", 1, noon + 7000, {"status": "skipped", "attempted": False}, noon + 7000], ["finish", 1, noon + 7100, {"status": "blocked"}, noon + 7100],
            ["finish", 1, noon + 7200, {"attempted": True, "retry_after": 100000}, noon + 7205]]},
        {"name": "match_window", "tz": "Asia/Shanghai", "ops": [
            ["matching_due", noon], ["due", [1, 2], noon], ["finish", 1, noon + 300, ok, noon + 301], ["matching_due", noon + 301], ["matched", noon + 302],
            ["matching_due", noon + 303], ["finish", 2, noon + 303, down, noon + 310], ["matching_due", noon + 601.999], ["restart"], ["matching_due", noon + 602]]},
        {"name": "long_downtime", "tz": "Asia/Shanghai", "ops": [
            ["due", [1], noon], ["finish", 1, noon + 300, ok, noon + 301], ["restart"], ["due", [1], noon + 5 * 86400], ["finish", 1, noon + 5 * 86400, ok, noon + 5 * 86400 + 5],
            ["due", [1], noon + 5 * 86400 + 6]]},
    ]
    rng = random.Random(81)
    for tz, start in (("Asia/Shanghai", noon), ("America/New_York", 1772866800), ("Europe/London", 1792882800)):
        now, ops, sites = float(start), [["due", [1, 2, 7], start]], [1, 2, 7]
        for _ in range(130):
            now += rng.choice([30, 60, 300, 900, 1800, 3600.25, 14400])
            kind = rng.choice(["due", "due", "finish", "finish", "match", "restart"])
            if kind == "due":
                ops.append(["due", sorted(sites), now])
            elif kind == "finish":
                status = rng.choice(["success", "success", "failed", "timeout", "deferred"])
                fact = {"status": status, "attempted": status != "deferred" or rng.random() < 0.5, "retry_after": rng.choice([0, 60, 75.5, 4000])}
                ops.append(["finish", rng.choice(sites), now, fact, now + rng.choice([0, 1.5, 40])])
            elif kind == "match":
                ops += [["matching_due", now], ["matched", now]]
            else:
                ops.append(["restart"])
            ops.append(["window", rng.choice(sites), now])
        fixed.append({"name": f"simulation {tz}", "tz": tz, "ops": ops})
    return fixed


def child_schedule(payload_: dict[str, Any]) -> dict[str, Any]:
    sys.path.insert(0, payload_["python_repo"])
    from datetime import datetime, timezone  # noqa: PLC0415
    from zoneinfo import ZoneInfo  # noqa: PLC0415

    from app.application.subscription.refresh import RefreshPolicy, RefreshSchedule  # noqa: PLC0415

    def at(value: float) -> Any:
        return datetime.fromtimestamp(value, timezone.utc)

    slots = []
    for tz, day, policy in SLOT_CASES:
        for site_id in (1, 42):
            anchor = datetime.fromisoformat(f"{day}T15:30:00").replace(tzinfo=ZoneInfo(tz))
            found = RefreshPolicy(timezone_name=tz, **policy).slots(anchor, SEED, site_id)
            slots.append({"tz": tz, "day": day, "policy": policy, "site_id": site_id, "slots": [slot.timestamp() for slot in found]})
    restored = []
    for raw in damaged_snapshots():
        schedule = RefreshSchedule(RefreshPolicy(), raw)
        restored.append({"snapshot": raw, "restored": schedule.snapshot(), "next_due": schedule.next_due()})
    runs = []
    for run in schedule_runs():
        policy = RefreshPolicy(timezone_name=run["tz"])
        schedule = RefreshSchedule(policy, snapshot({}))
        steps = []
        for op in run["ops"]:
            name, args = op[0], op[1:]
            result: Any = None
            if name == "due":
                result = schedule.due(args[0], at(args[1]))
            elif name == "finish":
                schedule.finish(args[0], at(args[1]), args[2], at(args[3]))
            elif name == "matching_due":
                result = schedule.matching_due(at(args[0]))
            elif name == "matched":
                schedule.matched(at(args[0]))
            elif name == "window":
                result = list(schedule.window(args[0], at(args[1])))
            else:
                schedule = RefreshSchedule(policy, json.loads(json.dumps(schedule.snapshot())))
            steps.append({"op": op, "result": result, "snapshot": schedule.snapshot(), "next_due": schedule.next_due()})
        runs.append({"name": run["name"], "tz": run["tz"], "steps": steps})
    return {"seed": SEED, "slots": slots, "restored": restored, "runs": runs}


# ---------------------------------------------------------------------------
# 样例：匹配
# ---------------------------------------------------------------------------
SITES = [{"id": 1, "name": "甲站", "domain": "a.example"}, {"id": 2, "name": "乙站", "domain": "b.example"}, {"id": 3, "name": "丙站", "domain": "c.example"}]
RULE_GROUPS = [
    {"name": "清晰度", "rule_string": "4K > 1080P", "media_type": "", "category": ""},
    {"name": "只要4K", "rule_string": "4K", "media_type": "", "category": ""},
    {"name": "倒序", "rule_string": "720P > 1080P > 4K", "media_type": "", "category": ""},
    {"name": "仅电影", "rule_string": "4K", "media_type": MOVIE, "category": ""},
]
SMALL = {"total_episode": 4, "lack_episode": 4, "manual_total_episode": 1}


def candidate(title: str, media: str | None = None, site_id: int = 1, *, fails: int = 0, source: str | None = None, **torrent: Any) -> dict[str, Any]:
    """一个共享候选：``media`` 为缓存里已识别的作品，``fails`` 为已识别失败的次数，``source`` 覆盖匹配来源。"""
    name = next(s["name"] for s in SITES if s["id"] == site_id)
    return {"torrent": {"site": site_id, "site_name": name, "title": title, **torrent}, "media": media, "fails": fails, "source": source}


def pool(*candidates: dict[str, Any]) -> list[Any]:
    """按站点域名分组，保持次序。"""
    groups: dict[str, list[Any]] = {}
    for item in candidates:
        domain = next(s["domain"] for s in SITES if s["id"] == item["torrent"]["site"])
        groups.setdefault(domain, []).append(item)
    return [[domain, items] for domain, items in groups.items()]


def fact(site_id: int, status: str = "success", **cols: Any) -> dict[str, Any]:
    return {"id": site_id, "name": SITES[site_id - 1]["name"], "status": status, "attempted": True, "retry_after": 60.0,
            "candidates": 1, "new_candidates": 1, "seconds": 0.5, **cols}


def match(*candidates: dict[str, Any], facts: tuple[Any, ...] = (), **args: Any) -> dict[str, Any]:
    return {"op": "match", "args": {"candidates": pool(*candidates), "site_facts": list(facts), "source": "automatic", "mtype": None, **args}}


def refresh(mode: str = "spider", **args: Any) -> dict[str, Any]:
    return {"op": "refresh", "args": {"mode": mode, "mtype": None, "source": "manual", "scheduled": False, **args}}


def poll(now: float, **args: Any) -> dict[str, Any]:
    return refresh(scheduled=True, source="automatic", now=now, **args)


def begin(*subscribes: dict[str, Any], **config: Any) -> dict[str, Any]:
    """清空站点与系统配置后写入场景数据；``config`` 同时供两侧读取。"""
    config = {"UserFilterRuleGroups": RULE_GROUPS, **config}
    items = ", ".join("('{}', '{}'::json)".format(key, json.dumps(value, ensure_ascii=False).replace("'", "''")) for key, value in config.items())
    seed = ["DELETE FROM site", "DELETE FROM systemconfig", f"INSERT INTO systemconfig (key, value) VALUES {items}"]
    seed += site._rows_sql("site", [{**s, "url": f"https://{s['domain']}/", "pri": s["id"], "is_active": True} for s in SITES])  # noqa: SLF001
    rows = [{"activity_key": f"key-{s['id']}", **s} for s in subscribes]
    return {"seed": seed + (create.rows(*rows) if rows else []), "config": config}


def take(*indexes: int, **script: Any) -> dict[str, Any]:
    return {"take": list(indexes), **script}


def left(episodes: list[int], total: int = 4) -> list[Any]:
    return completion.left(episodes, total=total)


def match_scenarios() -> list[dict[str, Any]]:
    show, film = sub(1, "剧甲", "100", **SMALL), sub(2, "电影甲", "200", MOVIE, year="2024")
    third = sub(3, "剧丙", "110", **SMALL)
    record = completion.record
    ctx = completion.ctx
    return [
        {"name": "no_candidates", **begin(show, film, sub(4, "剧乙", "35", state="S"), sub(5, "剧丙", "110", state="P")), "steps": [
            match(facts=(fact(1, candidates=0), fact(2, "failed"))), match(mtype=MOVIE, source="manual")]},
        {"name": "no_subscriptions", **begin(sub(1, "剧甲", "100", state="S")), "steps": [match(candidate("剧甲 S01E01"))]},
        {"name": "episodes", **begin(show), "library": {SHOW: {"1": [1, 2]}}, "batches": [take(0, lefts=left([4]))], "steps": [match(
            candidate("剧甲 S01E03 1080p", SHOW), candidate("剧甲 S01E01 1080p", SHOW), candidate("剧甲 S01 1080p", SHOW), candidate("剧甲 S02E03 1080p", SHOW),
            candidate("剧甲 S01-S02 1080p", SHOW), candidate("剧甲 E04 1080p", SHOW, 2), candidate("剧甲 S01E02-E03 1080p", SHOW, 2),
            candidate("同名剧 S01E03", "themoviedb:300"), candidate("剧甲 2024 1080p", FILM), candidate("剧丙 S01E03"),
            facts=(fact(1), fact(2)))]},
        {"name": "second_season", **begin({**show, "season": 2}), "batches": [take(0)], "steps": [match(
            candidate("剧甲 S02E03", SHOW), candidate("剧甲 E03", SHOW), candidate("剧甲 S01E03", SHOW), candidate("剧甲 第二季 第4集", SHOW))]},
        {"name": "satisfied_by_library", **begin(show), "library": {SHOW: {"1": [1, 2, 3, 4]}}, "steps": [match(candidate("剧甲 S01E03", SHOW))]},
        {"name": "library_failure_is_isolated", **begin(show, film), "library": {SHOW: "fail"}, "batches": [take(0)], "steps": [match(
            candidate("剧甲 S01E03", SHOW), candidate("电影甲 2024 1080p", FILM))]},
        {"name": "download_failure_is_isolated", **begin(show, film), "batches": [{"error": True, "take": []}, take(0)], "steps": [match(
            candidate("剧甲 S01E03", SHOW), candidate("电影甲 2024 1080p", FILM))]},
        {"name": "movie_identity", **begin(film), "batches": [take(0, lefts=[])], "steps": [match(
            candidate("电影甲 2024 1080p", FILM), candidate("电影甲 2024 720p", OTHER), candidate("电影甲 2024 2160p"), candidate("电影甲 2024 480p", FILM, source="unknown"))]},
        {"name": "identified_by_title", **begin(third), "batches": [take(0)], "steps": [match(
            candidate("剧丙 S01E01"), candidate("剧丙 S01E02", fails=2), candidate("剧丙 S01E03", fails=3), candidate("剧丁 S01E01"),
            candidate("Third Show S01E04", description="第三部剧 / 别的说明"), candidate("剧丙 2024 1080p"))], "names": ["第三部剧"]},
        {"name": "recognition", **begin(sub(1, "剧甲", "999", **SMALL), sub(2, "系列片", "400", "系列"), sub(3, "剧甲", "998", **SMALL), {**film, "id": 4}),
         "media": {"themoviedb:998": "error"}, "batches": [take(0)], "steps": [match(
             candidate("剧甲 S01E01"), candidate("电影甲 2024 1080p"), candidate("系列片 2024"))]},
        {"name": "custom_words", **begin(
            {**show, "custom_words": "某剧 => 剧甲\n电视台 => "}, {**sub(2, "剧丙", "110", **SMALL), "custom_words": "@global\n别名 => 剧丙"}), "batches": [take(0, 1), take(0)],
         "steps": [match(candidate("某剧 S01E01 1080p"), candidate("电视台 某剧 S01E02 1080p", "themoviedb:300"), candidate("剧甲 S01E03 1080p", SHOW),
                         candidate("别名 S01E04", description="说明"), candidate("无关 S01E01", FILM))]},
        {"name": "episode_group", **begin({**show, "episode_group": "g1", "custom_words": "某剧 => 剧甲"}), "batches": [take(0)], "steps": [match(
            candidate("某剧 S01E01"), candidate("剧甲 S01E02", SHOW))]},
        {"name": "best_version_tv", **begin({**show, "best_version": 1, "note": [1, 2], "episode_priority": {"1": 99, "2": 100}, "lack_episode": 2}, BestVersionFilterRuleGroups=["清晰度"]),
         "batches": [take(0)], "steps": [match(
             candidate("剧甲 S01E01 2160p", SHOW), candidate("剧甲 S01E01 1080p", SHOW), candidate("剧甲 S01E02 2160p", SHOW), candidate("剧甲 S01E09 2160p", SHOW),
             candidate("剧甲 S01 2160p", SHOW), candidate("剧甲 S01E03 720p", SHOW))]},
        {"name": "best_version_full", **begin({**show, "best_version": 1, "best_version_full": 1, "current_priority": 99}, BestVersionFilterRuleGroups=["清晰度"]),
         "batches": [take(0)], "steps": [match(
             candidate("剧甲 S01 2160p", SHOW), candidate("剧甲 S01 1080p", SHOW), candidate("剧甲 S01E01-E04 2160p", SHOW), candidate("剧甲 S01E01 2160p", SHOW))]},
        {"name": "best_version_movie", **begin({**film, "best_version": 1, "current_priority": 99}, BestVersionFilterRuleGroups=["清晰度"]), "batches": [take(0, lefts=[])],
         "steps": [match(candidate("电影甲 2024 2160p", FILM), candidate("电影甲 2024 1080p", FILM), candidate("电影甲 2024 720p", FILM))]},
        {"name": "filters", **begin({**show, "include": "WEB", "resolution": "4K"}, SubscribeDefaultParams={"include": "BluRay", "exclude": "枪版", "min_seeders": 100, "tv_size": "1-2"},
                                    SubscribeFilterRuleGroups=["清晰度"]), "batches": [take(0)], "steps": [match(
             candidate("剧甲 S01E01 2160p WEB-DL", SHOW, size=5e9, seeders=1), candidate("剧甲 S01E02 1080p WEB-DL", SHOW), candidate("剧甲 S01E03 2160p BluRay", SHOW),
             candidate("剧甲 S01E04 2160p WEB-DL 枪版", SHOW))]},
        {"name": "own_rule_groups", **begin({**show, "filter_groups": ["只要4K", "仅电影"]}, SubscribeFilterRuleGroups=["清晰度"]), "batches": [take(0)], "steps": [match(
            candidate("剧甲 S01E01 2160p", SHOW), candidate("剧甲 S01E02 1080p", SHOW))]},
        {"name": "priorities_do_not_leak", "deviation": "Python 各订阅共用候选对象，前一条订阅的规则优先级会留给没有规则组的下一条；Rust 每条订阅用自己的副本",
         **begin({**film, "id": 1, "filter_groups": ["倒序"]}, {**film, "id": 2, "best_version": 1, "current_priority": 98}), "batches": [take(), take()],
         "steps": [match(candidate("电影甲 2024 1080p", FILM), candidate("电影甲 2024 720p", FILM))]},
        {"name": "default_sites", **begin(show, {**film, "sites": [3]}, RssSites=[1, 2]), "batches": [take(0), take()], "steps": [match(
            candidate("剧甲 S01E01", SHOW, 1), candidate("剧甲 S01E02", SHOW, 3), candidate("电影甲 2024 1080p", FILM, 3), candidate("电影甲 2024 720p", FILM, 2))]},
        {"name": "own_sites", **begin({**show, "sites": [2, 3]}, {**film, "sites": [1, 3]}, {**third, "sites": [99]}, RssSites=[1, 2]), "batches": [take(0), take(0), take()],
         "steps": [match(candidate("剧甲 S01E01", SHOW, 1), candidate("剧甲 S01E02", SHOW, 2), candidate("剧甲 S01E03", SHOW, 3), candidate("电影甲 2024 1080p", FILM, 1),
                         candidate("电影甲 2024 720p", FILM, 3), candidate("剧丙 S01E01", THIRD, 1))]},
        {"name": "category", **begin({**show, "media_category_id": base.POLICY["categories"][0]["id"]}, {**third, "media_category": "不存在/分类"}), "batches": [take(0), take(0)],
         "steps": [match(candidate("剧甲 S01E01", SHOW), candidate("剧丙 S01E01", THIRD))]},
        {"name": "pending_download_reloads", **begin(show), "confirmed": [record("k1", 1, ctx("剧甲 S01E01"), episodes=[1], media_type=TV, season=1)], "library": {SHOW: {"1": [1]}}, "batches": [take(0)],
         "steps": [match(candidate("剧甲 S01E02", SHOW))]},
        {"name": "pending_download_completes", **begin({**film, "id": 1}), "confirmed": [record("k1", 1, ctx("电影甲 2024", FILM, kind=MOVIE), FILM, media_type=MOVIE)],
         "steps": [match(candidate("电影甲 2024 1080p", FILM))]},
        {"name": "admission_conflict", **begin(show, film), "batches": [take(0)], "steps": [match(
            candidate("剧甲 S01E01", SHOW), candidate("电影甲 2024 1080p", FILM), held=[1])]},
        {"name": "media_type", **begin(show, film), "batches": [take(0)], "steps": [match(
            candidate("剧甲 S01E01", SHOW), candidate("电影甲 2024 1080p", FILM), mtype=MOVIE, source="manual")]},
        {"name": "stopped_between_subscriptions", **begin(show, film), "batches": [take(0)], "steps": [match(
            candidate("剧甲 S01E01", SHOW), candidate("电影甲 2024 1080p", FILM), stop_at="已检查订阅（1/2）")]},
        {"name": "stopped_inside_a_subscription", **begin(show, film), "steps": [match(
            candidate("剧甲 S01E01", SHOW), candidate("电影甲 2024 1080p", FILM), stop_at="正在检查订阅（1/2）")]},
        {"name": "nothing_routed", **begin(show), "steps": [match(candidate("电影甲 2024 1080p", FILM), candidate("剧甲 S03E01", SHOW))]},
    ]


def refresh_scenarios() -> list[dict[str, Any]]:
    show, film = sub(1, "剧甲", "100", **SMALL), sub(2, "电影甲", "200", MOVIE, year="2024")
    both = {"1": {"fact": fact(1), "candidates": [candidate("剧甲 S01E01", SHOW)]}, "2": {"fact": fact(2), "candidates": [candidate("电影甲 2024 1080p", FILM, 2)]},
            "3": {"fact": fact(3, candidates=0), "candidates": []}}
    noon = 1796875200.0  # 2026-12-10 12:00:00+08:00
    due = {"slot": 0, "next_due": noon - 60, "failures": 0, "last_attempt": 0, "last_success": 0}
    ready = snapshot({"1": due, "2": {**due, "next_due": noon - 120}, "3": {**due, "next_due": noon + 86400}})
    return [
        {"name": "manual", **begin(show, film), "resources": both, "batches": [take(0), take(0)], "steps": [refresh()]},
        {"name": "manual_selected_sites", **begin({**show, "sites": [2]}, {**film, "sites": [1]}, RssSites=[1, 2]), "resources": both, "steps": [
            refresh(mtype=TV), refresh("rss", mtype="音乐")]},
        {"name": "nothing_to_refresh", **begin(sub(1, "剧甲", "100", state="S"), sub(2, "电影甲", "200", MOVIE, state="N")), "resources": both, "steps": [refresh(), poll(noon)]},
        {"name": "rss_schedule", **begin(show, RssSites=[1]), "resources": both, "batches": [take(0)], "steps": [refresh("rss", source="automatic", scheduled=True)]},
        {"name": "no_sites", **begin(show), "indexers": [], "resources": {}, "steps": [refresh()]},
        {"name": "site_failure", "deviation": "Python 任一站点出错就放弃整轮；Rust 只跳过出错的站点，其余照常匹配",
         **begin(show, film), "resources": {**both, "1": "error"}, "batches": [take(0)], "steps": [refresh()]},
        {"name": "every_site_fails", **begin({**show, "sites": [1]}, sub(3, "剧丙", "110", state="S")), "resources": {"1": "error"}, "steps": [refresh()],
         "deviation": "活动里的站点结果：Python 出错的站点没有记录，Rust 记为失败"},
        {"name": "poll_due_sites", **begin(show, film), "resources": both, "batches": [take(0), take(0)], "schedule": ready, "steps": [
            poll(noon), poll(noon + 30), poll(noon + 1230)]},
        {"name": "poll_new_sites", **begin(show), "resources": both, "schedule": snapshot({}), "batches": [take(0)] * 3, "steps": [poll(noon), poll(noon + 120), poll(noon + 299), poll(noon + 600)]},
        {"name": "poll_site_failure", **begin(film), "resources": {**both, "1": "error"}, "schedule": ready, "batches": [take(0)] * 2, "steps": [
            poll(noon), poll(noon + 600), poll(noon + 7200)]},
        {"name": "poll_deferred", **begin(film), "schedule": ready, "steps": [poll(noon), poll(noon + 61)], "resources": {
            "1": {"fact": fact(1, "deferred", attempted=False), "candidates": []}, "2": {"fact": fact(2, "deferred", retry_after=4000.0), "candidates": []}, "3": both["3"]}},
        {"name": "poll_restores_pending_match", **begin(film, sub(1, "剧甲", "100", state="S")), "resources": both, "batches": [take(0)],
         "schedule": {**ready, "needs_match": True, "match_after": noon + 100, "sites": {key: {**due, "next_due": noon + 86400} for key in "123"},
                      "pending_facts": [{**fact(2), "error": "x"}, {"id": "1", "status": "success"}, 5, {"id": 9, "status": "success"}, fact(1, "failed")]},
         "steps": [poll(noon), poll(noon + 100), poll(noon + 160)]},
        {"name": "poll_match_failure_keeps_the_intent", **begin(film), "resources": both, "candidates_error": True, "schedule": ready, "steps": [poll(noon)]},
        {"name": "poll_removed_site", **begin({**film, "sites": [2]}), "resources": both, "schedule": ready, "batches": [take(0)], "steps": [poll(noon)]},
    ]


API_REQUESTS = [
    {"method": method, "path": "/subscribe/refresh", "user": user, **extra}
    for method in ("GET", "POST") for user in ("admin", "user")
    for extra in ({}, {"query": {"type": TV}}, {"query": {"type": MOVIE}}, {"query": {"type": "tv"}}, {"query": {"type": ""}}, {"query": {"source": "automatic", "scheduled": "true"}})
]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class Harness(completion.Harness):
    """在完成判定的替身之上接回真实的匹配、刷新与活动，并替换站点抓取。"""

    def __init__(self, python_repo: str, db_url: str) -> None:  # noqa: C901, PLR0915
        super().__init__(python_repo, db_url)
        from concurrent.futures import Future  # noqa: PLC0415
        from datetime import datetime as real_datetime  # noqa: PLC0415
        from types import SimpleNamespace  # noqa: PLC0415

        import app.application.configuration as configuration  # noqa: PLC0415
        import app.chain.subscribe.match as match_module  # noqa: PLC0415
        import app.chain.subscribe.metadata as metadata_module  # noqa: PLC0415
        import app.chain.subscribe.poll as poll_module  # noqa: PLC0415
        import app.chain.subscribe.refresh as refresh_module  # noqa: PLC0415
        import app.chain.torrents as torrents_module  # noqa: PLC0415
        from app.application.subscription.activity import SubscriptionActivityService  # noqa: PLC0415
        from app.db.adapters.site import TransactionalSiteRepository  # noqa: PLC0415
        from app.db.adapters.subscriptionactivity import TransactionalSubscriptionActivityRepository  # noqa: PLC0415
        from app.domain.context import Context, TorrentInfo  # noqa: PLC0415
        from app.domain.metainfo import MetaInfo  # noqa: PLC0415
        from app.modules.filter import FilterModule  # noqa: PLC0415

        create.MEDIA.clear()
        create.MEDIA.update(MEDIA)
        create.BY_TITLE.clear()
        create.BY_TITLE.update(BY_TITLE)
        completion.MEDIA.clear()
        completion.MEDIA.update(MEDIA)
        _engine, _factory, _aengine, afactory = site._engines(db_url)  # noqa: SLF001
        calls, chain, outer = self.record, self.chain, self
        self.stop = SimpleNamespace(is_system_stopped=False)
        self.now, self.mode, self.cache = 0.0, "spider", None

        def config(key: Any, default: Any = None) -> Any:
            found = outer.scenario.get("config", {}).get(getattr(key, "value", key))
            return default if found is None else json.loads(json.dumps(found))

        service = SimpleNamespace(get=config)
        configuration.configure_system_config(service)
        for module in (match_module, self.modules.query, torrents_module):
            module.get_configured_system_config = lambda: service
        for module in (match_module, poll_module, refresh_module, torrents_module):
            module.runtime_stop_state = self.stop

        # 识别替身另加别名补充与分类收口
        class MediaChain(refresh_module.MediaChain):
            def supplement_media_info(self, media: Any) -> Any:
                calls("supplement", media.title)
                media.names = outer.scenario.get("names", [])
                return media

            def _finalize_recognition_result(self, media: Any, *, effective_override: Any) -> Any:
                calls("finalize", media.title, effective_override.category_id, list(effective_override.category_path), effective_override.source)
                return media

        for module in (match_module, metadata_module):
            module.MediaChain = MediaChain

        rules = FilterModule()
        rules.init_module()
        chain.filter_torrents = rules.filter_torrents
        chain.site_repository = TransactionalSiteRepository(sync_session=self.factory, async_session=afactory)
        chain.subscription_activity = SubscriptionActivityService(TransactionalSubscriptionActivityRepository(self.factory, afactory))
        chain.load_cache = lambda _name: json.loads(json.dumps(outer.cache))
        chain.save_cache = lambda snapshot_, _name, strict: setattr(outer, "cache", json.loads(json.dumps(snapshot_)))

        def build(spec: dict[str, Any]) -> Any:
            torrent = TorrentInfo(**spec["torrent"])
            media = self.media(spec["media"])
            if media:
                media.clear()
            source = spec["source"] or (spec["media"].partition(":")[0] if spec["media"] else "unknown")
            return Context(torrent_info=torrent, meta_info=MetaInfo(title=torrent.title, subtitle=torrent.description), media_info=media,
                           media_recognize_fail_count=spec["fails"], candidate_recognized=media is not None, match_source=source)

        self.build = build
        self.groups = lambda raw: {domain: [build(item) for item in items] for domain, items in raw}
        inner = self.FakeDownloadChain.batch_download

        def batch_download(self: Any, **kwargs: Any) -> Any:
            calls("contexts", [[c.torrent_info.title, c.torrent_info.pri_order, c.match_source, c.candidate_recognized, c.media_info_is_target,
                                str(c.media_info.media_source.value if hasattr(c.media_info.media_source, "value") else c.media_info.media_source),
                                c.media_info.media_id, c.media_info.episode_group] for c in kwargs["contexts"]])
            return inner(self, **kwargs)

        self.FakeDownloadChain.batch_download = batch_download

        class FakeTorrents(torrents_module.TorrentsChain):
            def __init__(self) -> None:
                self.runtime_config = SimpleNamespace(subscribe_mode=outer.mode)

            def refresh_indexers(self, sites: Any) -> Any:  # type: ignore[override]
                selected = sorted(sites) or config("RssSites") or []
                calls("indexers", sorted(sites))
                return [s for s in outer.scenario.get("indexers", SITES) if not selected or s["id"] in selected]

            def refresh_site(self, indexer: Any, stype: str = "spider") -> Any:
                calls("refresh_site", indexer["id"], stype)
                found = outer.scenario["resources"][str(indexer["id"])]
                if found == "error":
                    raise RuntimeError("https://a.example/rss?passkey=secret 请求超时")
                return indexer["domain"], [build(item) for item in found["candidates"]], {
                    key: found["fact"][key] for key in ("id", "name", "status", "attempted", "retry_after", "candidates", "new_candidates", "seconds")}

            def get_torrents(self, stype: Any = None) -> Any:  # noqa: ARG002
                calls("candidates")
                if outer.scenario.get("candidates_error"):
                    raise RuntimeError("缓存读取失败")
                found = {s["domain"]: outer.scenario["resources"][str(s["id"])] for s in SITES if str(s["id"]) in outer.scenario["resources"]}
                return {domain: [build(item) for item in item_["candidates"]] for domain, item_ in found.items() if item_ != "error"}

        refresh_module.TorrentsChain = poll_module.TorrentsChain = FakeTorrents

        class Pool:
            """提交后立即执行；结果与异常仍经 Future 返回。"""

            def submit(self, func: Any, *args: Any) -> Any:
                future: Any = Future()
                try:
                    future.set_result(func(*args))
                except Exception as error:  # noqa: BLE001
                    future.set_exception(error)
                return future

        class Clock(real_datetime):
            @classmethod
            def now(cls, tz: Any = None) -> Any:
                return real_datetime.fromtimestamp(outer.now, tz)

        poll_module.ThreadHelper = Pool
        poll_module.wait = lambda pending, **_: (list(pending), set())
        poll_module.datetime = Clock
        poll_module.record_metric = lambda *_, **__: None

    def begin(self, scenario: dict[str, Any]) -> None:
        super().begin(scenario)
        self.stop.is_system_stopped = False
        self.cache = self.scenario.get("schedule")

    def progress(self, stop_at: str | None) -> Any:
        def report(value: Any = None, text: Any = None, data: Any = None) -> None:
            self.record("progress", value, text, data)
            if stop_at and text.startswith(stop_at):
                self.stop.is_system_stopped = True

        return report


def child_match(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    chain = harness.chain
    import dataclasses  # noqa: PLC0415

    from app.application.configuration import get_chain_runtime_config_snapshot  # noqa: PLC0415

    def run_match(args: dict[str, Any]) -> None:
        admission = chain._subscription_execution_admission  # noqa: SLF001
        leases = [admission.try_acquire(subscription_id=sid, operation="search", ttl_seconds=60) for sid in args.get("held", [])]
        try:
            chain.match(harness.groups(args["candidates"]), harness.progress(args.get("stop_at")), mtype=args["mtype"],
                        site_facts=tuple(args["site_facts"]), source=args["source"])
        finally:
            for lease in leases:
                admission.release(lease)

    def run_refresh(args: dict[str, Any]) -> None:
        harness.now, harness.mode = args.get("now", 0.0), args["mode"]
        chain.runtime_config = dataclasses.replace(get_chain_runtime_config_snapshot(), subscribe_mode=args["mode"])
        chain.refresh(harness.progress(args.get("stop_at")), mtype=args["mtype"], source=args["source"], scheduled=args["scheduled"])

    scenarios = []
    for scenario in [*match_scenarios(), *refresh_scenarios()]:
        harness.begin(scenario)
        steps = []
        for raw in scenario["steps"]:
            step = base._sorted(raw)  # noqa: SLF001
            harness.calls = []
            outcome = None
            try:
                {"match": run_match, "refresh": run_refresh}[step["op"]](step["args"])
            except Exception as error:  # noqa: BLE001
                outcome = base._error(error)["error"]  # noqa: SLF001
            step.update(error=outcome, calls=harness.calls)
            if harness.cache is not None:
                step["schedule"] = harness.cache
            steps.append(step)
        steps, tables = harness.finish(steps)
        scenarios.append({**scenario, "steps": steps, "tables": tables, "unused_batches": len(harness.batches)})
    harness.close()
    return {"media": MEDIA, "by_title": BY_TITLE, "projections": {}, "policy": base.POLICY, "app_domain": create.APP_DOMAIN, "sites": SITES,
            "scenarios": scenarios}


def child_rules(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901
    harness = Harness(payload_["python_repo"], payload_["db_url"])
    from app.application.subscription.candidates import CandidateIndex  # noqa: PLC0415
    from app.application.subscription.contract import SubscriptionSnapshot  # noqa: PLC0415
    from app.chain.subscribe import match as match_module  # noqa: PLC0415
    from app.domain.context import TorrentInfo  # noqa: PLC0415
    from app.domain.meta.words import WordsMatcher  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo, clear_rust_parse_options_cache  # noqa: PLC0415

    titles = ["剧甲 S01E01", "剧甲 S02E01", "剧甲 S01-S03", "剧甲 E05", "剧甲 2024 1080p", "电影甲 2024 2160p", "Unknown", "剧甲 {[tmdbid=100;type=tv;s=1]} S01E01",
              "剧甲 {[tmdbid=300;type=tv]} S01E02", "电影甲 {[tmdbid=200;type=movie]} 2024", "剧甲 {[tmdbid=100;type=movie]} 2024"]
    specs = [candidate(title, media, site_id) for title in titles
             for media, site_id in ((None, 1), (SHOW, 2), (FILM, 1), ("themoviedb:300", 3))]
    subscribes = [
        {"type": TV, "season": 1, "media_source": "themoviedb", "media_id": "100"}, {"type": TV, "season": 2, "media_source": "themoviedb", "media_id": "100"},
        {"type": TV, "media_source": "themoviedb", "media_id": "300"}, {"type": MOVIE, "media_source": "themoviedb", "media_id": "200"},
        {"type": TV, "season": 1}, {"type": None, "media_source": "themoviedb", "media_id": "200"}, {"type": "系列", "media_source": "themoviedb", "media_id": "200"},
        {"type": TV, "season": 9, "media_source": "themoviedb", "media_id": "100", "custom_words": "甲 => 乙"},
        {"type": TV, "season": 0, "media_source": "themoviedb", "media_id": "100"},
    ]

    def make(cols: dict[str, Any]) -> Any:
        return SubscriptionSnapshot(id=1, name="样例", state="R", **cols)

    groups = pool(*specs)
    built = harness.groups(groups)
    index_of = {id(context): [domain, position] for domain, contexts in built.items() for position, context in enumerate(contexts)}
    index = CandidateIndex(built)
    routes = []
    for cols in subscribes:
        for domains, site_ids in ((None, None), (["a.example"], None), (None, [2, 3]), (["a.example", "b.example"], [2])):
            found = index.route_for_match(make(cols), domains=set(domains) if domains else None, site_ids=set(site_ids) if site_ids else None)
            routes.append({"subscribe": cols, "domains": domains or [], "sites": site_ids or [],
                           "routed": [index_of[id(c)] for contexts in found.values() for c in contexts]})
    selections = []
    for chosen in ([], [0], [1], [3], [0, 3], [4], [5], [6], [7, 0], [2]):
        found = match_module._recognition_candidates(built, [make(subscribes[i]) for i in chosen])  # noqa: SLF001
        selections.append({"subscribes": [subscribes[i] for i in chosen], "kept": [index_of[id(c)] for contexts in found.values() for c in contexts]})

    words = ["某剧 => 剧甲", "屏蔽词", "@global", "@global\n某剧 => 剧甲", "@global\n全局 => 剧乙", "全局 => 剧丙", "第 <> 集 >> EP+1", ""]
    harness_words = ["全局 => 剧甲"]
    from app.domain.meta.words import configure_custom_words_provider  # noqa: PLC0415

    reparse = []
    for shared in ([], harness_words):
        configure_custom_words_provider(lambda shared=shared: shared)
        clear_rust_parse_options_cache()  # 与配置变更时相同
        matcher = WordsMatcher()
        for title, subtitle in (("某剧 S01E01", None), ("全局 S01E01", None), ("剧甲 第3集", "某剧 说明"), ("剧甲 屏蔽词 S01E01", "全局"), ("无关 S01E01", "")):
            torrent = TorrentInfo(title=title, description=subtitle)
            meta = MetaInfo(title=title, subtitle=subtitle)
            for text in words:
                lines = text.split("\n")
                reparse.append({"shared": shared, "title": title, "subtitle": subtitle, "words": lines,
                                "org_string": meta.org_string, "reparse": match_module._should_reparse_torrent_meta(matcher, torrent, meta, lines)})  # noqa: SLF001
    configure_custom_words_provider(lambda: [])
    clear_rust_parse_options_cache()

    medias = [MEDIA[key] for key in (SHOW, FILM, OTHER, "themoviedb:300", "douban:35")] + [
        {"title": "剧甲", "type": TV}, {"title": "剧甲", "type": MOVIE, "media_source": "themoviedb", "media_id": "100"}, {"title": "剧甲", "type": "未知"}]
    same = []
    for target in medias:
        for known in medias:
            torrent = TorrentInfo(title="样例", site_name="甲站")
            found = match_module._reconcile_candidate_media(harness.media_info(target), harness.media_info(known), MetaInfo(title="样例"), torrent, None)  # noqa: SLF001
            same.append({"target": target, "candidate": known, "same": found is not None})

    chain = harness.chain
    scopes = []
    for defaults in (None, [], [1, 2], [3]):
        for sites in (None, [], [2, 1], [2, 9], [9]):
            harness.scenario = {"config": {"RssSites": defaults}}
            scopes.append({"defaults": defaults, "sites": sites, "scope": list(chain.get_sub_sites(make({"type": TV, "sites": sites})))})
    params = []
    rule = {"include": "默认", "exclude": "枪版", "quality": "WEB-DL", "resolution": "4K", "effect": "HDR", "tv_size": "1-2", "movie_size": "3", "min_seeders": 5, "min_seeders_time": 10}
    for defaults in (None, {}, rule):
        for cols in ({}, {"include": "自己", "quality": "BluRay"}, {"resolution": "1080p", "effect": "杜比", "exclude": ""}, {"quality": "自定义.*正则"}):
            harness.scenario = {"config": {"SubscribeDefaultParams": defaults}}
            params.append({"defaults": defaults, "subscribe": cols, "params": chain.get_params(make({"type": TV, **cols}))})
    harness.close()
    return {"media": MEDIA, "candidates": groups, "routes": routes, "selections": selections, "reparse": reparse, "same_media": same, "sites": scopes, "params": params}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    site._setup(payload_["python_repo"], {})  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import submaintenance  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = base.PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    started: list[Any] = []
    submaintenance.get_scheduler = lambda: SimpleNamespace(start=lambda job, **kwargs: started.append(["start", job, kwargs]))
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(submaintenance.router, prefix="/api/v1/subscribe")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    client = TestClient(app)
    exchanges = []
    for request in API_REQUESTS:
        started.clear()
        response = client.request(request["method"], "/api/v1" + request["path"], headers={"x-contract-user": request["user"]}, params=request.get("query"))
        exchanges.append({"request": request, "response": {"status": response.status_code, "json": response.json()}, "calls": list(started)})
    return {"principals": base.PRINCIPALS, "exchanges": exchanges}


CHILDREN = {"schedule": child_schedule, "rules": child_rules, "match": child_match, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t81")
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
    sizes = {
        "schedule": lambda d: {"slots": len(d["slots"]), "restored": len(d["restored"]), "steps": sum(len(r["steps"]) for r in d["runs"])},
        "rules": lambda d: {"cases": sum(len(d[name]) for name in ("routes", "selections", "reparse", "same_media", "sites", "params"))},
        "match": lambda d: {"scenarios": len(d["scenarios"]), "steps": sum(len(s["steps"]) for s in d["scenarios"])},
        "api": lambda d: {"exchanges": len(d["exchanges"])},
    }
    counts = []
    for mode, size in sizes.items():
        if mode in ("rules", "match"):
            document = site._with_database(args.pg_url, args.pg_prefix, lambda url, env, mode=mode: transfer._run_child(  # noqa: SLF001
                mode, python_repo, {"db_url": url}, env))
        else:
            document = transfer._run_child(mode, python_repo)  # noqa: SLF001
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "fixed_utc": base.FIXED_UTC, **size(document), "normalization": {  # noqa: SLF001
            "hex": "随机标识按在场景结束时各表中首次出现的次序写成 <hex:n>，不在表里的写成 <hex>"}})
        transfer._write(output / f"{mode}.json", {"meta": meta, **document})  # noqa: SLF001
        counts.append(f"{mode} {size(document)}")
    print(f"{'，'.join(counts)}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
