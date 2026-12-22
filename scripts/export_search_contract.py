#!/usr/bin/env python3
"""
从 Python 版导出多站点搜索契约（工单 #73）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连数据库、不访问网络：

    /path/to/MoviePilot/.venv/bin/python scripts/export_search_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/search

站点、作品、资源与配置都是合成的。输出：

- ``rules.json``：不涉及请求的规则。分页收集状态机（按固定种子随机生成的操作序列）、集号写法、关键词与缺集范围、
  站点关键词与选择、流控退避、跳过站点的提醒、标题匹配、同名消歧、规则组选择、目标集与删除站点后的搜索范围。
- ``flows.json``：真实 ``SearchChain`` 上的完整搜索（流式事件、订阅预算）、逐页识别与 ``SearchSources``。站点请求、媒体识别、
  配置、进度、预算与活动记录换成记录调用的替身；优先级规则走真实 ``FilterModule``。

并发数固定为 1，使调用与事件顺序确定；并发、取消与失败隔离由 Rust 侧测试覆盖。
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import os
import random
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_search_contract.py"
SCRIPTS = Path(__file__).resolve().parent
TZ = "Asia/Shanghai"
NOW = 1767322800  # 2026-01-02 11:00:00 +08:00


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


transfer = _load("export_transfer_api_contract")


def plain(value: Any) -> Any:
    """转成 JSON 可表示的形式：枚举取值、集合排序。"""
    if hasattr(value, "value") and type(value).__module__ != "builtins" and not isinstance(value, (int, float)):
        return value.value
    if isinstance(value, dict):
        return {str(plain(k)): plain(v) for k, v in value.items()}
    if isinstance(value, (set, frozenset)):
        return sorted(plain(v) for v in value)
    if isinstance(value, (list, tuple)):
        return [plain(v) for v in value]
    return value


# ---------------------------------------------------------------------------
# 合成数据
# ---------------------------------------------------------------------------
MOVIE = {"type": "电影", "title": "星海旅人", "original_title": "Star Voyager", "en_title": "Star Voyager", "year": "2024",
         "media_source": "themoviedb", "media_id": "101", "tmdb_id": 101, "imdb_id": "tt0000101", "names": ["星際旅人", "Le Voyageur"]}
TV = {"type": "电视剧", "title": "长夜列车", "original_title": "長夜列車", "en_title": "Night Train", "year": "2023",
      "media_source": "themoviedb", "media_id": "202", "tmdb_id": 202, "names": ["Night Train", "夜行列车"],
      "seasons": {1: list(range(1, 13)), 2: list(range(1, 11))}, "season_years": {1: "2023", 2: "2025"}, "number_of_seasons": 2}
OTHER_TV = {"type": "电视剧", "title": "夜行列车", "original_title": "Night Train", "year": "2010",
            "media_source": "themoviedb", "media_id": "303", "tmdb_id": 303, "names": ["Night Train"]}


def media_specs() -> list[dict[str, Any]]:
    return [
        MOVIE, TV, OTHER_TV,
        {**MOVIE, "year": None}, {**MOVIE, "names": []}, {**MOVIE, "title": "Up", "original_title": "Up", "names": ["飞屋"]},
        {**TV, "year": None}, {**TV, "year": None, "season_years": {}}, {**TV, "season": 2}, {**TV, "seasons": {}},
        {"type": "电视剧", "title": "Dream!", "names": ["The Dream", ""], "year": "2020", "media_source": "douban", "media_id": "9", "douban_id": "9"},
        {"type": "未知", "title": "星海旅人", "names": ["Star Voyager"], "year": "2024"},
        {"title": "长夜列车", "names": ["Night Train"]},
        {**MOVIE, "media_source": "imdb", "media_id": "tt0000101", "tmdb_id": None},
    ]


def torrent_specs() -> list[dict[str, Any]]:
    def t(title: str | None, description: str | None = None, **extra: Any) -> dict[str, Any]:
        return {"site": 1, "site_name": "站点一", "title": title, "description": description, **extra}

    return [
        t("Star.Voyager.2024.1080p.BluRay.x264-GRP", "星海旅人"), t("Star.Voyager.2025.1080p.WEB-DL-GRP"), t("Star.Voyager.2026.1080p.WEB-DL-GRP"),
        t("Star.Voyager.1080p.WEB-DL-GRP"), t("星海旅人.Star.Voyager.2024.2160p"), t("Voyager.2024.1080p"), t("Random.Movie.2024.1080p", "星海旅人 / 导演剪辑版"),
        t("Random.Movie.2024.1080p", "[星際旅人] 国语"), t("Random.Movie.2024.1080p", "Star Voyager|other"), t("Le.Voyageur.2024.720p"),
        t("Star.Voyager.S01E01.2024.1080p"), t("Star.Voyager.2024.1080p", None, category="电视剧"), t("Star.Voyager.2024.1080p", None, category="电影"),
        t("Night.Train.S01E03.1080p.WEB-DL-GRP"), t("Night.Train.2023.S01.1080p"), t("Night.Train.2025.S02E05.1080p"), t("Night.Train.2010.S01E01.720p"),
        t("Night.Train.S03E01.1080p"), t("Night.Train.S01E20.1080p"), t("Night.Train.S01E13-E14.1080p"), t("Night.Train.S01-S02.1080p"),
        t("长夜列车.第二季.第3集.1080p"), t("[字幕组] 夜行列车 - 05 [1080p]"), t("長夜列車 S02E11 2160p"), t("Night.Train.2024.1080p"), t("Night Train 2023 E100 1080p"),
        t("Something.Else.S01E01.1080p", "长夜列车 第1集"), t("Something.Else.S01E01.1080p", "Night Train"), t("Something.Else.S01E01.1080p", "夜行列车/别名"),
        t("Up.2009.1080p.BluRay"), t("Wake.Up.2024.1080p"), t("飞屋.2024.1080p"), t("The.Dream.S01E01.2020.1080p"), t("Dream.2020.S01.1080p"),
        t("Dream.!.S01E01.1080p"), t("", "星海旅人"), t(None, "星海旅人"), t("Star.Voyager.{[tmdbid=101;type=movie]}.2024"), t("Star.Voyager.{[tmdbid=999;type=movie]}.2024"),
        t("Night.Train.{[tmdbid=202;type=tv;s=1]}.S01E01"), t("Night.Train.{[tmdbid=202;type=movie]}.2023"),
        t("Whatever.2024", None, media_source="imdb", media_id="tt0000101"), t("Whatever.2024", None, media_source="imdb", media_id="tt999"),
        t("Whatever.2024", None, media_source="themoviedb", media_id="101"), t("Whatever.S01"),
    ]


class Runtime:
    """导入 Python 仓并换上替身。"""

    def __init__(self, payload: dict[str, Any]) -> None:
        sys.path.insert(0, payload["python_repo"])
        from datetime import datetime as real_datetime
        from types import ModuleType

        # 闭源资源包不在仓内，这里只需要类名。
        sites = ModuleType("app.application.site.sites")
        sites.SitesHelper = object  # type: ignore[attr-defined]
        sys.modules[sites.__name__] = sites

        import app.application.configuration as configuration
        import app.application.site.query as query
        from app.application.subscription import activity, sitebudget
        from app.application.torrent import download
        from app.chain import search as package
        from app.chain.search import execution, pagination, plan, provider, result, scan
        from app.domain import context, episode, metainfo
        from app.domain import search as domain
        from app.schemas.mediaserver import NotExistMediaInfo
        from app.schemas.types import MediaType

        self.configuration, self.activity, self.sitebudget, self.download = configuration, activity, sitebudget, download
        self.execution, self.pagination, self.plan, self.provider, self.result, self.scan = execution, pagination, plan, provider, result, scan
        self.SearchChain, self.context, self.episode, self.metainfo, self.domain = package.SearchChain, context, episode, metainfo, domain
        self.NotExist, self.MediaType = NotExistMediaInfo, MediaType
        self.values: dict[str, Any] = {}
        self.uploads: list[Any] = []
        self.settings = {"pages": 1, "limit": 3, "multiple": False, "threadpool": 1}
        self.cooldowns: dict[Any, float] = {}
        self.written: list[Any] = []

        def write(key: Any, value: Any) -> None:
            self.written.append([plain(key), json.loads(json.dumps(value))])
            self.values[plain(key)] = value

        configuration.configure_system_config(SimpleNamespace(
            get=lambda key, default=None: json.loads(json.dumps(self.values.get(plain(key)))), set=write))
        query.configure_site_query_service(SimpleNamespace(userdata_latest_sync=lambda: [
            SimpleNamespace(name=name, upload=upload) for name, upload in self.uploads]))
        snapshot = lambda: SimpleNamespace(search_resource_pages=self.settings["pages"], max_search_name_limit=self.settings["limit"])
        plan.get_chain_runtime_config_snapshot = pagination.get_chain_runtime_config_snapshot = snapshot
        provider.site_request_cooldown = lambda site: self.cooldowns.get(str(site.get("id")), 0.0)
        provider.time = SimpleNamespace(time=lambda: float(NOW), perf_counter=lambda: 0.0)

        class Frozen(real_datetime):
            @classmethod
            def now(cls, tz: Any = None) -> Any:
                return cls.fromtimestamp(NOW, tz)

        scan.datetime = Frozen

    def media(self, spec: dict[str, Any] | None) -> Any:
        if spec is None:
            return None
        fields = dict(spec)
        if fields.get("type"):
            fields["type"] = self.MediaType(fields["type"])
        return self.context.MediaInfo(**fields)

    def torrent(self, spec: dict[str, Any]) -> Any:
        return self.context.TorrentInfo(**spec)

    def meta(self, torrent: Any, words: list[str] | None = None) -> Any:
        return self.metainfo.MetaInfo(title=torrent.title or "", subtitle=torrent.description, custom_words=words)


def fields(item: Any) -> dict[str, Any]:
    """领域对象的非默认字段，供 Rust 侧重建。"""
    default = vars(type(item)())
    return {k: plain(v) for k, v in vars(item).items() if k in ("type", "title") or v != default.get(k)}


# ---------------------------------------------------------------------------
# 规则
# ---------------------------------------------------------------------------
def collection_cases(runtime: Runtime) -> list[dict[str, Any]]:
    domain = runtime.domain
    rng = random.Random(73)
    cases = []

    def state(collection: Any) -> dict[str, Any]:
        return {
            "sources": {key: {
                **{name: plain(getattr(cursor, name)) for name in (
                    "next_page", "exhausted", "failed", "seen", "closed", "found", "last_request_at", "refresh_pending", "head_refresh",
                    "last_page_signature", "matched_work", "unmatched_pages", "limit_reached")},
            } for key, cursor in collection.sources.items()},
            "remaining": plain(collection.remaining), "unreleased": plain(collection.unreleased()), "pending": plain(collection.pending),
            "released": dict(sorted(collection.released.items())), "fallback": plain(collection.fallback), "deferred": plain(collection.deferred),
            "first_pages_ready": collection.first_pages_ready(),
            "ready": [plain(collection.ready()), plain(collection.ready(full=True))],
            "active": [collection.active_sources(), collection.active_sources(full=True)],
        }

    for _ in range(100):
        targets = rng.choice([["movie"], ["1:season"], ["1:3", "1:4", "1:5"], ["1:9", "1:10", "2:1"], ["2:season", "1:7"]])
        limits = [rng.choice([None, None, 2, 3, 50]) for _ in range(rng.choice([1, 2, 2, 3]))]
        collection = domain.SearchCollection(set(targets), {
            f"{index}:k": domain.SearchSourceCursor(page_limit=limit) for index, limit in enumerate(limits)})
        steps, now = [], 1000.0
        stop_unmatched = rng.random() < 0.5
        never_match = rng.random() < 0.3
        last: dict[str, Any] = {}
        for _ in range(rng.randint(4, 12)):
            key = rng.choice(list(collection.sources))
            cursor = collection.sources[key]
            now += rng.choice([1, 10, 100, 1000])
            kind = rng.choices(["accept", "fail", "settle", "deepen", "defer"], [12, 1, 1, 1, 1])[0]
            step: dict[str, Any] = {"op": kind, "source": key, "now": now}
            if kind == "accept":
                page = cursor.page_to_request(now)
                if rng.random() < 0.04:
                    page += 1
                evidence = []
                for index in range(rng.choice([0, 1, 2, 3])):
                    roll = rng.random()
                    if roll < 0.1:
                        covered = None
                    elif never_match or roll < 0.4:
                        covered = []
                    else:
                        covered = sorted(rng.sample(targets, rng.randint(1, len(targets))))
                    latest = [["1", rng.randint(1, 12)]] if covered and rng.random() < 0.6 else []
                    evidence.append([f"r{page}-{index}-{rng.randint(0, 3)}", covered, latest])
                if key in last and rng.random() < 0.15:
                    evidence = last[key]
                last[key] = evidence
                items = [domain.SearchResourceEvidence(r, None if t is None else frozenset(t), tuple((s, e) for s, e in l)) for r, t, l in evidence]
                exhausted, matched = rng.random() < 0.12, not never_match and rng.random() < 0.1
                step.update(page=page, evidence=evidence, exhausted=exhausted, matched_work=matched, stop_unmatched=stop_unmatched)
                try:
                    cursor.accept_page(page=page, evidence=items, targets=collection.remaining, exhausted=exhausted, now=now,
                                       matched_work=matched, stop_unmatched=stop_unmatched)
                    collection.observe(items)
                    step["error"] = None
                except ValueError as error:
                    step["error"] = str(error)
            elif kind == "fail":
                cursor.cancel_head_refresh()
                cursor.failed = True
            else:
                chosen = rng.sample(targets, rng.randint(1, len(targets)))
                step["targets"] = chosen
                if kind == "settle":
                    collection.settle(set(chosen))
                elif kind == "deepen":
                    collection.deepen(set(chosen))
                else:
                    collection.deferred.update(chosen)
            step["state"] = state(collection)
            steps.append(step)
        cases.append({"targets": targets, "limits": limits, "steps": steps})
    return cases


def child_rules(payload: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload)
    provider, scan, TorrentHelper = runtime.provider, runtime.scan, runtime.download.TorrentHelper
    medias = [runtime.media(spec) for spec in media_specs()]
    torrents = [runtime.torrent(spec) for spec in torrent_specs()]
    metas = [runtime.meta(torrent) for torrent in torrents]
    out: dict[str, Any] = {"timezone": TZ, "now": NOW, "medias": [fields(m) for m in medias], "torrents": [fields(t) for t in torrents]}
    out["collection"] = collection_cases(runtime)
    number_lists = [[1], [3, 1, 2], [1, 2, 4, 5, 9], [10, 12, 14], [1, 1, 2], [100, 101, 5], [0, 1]]
    out["episodes"] = [{"numbers": n, "compact": runtime.episode.compact_numbers(list(n)), "ranges": runtime.episode.format_ranges(list(n))}
                       for n in number_lists] + [{"numbers": [], "compact": None, "ranges": runtime.episode.format_ranges([])}]

    scopes = [None, {1: [3, 4]}, {5: [40, 41]}]
    out["match"] = {"scopes": plain(scopes), "results": [
        [[TorrentHelper.match_torrent(mediainfo=m, torrent_meta=meta, torrent=t, season_episodes=scope) for t, meta in zip(torrents, metas)]
         for m in medias] for scope in scopes]}
    out["disambiguation"] = [[TorrentHelper.requires_identity_disambiguation(mediainfo=m, torrent_meta=meta) for meta in metas] for m in medias]
    picked = [i for i, t in enumerate(torrents) if t.title and "Train" in t.title][:9]
    out["same_work"] = {"torrents": picked, "results": [
        [[list(TorrentHelper.match_same_work_evidence(target_mediainfo=a, candidate_mediainfo=b, torrent_meta=metas[i])) for i in picked]
         for b in medias] for a in medias]}

    keywords = []
    for index, media in enumerate(medias):
        prepared = runtime.plan.SearchPlanOwner._prepare_media_input(runtime.plan.SearchPlanOwner._copy_media_input(media))
        for keyword, limit in ((None, 3), (None, 0), (None, 1), ("自定义", 1), ("", -1)):
            runtime.settings["limit"] = limit
            _, names = runtime.plan.SearchPlanOwner._prepare_params(mediainfo=media, keyword=keyword)
            keywords.append({"media": index, "keyword": keyword, "limit": limit, "names": names,
                             "prepared": [prepared.title, prepared.season], "details": runtime.plan.SearchPlanOwner._needs_media_details(media)})
    out["keywords"] = keywords

    missing = [
        None, {}, {"tmdb:202": {}}, {"tmdb:202": {1: {"episodes": [3, 4]}, 2: {"episodes": [], "total_episode": 3, "start_episode": 2}}},
        {"tmdb:202": {1: {"episodes": [], "total_episode": 9999}}}, {"tmdb:202": {1: {"episodes": [], "total_episode": 0}}},
        {"tmdb:202": {1: {"episodes": [], "total_episode": 3, "start_episode": 5}}}, {"douban:9": {1: {"episodes": [1]}}},
        {"tmdb:202": {2: {"episodes": [], "total_episode": 2, "start_episode": 0}}},
    ]
    plan_cases = []
    for index, media in enumerate(medias):
        for spec in missing:
            no_exists = None if spec is None else {k: {s: runtime.NotExist(season=s, **v) for s, v in seasons.items()} for k, seasons in spec.items()}
            scope, _ = runtime.plan.SearchPlanOwner._prepare_params(mediainfo=media, no_exists=no_exists)
            targets = scan.search_targets(runtime.execution.MediaSearchPlan(media, no_exists=no_exists))
            plan_cases.append({"media": index, "no_exists": plain(spec), "scope": plain(scope), "targets": sorted(targets)})
    out["plans"] = plan_cases

    sites = [{"id": 1, "name": "甲"}, {"id": 2, "name": "乙", "language": "en"}, {"id": 3, "name": "丙", "language": "zh"},
             {"id": 4, "name": "丁", "language": "en", "category": {"music": [{"id": 1}]}}]
    music = [{"id": 5, "name": "音乐", "torrents": {}, "category": {"music": [{"id": 1}]}},
             {"id": 6, "name": "音乐站", "category": {"music": [{"id": 1}], "movie": []}},
             {"id": 7, "name": "综合", "category": {"music": [{"id": 1}], "tv": [{"id": 2}]}},
             {"id": 8, "name": "标记", "media_type": " Music "}, {"name": "无编号"}]
    out["site_keyword"] = [{"site": site, "media": index, "keyword": keyword, "actual": provider._site_keyword(site, keyword, media)}
                           for site in sites[:3] for index, media in [*enumerate(medias), (None, None)] for keyword in ("星海旅人", "Star Voyager", "")]
    out["select"] = [{"sites": sites + music, "selected": selected,
                      "ids": [s.get("id") for s in runtime.SearchChain._select_indexers(sites + music, selected)]}
                     for selected in ([], [1], [3, 1], [5, 6, 7, 8], [99], ["1"])]

    limits = [{}, {"limit_seconds": 5}, {"limit_seconds": "7.5"}, {"limit_seconds": "x"}, {"limit_seconds": -3}, {"limit_seconds": None, "limit_interval": 600},
              {"limit_interval": 600, "limit_count": 10}, {"limit_seconds": 30, "limit_interval": 600, "limit_count": 10}, {"limit_interval": "bad", "limit_count": 1}]
    errors = [None, "", "未知原因", "访问间隔不得小于 30 秒，上次访问时间：2026-01-02 10:59:50", "访问次数不得超过 10 次，上次访问时间： 2026-01-02 10:55:00 ",
              "访问间隔不得小于 30 秒，上次访问时间：2026-01-02 11:00:30", "访问次数不得超过 10 次", "访问间隔不得小于 5 秒，上次访问时间：昨天"]
    backoff = []
    for limit in limits:
        for error in errors:
            for cooldown in (0.0, 12.5):
                runtime.cooldowns = {"1": cooldown}
                backoff.append({"site": {"id": 1, **limit}, "error": error, "cooldown": cooldown, "wait": provider._site_rate_limit_backoff({"id": 1, **limit}, error)})
    runtime.cooldowns = {}
    out["backoff"] = backoff

    skipped = []
    logs: list[list[str]] = []
    provider.logger = SimpleNamespace(info=lambda m: logs.append(["info", m]), warning=lambda m: logs.append(["warning", m]))
    for site, site_id, reason, failures, last_error, subject, now in (
        ({"name": "甲"}, 1, "failing", 2, "超时", "", NOW), ({"name": "甲"}, 1, "failing", 3, "超时", "订阅《某剧》", NOW),
        ({"name": "甲"}, 1, "failing", 4, "超时", "", NOW + 86399), ({"name": "甲"}, 1, "failing", 5, None, "", NOW + 86400),
        ({}, 2, "failing", 3, "", "", NOW), ({"name": ""}, 3, "busy", 9, "x", "", NOW), ({}, 4, "cooldown", 0, None, "", NOW),
        ({}, 4, "rate_limit", 0, None, "", NOW), ({}, 4, None, 0, None, "", NOW),
    ):
        logs.clear()
        provider.time = SimpleNamespace(time=lambda value=now: float(value))
        error = runtime.sitebudget.SubscriptionSiteBudgetUnavailable(site_id=site_id, retry_at="R", wait_reason=reason, consecutive_failures=failures, last_error=last_error)
        provider.log_site_skipped(site, error, subject=subject)
        skipped.append({"site": site, "site_id": site_id, "wait_reason": reason, "failures": failures, "last_error": last_error, "subject": subject,
                        "now": now, "logs": list(logs)})
    out["skipped"] = skipped

    pages = []
    for page, count in ((0, 1), (0, 3), (2, 2), (-1, 2), (0, 0), (5, -4)):
        runtime.settings["pages"] = count
        pages.append({"page": page, "count": count, "pages": runtime.SearchChain._build_search_pages(page)})
    out["pages"] = pages

    removed = []
    for selected in (None, [], [1, 2, 3], [2, 2, 1], ["2"]):
        for site_id in (2, "2", "*", 0, None, "", 9):
            runtime.values, runtime.written = {"IndexerSites": selected}, []
            chain = object.__new__(runtime.SearchChain)
            chain.remove_site(SimpleNamespace(event_data={"site_id": site_id}))
            removed.append({"selected": selected, "site_id": site_id, "written": [value for _, value in runtime.written]})
    out["remove_site"] = removed
    out["rule_groups"] = rule_group_cases(runtime, medias, torrents)
    return out


RULE_GROUPS = [
    {"name": "清晰度", "rule_string": "4K > 1080P", "media_type": "", "category": ""},
    {"name": "空规则", "rule_string": "", "media_type": None, "category": None},
    {"name": "仅电影", "rule_string": "BLU", "media_type": "电影", "category": ""},
    {"name": "仅剧集", "rule_string": "WEBDL", "media_type": "电视剧", "category": ""},
    {"name": "分类名", "rule_string": "1080P", "media_type": "电影", "category": "科幻"},
    {"name": "分类路径", "rule_string": "1080P", "media_type": "电影", "category": "影片/科幻"},
    {"name": "自定义", "rule_string": "MINE & !720P", "media_type": "", "category": ""},
    {"name": "重复", "rule_string": "4K", "media_type": "", "category": ""},
    {"name": "重复", "rule_string": "720P", "media_type": "", "category": ""},
    {"name": "坏规则", "rule_string": "4K & (", "media_type": "", "category": ""},
    {"name": "未知规则", "rule_string": "NOPE > 1080P", "media_type": "", "category": ""},
]
CUSTOM_RULES = [
    {"id": "MINE", "name": "自定义", "include": "Star|Night", "exclude": "", "size_range": "", "seeders": "", "publish_time": ""},
    {"id": "720P", "name": "覆盖内置", "include": "720p", "exclude": None, "size_range": None, "seeders": None, "publish_time": None},
    {"id": "SEED", "name": "做种", "include": "", "exclude": "x264", "size_range": "1000-5000", "seeders": "5", "publish_time": ""},
]


def filter_module(runtime: Runtime) -> Any:
    from app.modules.filter import FilterModule

    module = FilterModule()
    module.init_module()
    return module


def classified_media(runtime: Runtime) -> Any:
    media = runtime.context.MediaInfo()
    media.from_dict({**plain(runtime.media(MOVIE).to_dict()), "classification": {
        "effective": {"category_id": "sf", "category_path": ["影片", "科幻"]}, "state": "complete", "policy_revision": 1}})
    return media


def rule_group_cases(runtime: Runtime, medias: list[Any], torrents: list[Any]) -> dict[str, Any]:
    from app.application.classification.reference import ClassificationCategoryResolver, configure_classification_category_resolver
    from app.schemas.category import ClassificationPolicy

    policy = {"revision": 1, "categories": [
        {"id": "sf", "name": "科幻", "media_type": "电影", "path": ["影片", "科幻"], "enabled": True},
        {"id": "off", "name": "停用", "media_type": "电影", "path": ["停用"], "enabled": False}]}
    parsed = ClassificationPolicy.model_validate(policy)
    runtime.values = {"UserFilterRuleGroups": RULE_GROUPS + [{"name": "做种", "rule_string": "SEED", "media_type": "", "category": ""}],
                      "CustomFilterRules": CUSTOM_RULES}
    module = filter_module(runtime)
    sized = [runtime.torrent({**spec, "size": size * 1024 * 1024, "seeders": seeders}) for spec, size, seeders in zip(
        torrent_specs(), [500, 1500, 4000, 6000] * 20, [0, 5, 10] * 30)]
    subjects = [("无媒体", None), ("电影", MOVIE), ("剧集", TV), ("已分类", "classified")]
    cases = []
    choices = [["清晰度"], ["空规则"], ["不存在"], ["仅电影"], ["仅剧集"], ["分类名"], ["分类路径"], ["自定义"], ["重复"], ["坏规则"], ["未知规则"], ["做种"],
               ["清晰度", "仅电影"], ["清晰度", "空规则", "清晰度"], ["仅电影", "自定义", "清晰度"], ["不存在", "重复"]]
    for active in (False, True):
        configure_classification_category_resolver(ClassificationCategoryResolver(lambda active=active: parsed if active else None))
        for label, spec in subjects:
            media = classified_media(runtime) if spec == "classified" else runtime.media(spec)
            for names in choices:
                items = [runtime.torrent(fields(t)) for t in sized]
                try:
                    kept = module.filter_torrents(rule_groups=names, torrent_list=items, mediainfo=media)
                    index = {id(t): i for i, t in enumerate(items)}
                    outcome: Any = [[index[id(t)], t.pri_order] for t in kept]
                except Exception as error:  # noqa: BLE001
                    outcome = {"error": type(error).__name__}
                cases.append({"policy": active, "subject": label, "names": names, "kept": outcome})
    configure_classification_category_resolver(None)
    media = classified_media(runtime)
    return {"policy": parsed.model_dump(mode="json"), "groups": runtime.values["UserFilterRuleGroups"], "rules": CUSTOM_RULES, "torrents": [fields(t) for t in sized],
            "subjects": {"无媒体": None, "电影": fields(runtime.media(MOVIE)), "剧集": fields(runtime.media(TV)), "已分类": plain(media.to_dict())},
            "cases": cases}


# ---------------------------------------------------------------------------
# 完整搜索
# ---------------------------------------------------------------------------
def r(site: int, title: str, description: str | None = None, **extra: Any) -> dict[str, Any]:
    """合成一条站点资源。"""
    return {"site": site, "site_name": f"站点{site}", "title": title, "description": description, "seeders": 5, "size": 2147483648,
            "enclosure": f"https://s{site}.example.org/dl/1", **extra}


def reply(*items: dict[str, Any], outcome: str = "success", error: str | None = None, more: bool | None = None) -> dict[str, Any]:
    attempted = outcome not in ("deferred", "skipped")
    return {"items": list(items), "attempted": attempted, "outcome": outcome, "error": error, "raw_count": len(items) if attempted else None, "has_more": more}


def site(number: int, **extra: Any) -> dict[str, Any]:
    return {"id": number, "name": f"站点{number}", "domain": f"s{number}.example.org", **extra}


GOOD = r(1, "Star.Voyager.2024.1080p.BluRay.x264-GRP", "星海旅人")
UHD = r(2, "Star.Voyager.2024.2160p.UHD.BluRay-GRP", "星海旅人", seeders=50)
LOW = r(1, "Star.Voyager.2024.720p.WEB-DL-GRP", "星海旅人")
WRONG = r(1, "Another.Movie.2024.1080p")
EP = [r(1, f"Night.Train.S01E0{n}.1080p.WEB-DL-GRP", f"第{n}集") for n in range(1, 7)]
NAMELESS_TV = {**TV, "year": None, "season_years": {}}


def flow_scenarios() -> list[dict[str, Any]]:
    base: dict[str, Any] = {"mode": "stream", "media": MOVIE, "sites": [site(1), site(2)], "plan": {}}
    groups = {"UserFilterRuleGroups": RULE_GROUPS, "CustomFilterRules": CUSTOM_RULES}
    paged = {"settings": {"pages": 3}, "page_sizes": {"1": 2, "2": 2}}
    failing = {"wait_reason": "failing", "retry_at": "2026-01-02T04:00:00+00:00", "failures": 2, "last_error": "超时"}
    busy = {"wait_reason": "busy", "retry_at": "2026-01-02T03:05:00+00:00"}
    items = [
        {"name": "两站命中即停", "replies": {"1:0": reply(GOOD, WRONG), "2:0": reply(UHD)}},
        {"name": "逐个名称查找", "replies": {"1:0:星際旅人": reply(GOOD)}},
        {"name": "命中后继续用其他名称", "settings": {"multiple": True}, "replies": {"1:0:星海旅人": reply(GOOD), "2:0:星際旅人": reply(UHD, GOOD)}},
        {"name": "名称上限", "settings": {"limit": 1}, "replies": {}},
        {"name": "指定搜索词", "plan": {"keyword": "自定义"}, "replies": {"1:0:自定义": reply(GOOD)}},
        {"name": "单站失败不影响其他站", "replies": {"1:0": reply(outcome="error", error="站点请求失败"), "2:0": reply(UHD)}},
        {"name": "全部失败", "replies": {"1:0": reply(outcome="timeout", error="超时"), "2:0": reply(outcome="forbidden", error="拒绝")}},
        {"name": "满页续页", **paged, "replies": {"1:0": reply(GOOD, LOW), "1:1": reply(WRONG), "2:0": reply(UHD, UHD), "2:1": reply(UHD, WRONG), "2:2": reply(WRONG)}},
        {"name": "不支持翻页", "settings": {"pages": 3}, "replies": {"1:0": reply(GOOD, LOW)}},
        {"name": "没有站点但有插件", "sites": [], "plugins": {"星海旅人": [GOOD]}},
        {"name": "没有站点", "sites": []},
        {"name": "插件与站点", "plugins": {"星海旅人": [LOW, WRONG]}, "replies": {"1:0": reply(GOOD)}},
        {"name": "纯音乐站点不参与", "sites": [site(1, media_type="music"), site(2), site(3, category={"music": [{"id": 1}]})],
         "replies": {"1:0": reply(GOOD), "2:0": reply(UHD), "3:0": reply(GOOD)}},
        {"name": "系统配置限定站点", "config": {"IndexerSites": [2]}, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}},
        {"name": "参数限定站点", "config": {"IndexerSites": [2]}, "plan": {"sites": [1]}, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}},
        {"name": "英文站点", "sites": [site(1, language="en"), site(2)], "replies": {"1:0:Star Voyager": reply(GOOD)}},
        {"name": "按编号搜索", "plan": {"area": "imdbid"}, "replies": {"1:0:tt0000101": reply(r(1, "Whatever.2020", None, media_source="imdb", media_id="tt0000101"), WRONG)}},
        {"name": "缺少编号按名称搜索", "media": {**MOVIE, "imdb_id": None}, "plan": {"area": "imdbid"}, "replies": {"1:0": reply(GOOD)}},
        {"name": "识别失败", "media": {**MOVIE, "names": []}},
        {"name": "识别详情", "media": {**MOVIE, "names": [], "title": "星海旅人"}, "recognize": MOVIE, "replies": {"1:0:星際旅人": reply(GOOD)}},
        {"name": "补全信息", "media": {**MOVIE, "names": ["旧名"]}, "supplement": MOVIE, "replies": {"1:0:星際旅人": reply(GOOD)}},
        {"name": "标题带季号", "media": {"type": "电视剧", "title": "长夜列车 第二季", "names": ["Night Train"], "year": "2023", "media_source": "douban", "media_id": "9"},
         "replies": {"1:0": reply(EP[0], r(1, "Night.Train.S02E01.1080p"))}},
        {"name": "规则过滤", "config": groups, "plan": {"rule_groups": ["清晰度"]}, "replies": {"1:0": reply(GOOD, LOW), "2:0": reply(UHD)}},
        {"name": "系统默认规则", "config": {**groups, "SearchFilterRuleGroups": ["清晰度"]}, "replies": {"1:0": reply(GOOD, LOW), "2:0": reply(UHD)}},
        {"name": "规则清空结果后换名", "config": groups, "plan": {"rule_groups": ["清晰度"]}, "replies": {"1:0:星海旅人": reply(LOW), "1:0:星際旅人": reply(GOOD)}},
        {"name": "规则出错", "config": groups, "plan": {"rule_groups": ["坏规则"]}, "replies": {"1:0": reply(GOOD)}},
        {"name": "空规则组", "config": groups, "plan": {"rule_groups": ["空规则"]}, "replies": {"1:0": reply(GOOD)}},
        {"name": "附加条件", "mode": "sync", "activity": True, "config": groups, "plan": {"rule_groups": ["清晰度"], "filter_params": {"resolution": "1080p|2160p", "exclude": "x264"}},
         "replies": {"1:0": reply(GOOD, LOW, WRONG), "2:0": reply(UHD, r(2, "Star.Voyager.2024.1080p.WEB-DL"))}},
        {"name": "空附加条件", "plan": {"filter_params": {}}, "replies": {"1:0": reply(GOOD)}},
        {"name": "季集范围", "media": TV, "plan": {"no_exists": {"tmdb:202": {"1": {"episodes": [2, 3]}}}}, "replies": {"1:0": reply(*EP)}},
        {"name": "指定季", "media": {**TV, "season": 2}, "replies": {"1:0": reply(EP[0], r(1, "Night.Train.S02.1080p"))}},
        {"name": "自定义识别词", "plan": {"custom_words": ["Different => Star"]}, "replies": {"1:0": reply(r(1, "Different.Voyager.2024.1080p"))}},
        {"name": "缺标题", "replies": {"1:0": reply(r(1, ""), {**r(1, "x"), "title": None}, GOOD)}},
        {"name": "去重", "replies": {"1:0": reply(GOOD, {**GOOD, "seeders": 99}), "2:0": reply({**GOOD, "site": 1, "seeders": 1})}},
        {"name": "额外筛选", "plan": {"candidate_filter": "first"}, "replies": {"1:0": reply(GOOD, LOW)}},
        {"name": "同名消歧", "media": NAMELESS_TV, "by_meta": {"夜行列车": OTHER_TV},
         "replies": {"1:0": reply(r(1, "夜行列车.2010.S01E05.1080p"), r(1, "夜行列车.2010.S01E06.1080p"), r(1, "Night.Train.S01E01.2023.1080p"),
                                  r(1, "Night.Train.S01E02.2023.1080p"))}},
        {"name": "同名消歧未识别", "media": NAMELESS_TV, "replies": {"1:0": reply(r(1, "Night.Train.S01E01.2023.1080p"))}},
    ]
    for priority in (["site"], ["seeder", "upload"], ["upload", "torrent"], []):
        items.append({"name": f"排序 {priority}", "config": {"TorrentsPriority": priority}, "uploads": [["站点1", 1024.0], ["站点2", 1e16], ["站点3", None], ["站点1", 5e8]],
                      "sites": [site(1), site(2), site(3)], "replies": {
                          "1:0": reply({**GOOD, "site_order": 3, "seeders": 7}), "2:0": reply({**UHD, "site_order": 1}),
                          "3:0": reply({**r(3, "Star.Voyager.2024.1080p.WEB-DL"), "site_order": 2, "seeders": 70})}})
    budget: dict[str, Any] = {"mode": "sync", "activity": True, "budget": {}}
    items += [
        {"name": "预算成功", **budget, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}},
        {"name": "预算部分失败", **budget, "replies": {"1:0": reply(outcome="error", error="站点请求失败"), "2:0": reply(UHD)}},
        {"name": "预算全部失败", **budget, "settings": {"limit": 1}, "replies": {"1:0": reply(outcome="error"), "2:0": reply(outcome="rate_limited", error="限流")}},
        {"name": "预算推迟", **budget, "budget": {"unavailable": {"1": busy}}, "replies": {"2:0": reply(UHD)}},
        {"name": "预算全部不可用", **budget, "settings": {"limit": 1}, "budget": {"unavailable": {"1": busy, "2": failing}}},
        {"name": "预算本地流控", **budget, "settings": {"limit": 1}, "sites": [site(1, limit_seconds=30), site(2)], "replies": {
            "1:0": reply(outcome="deferred", error="访问间隔不得小于 30 秒，上次访问时间：2026-01-02 10:59:50"), "2:0": reply(outcome="skipped")}},
        {"name": "预算收口失败", **budget, "budget": {"finish": {"1": False, "2": "数据库不可用"}}, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}},
        {"name": "预算恢复搜索", **budget, "budget": {"pending": [2, 9]}, "plugins": {"星海旅人": [LOW]}, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}},
        {"name": "预算恢复无站点", **budget, "budget": {"pending": []}, "plugins": {"星海旅人": [LOW]}, "replies": {"1:0": reply(GOOD)}},
        {"name": "预算按编号只查一轮", **budget, "plan": {"area": "imdbid"}, "replies": {}},
        {"name": "预算续页", **budget, **paged, "sites": [site(1)], "replies": {"1:0": reply(GOOD, LOW), "1:1": reply(outcome="error", error="第二页失败")}},
        {"name": "活动记录无预算", "mode": "sync", "activity": True, "plugins": {"星海旅人": [LOW]}, "replies": {"1:0": reply(GOOD), "2:0": reply(outcome="skipped")}},
    ]
    return [{**base, **item} for item in items]


def identify_scenarios() -> list[dict[str, Any]]:
    whole, unknown = r(1, "Night.Train.S01.2023.1080p"), r(1, "Night.Train.S01E03.2023.1080p")
    return [
        {"name": "剧集逐页", "media": TV, "targets": ["1:3", "1:4", "2:season"], "by_meta": {"Night Train": TV}, "pages": [
            [EP[1], EP[2], whole, r(1, "Night.Train.S02E07.1080p")], [EP[2], EP[3], WRONG, r(1, "Night.Train.S01E03-E06.1080p")]]},
        {"name": "累计集号", "media": TV, "by_meta": {"Night Train": TV}, "targets": ["1:40"], "pages": [[r(1, "Night.Train.S01E40.1080p"), r(1, "Night.Train.S01E41.1080p")]]},
        {"name": "电影", "media": MOVIE, "targets": ["movie"], "pages": [[GOOD, WRONG, r(1, "")]]},
        {"name": "识别未知下页重试", "media": NAMELESS_TV, "targets": ["1:3"], "pages": [[unknown], [unknown, EP[2]]], "by_meta": {}},
        {"name": "识别为其他作品", "media": NAMELESS_TV, "targets": ["1:3"], "pages": [[r(1, "夜行列车.2010.S01E03.1080p")], [r(1, "夜行列车.2010.S01E03.1080p")]],
         "by_meta": {"夜行列车": OTHER_TV}},
        {"name": "提交前过滤", "media": TV, "by_meta": {"Night Train": TV}, "targets": ["1:3", "1:4"], "pages": [[EP[2], EP[3], whole, r(1, "Night.Train.S01E04.2160p.WEB-DL")]],
         "config": {"UserFilterRuleGroups": RULE_GROUPS}, "filter": {"rule_groups": ["清晰度"], "seasons": {"1": [4]}, "filter_params": {"exclude": "BluRay"}}},
        {"name": "提交前额外筛选", "media": TV, "targets": ["1:3", "1:4"], "pages": [[EP[2], EP[3]]],
         "filter": {"rule_groups": [], "seasons": None, "filter_params": {}, "candidate_filter": "first"}},
    ]


def source_scenarios() -> list[dict[str, Any]]:
    keys = ["1:星海旅人", "2:Star Voyager", "plugin:星海旅人"]
    base: dict[str, Any] = {"media": MOVIE, "sites": [site(1, limit_seconds=15), site(2, language="en"), site(3, media_type="music")], "plan": {},
                            "page_sizes": {"1": 50}, "activity": True}
    deferred = {"1:0": reply(outcome="deferred", error="访问间隔不得小于 15 秒，上次访问时间：2026-01-02 10:59:55"), "2:0": reply(outcome="deferred", error="冷却中")}
    items = [
        {"name": "手动分页", "steps": [["add", False], ["add", False], ["add", True], ["add", True], *[["fetch", key, 0] for key in keys], ["fetch", keys[0], 1]],
         "replies": {"1:0": reply(GOOD, more=True), "1:1": reply(outcome="error", error="失败"), "2:0": reply(UHD, more=False)}, "plugins": {"星海旅人": [LOW]}},
        {"name": "一次加入全部名称", "activity": False, "steps": [["add", True]]},
        {"name": "按编号", "plan": {"area": "imdbid"}, "steps": [["add", True], ["fetch", "1:tt0000101", 2]], "replies": {"1:2": reply(GOOD)}},
        {"name": "未知类型", "media": {**MOVIE, "type": "未知"}, "steps": [["add", False], ["fetch", keys[0], 0], ["fetch", keys[2], 0]]},
        {"name": "没有预算的流控", "steps": [["add", False], ["fetch", keys[0], 0], ["fetch", keys[1], 0]], "replies": deferred},
        {"name": "预算", "budget": {}, "steps": [["add", False], *[["fetch", key, 0] for key in keys]],
         "replies": {"1:0": reply(GOOD), "2:0": reply(outcome="error", error="失败")}},
        {"name": "预算流控", "budget": {}, "steps": [["add", False], ["fetch", keys[0], 0], ["fetch", keys[1], 0]], "replies": deferred},
        {"name": "预算不可用", "budget": {"unavailable": {"1": {"wait_reason": "failing", "retry_at": "R1", "failures": 1, "last_error": "超时"},
                                                   "2": {"wait_reason": "cooldown", "retry_at": "R2"}}},
         "steps": [["add", False], ["fetch", keys[0], 0], ["fetch", keys[1], 0]]},
        {"name": "共享冷却", "cooldowns": {"1": 20.5}, "steps": [["add", False], ["fetch", keys[0], 0]], "replies": deferred},
        {"name": "季集范围", "media": TV, "plan": {"no_exists": {"tmdb:202": {"1": {"episodes": [2]}}}, "sites": [1]}, "steps": [["add", True]]},
    ]
    return [{**base, **item} for item in items]


class Stage:
    """按场景应答并记录调用的替身。"""

    def __init__(self, runtime: Runtime, scenario: dict[str, Any]) -> None:
        from app.application.site import observation

        self.runtime, self.scenario, self.observation = runtime, scenario, observation
        self.calls: list[Any] = []
        self.progress: list[Any] = []
        runtime.values, runtime.uploads = dict(scenario.get("config", {})), scenario.get("uploads", [])
        runtime.settings = {"pages": 1, "limit": 3, "multiple": False, "threadpool": 1, **scenario.get("settings", {})}
        runtime.cooldowns = scenario.get("cooldowns", {})
        stage = self

        class Progress:
            def __init__(self, _key: Any) -> None: ...

            def start(self) -> None: stage.progress.append(["start"])

            def update(self, value: Any = None, text: Any = None) -> None: stage.progress.append(["update", value, text])

            def end(self) -> None: stage.progress.append(["end"])

        class AsyncProgress(Progress):
            async def start(self) -> None: Progress.start(self)  # type: ignore[override]

            async def update(self, value: Any = None, text: Any = None) -> None: Progress.update(self, value, text)  # type: ignore[override]

            async def end(self) -> None: Progress.end(self)  # type: ignore[override]

        runtime.provider.ProgressHelper = runtime.result.ProgressHelper = Progress
        runtime.provider.AsyncProgressHelper = AsyncProgress

        async def indexers() -> Any:
            return scenario["sites"]

        runtime.provider.SitesHelper = lambda: SimpleNamespace(get_indexers=lambda: scenario["sites"], async_get_indexers=indexers)
        runtime.result.MediaChain = lambda: SimpleNamespace(recognize_by_meta=self.by_meta)
        runtime.execution.random = SimpleNamespace(randint=lambda low, high: self.calls.append(["sleep", low, high]) or 0)

        chain = self.chain = object.__new__(runtime.SearchChain)
        chain.runtime_config = SimpleNamespace(search_threadpool_size=runtime.settings["threadpool"], search_multiple_name=runtime.settings["multiple"])
        chain.search_site_torrents, chain.async_search_site_torrents = self.search, self.async_search
        chain.search_plugin_torrents, chain.async_search_plugin_torrents = self.plugin, self.async_plugin
        chain.get_search_page_size = lambda site, keyword=None: scenario.get("page_sizes", {}).get(str(site["id"]))
        module = filter_module(runtime)

        def filter_torrents(**kwargs: Any) -> Any:
            # 模块调度会记录并吞掉模块异常。
            try:
                return module.filter_torrents(**kwargs)
            except Exception:  # noqa: BLE001
                return None

        chain.filter_torrents = filter_torrents
        self.budget = self.make_budget() if scenario.get("budget") is not None else None
        if self.budget:
            chain._subscription_site_budget = self.budget
            chain._subscription_site_budget_failure_lock = threading.Lock()
            chain._subscription_site_budget_failures, chain._subscription_site_budget_deferrals = [], []
        self.run = self.make_activity() if scenario.get("activity") else None
        runtime.activity._current_run.set(self.run)

    def make_budget(self) -> Any:
        stage, spec, module = self, self.scenario["budget"], self.runtime.sitebudget

        class Budget(module.SubscriptionSiteBudget):
            def __init__(self) -> None:
                self.pending_site_ids = tuple(spec["pending"]) if "pending" in spec else None
                self._ok: set[int] = set()

            def acquire(self, site_id: int, *, minimum_interval: float = 0) -> Any:
                stage.calls.append(["acquire", site_id, float(minimum_interval)])
                if refused := spec.get("unavailable", {}).get(str(site_id)):
                    raise module.SubscriptionSiteBudgetUnavailable(
                        site_id=site_id, retry_at=refused["retry_at"], wait_reason=refused["wait_reason"],
                        consecutive_failures=refused.get("failures", 0), last_error=refused.get("last_error"))
                return module.SiteBudgetClaim(site_id=site_id, acquired=True, retry_at="", consecutive_failures=0, lease_token=f"t{site_id}")

            def record_request(self, site_id: int, candidates: int) -> None:
                stage.calls.append(["request", site_id, candidates])

            def record_success(self, site_id: int) -> None:
                self._ok.add(site_id)
                stage.calls.append(["success", site_id])

            def has_successful_site(self) -> bool:
                return bool(self._ok)

            def finish(self, claim: Any, observation: Any, *, deferral_seconds: float = 0) -> bool:
                stage.calls.append(["finish", claim.site_id, claim.lease_token, observation.outcome, float(deferral_seconds)])
                outcome = spec.get("finish", {}).get(str(claim.site_id), True)
                if isinstance(outcome, str):
                    raise RuntimeError(outcome)
                return outcome

            def record_release_failure(self) -> None:
                stage.calls.append(["release_failure"])

        return Budget()

    def make_activity(self) -> Any:
        calls = self.calls

        class Counts(dict):  # type: ignore[type-arg]
            def __setitem__(self, key: str, value: int) -> None:
                calls.append(["activity.discovered", value])
                super().__setitem__(key, value)

        def discover(count: int) -> None:
            calls.append(["activity.discover", count])

        def record(site_id: int, *, name: str = "", candidates: int = 0, status: str = "completed", attempted: Any = None) -> None:
            calls.append(["activity.site", site_id, name, candidates, status, attempted])

        def resource(torrent: Any, decision: str, reason: str | None = None) -> None:
            calls.append(["activity.resource", torrent.title, decision, reason])

        return SimpleNamespace(counts=Counts(discovered=7), discover=discover, site=record, resource=resource,
                               plan_sites=lambda ids: calls.append(["activity.plan", list(ids)]))

    def search(self, *, site: Any, keyword: str, mtype: Any, page: int) -> Any:
        self.calls.append(["search", site["id"], keyword, plain(mtype), page])
        replies = self.scenario.get("replies", {})
        found = replies.get(f"{site['id']}:{page}:{keyword}") or replies.get(f"{site['id']}:{page}") or reply()
        self.observation.report_site_search_outcome(attempted=found["attempted"], outcome=found["outcome"], error=found["error"])
        if found["raw_count"] is not None:
            self.observation.report_site_search_page(raw_count=found["raw_count"], has_more=found["has_more"])
        return [self.runtime.torrent(item) for item in found["items"]]

    async def async_search(self, **kwargs: Any) -> Any:
        await asyncio.sleep(0.005)  # 每页单独完成，结果顺序不受集合遍历影响
        return self.search(**kwargs)

    def plugin(self, *, keyword: str, mtype: Any, page: int = 0) -> Any:
        self.calls.append(["plugin", keyword, plain(mtype), page])
        return [self.runtime.torrent(item) for item in self.scenario.get("plugins", {}).get(keyword, [])]

    async def async_plugin(self, **kwargs: Any) -> Any:
        return self.plugin(**kwargs)

    def by_meta(self, meta: Any, obtain_images: bool = True) -> Any:
        self.calls.append(["by_meta", meta.name, obtain_images])
        return self.runtime.media(self.scenario.get("by_meta", {}).get(meta.name))

    def media_chain(self) -> Any:
        def recognize(**kwargs: Any) -> Any:
            self.calls.append(["recognize", plain(kwargs["mtype"]), plain(kwargs["media_source"]), kwargs["media_id"]])
            return self.runtime.media(self.scenario.get("recognize"))

        def supplement(mediainfo: Any) -> Any:
            self.calls.append(["supplement", mediainfo.title])
            return self.runtime.media(self.scenario.get("supplement"))

        async def async_recognize(**kwargs: Any) -> Any:
            return recognize(**kwargs)

        async def async_supplement(**kwargs: Any) -> Any:
            return supplement(**kwargs)

        return SimpleNamespace(recognize_media=recognize, supplement_media_info=supplement,
                               async_recognize_media=async_recognize, async_supplement_media_info=async_supplement)

    def plan(self) -> Any:
        spec = dict(self.scenario.get("plan", {}))
        if "no_exists" in spec:
            spec["no_exists"] = {key: {int(s): self.runtime.NotExist(season=int(s), **v) for s, v in seasons.items()}
                                 for key, seasons in spec["no_exists"].items()}
        if spec.get("candidate_filter"):
            spec["candidate_filter"] = lambda contexts: contexts[:1]
        return self.runtime.execution.MediaSearchPlan(self.runtime.media(self.scenario["media"]), **spec)


def normalized(scenario: dict[str, Any], runtime: Runtime) -> dict[str, Any]:
    """场景中的媒体补成领域对象的字段，供 Rust 侧重建。"""
    out = dict(scenario)
    for name in ("media", "recognize", "supplement"):
        if out.get(name):
            out[name] = fields(runtime.media(out[name]))
    if out.get("by_meta"):
        out["by_meta"] = {name: fields(runtime.media(spec)) for name, spec in out["by_meta"].items()}
    return out


def run_flow(runtime: Runtime, scenario: dict[str, Any]) -> dict[str, Any]:
    stage = Stage(runtime, scenario)
    owner = runtime.execution.SearchExecutionOwner
    outcomes: list[Any] = []
    owner._log_outcome = staticmethod(outcomes.append)
    result: dict[str, Any] = {}
    if scenario["mode"] == "stream":
        async def collect() -> list[Any]:
            events = []
            async for event in owner.events(stage.chain, stage.plan(), stage.media_chain()):
                event.pop("contexts", None)
                events.append(plain(event))
            return events

        result["events"] = asyncio.run(collect())
    else:
        owner.run(stage.chain, stage.plan(), stage.media_chain())
    outcome = outcomes[0]
    result.update(contexts=[plain(c.to_dict()) for c in outcome.contexts], candidates=outcome.candidate_count, counts=dict(outcome.counts),
                  recognition_failed=outcome.recognition_failed)
    if stage.budget:
        result["deferrals"] = [[d.site_id, d.retry_at, d.wait_reason] for d in stage.chain.consume_subscription_site_budget_deferrals()]
        result["failures"] = list(stage.chain.consume_subscription_site_budget_failures(has_results=bool(outcome.contexts)))
    return {**result, "calls": stage.calls, "progress": stage.progress}


def run_identify(runtime: Runtime, scenario: dict[str, Any]) -> dict[str, Any]:
    stage, owner = Stage(runtime, {"sites": [], **scenario}), runtime.result.SearchResultOwner
    media, cache, disambiguation, pages, merged = runtime.media(scenario["media"]), {}, {}, [], {}
    for page in scenario["pages"]:
        evidence, contexts = owner._identify_page(
            torrents=[runtime.torrent(item) for item in page], mediainfo=media, targets=set(scenario["targets"]), custom_words=[],
            cache=cache, disambiguation=disambiguation)
        merged.update(contexts)
        pages.append({"evidence": [[e.resource_id, plain(e.targets), plain(e.latest)] for e in evidence],
                      "contexts": {key: plain(c.to_dict()) for key, c in contexts.items()},
                      "disambiguation": len(disambiguation)})
    result: dict[str, Any] = {"pages": pages}
    if spec := scenario.get("filter"):
        kept = owner._filter_identified_contexts(
            stage.chain, list(merged.values()), media, spec["rule_groups"], spec["filter_params"],
            (lambda contexts: contexts[:1]) if spec.get("candidate_filter") else None,
            {int(k): v for k, v in spec["seasons"].items()} if spec["seasons"] else None)
        result["filtered"] = [plain(c.to_dict()) for c in kept]
    return {**result, "calls": stage.calls, "progress": stage.progress}


def run_sources(runtime: Runtime, scenario: dict[str, Any]) -> dict[str, Any]:
    stage = Stage(runtime, scenario)
    sources = runtime.scan.SearchSources(stage.chain, stage.plan())
    steps = []
    for step in scenario["steps"]:
        if step[0] == "add":
            steps.append(sources.add_keywords(all_names=step[1]))
            continue
        page = sources.fetch(step[1], step[2], budget=stage.budget)
        steps.append({"titles": [t.title for t in page.torrents], "observation": plain({name: getattr(page.observation, name) for name in (
            "attempted", "outcome", "error", "raw_count", "has_more")}), "retry_at": page.retry_at, "wait_reason": page.wait_reason,
            "unavailable": str(page.unavailable) if page.unavailable else None})
    return {"sites": list(sources.sites), "scope": plain(sources.season_episodes), "keywords": sources.keywords, "queries": sources.queries,
            "pageable": {key: sources.pageable(key) for key in sources.queries}, "steps": steps, "calls": stage.calls, "progress": stage.progress}


def child_flows(payload: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload)
    out: dict[str, Any] = {"timezone": TZ, "now": NOW}
    for name, scenarios, run in (("searches", flow_scenarios(), run_flow), ("identify", identify_scenarios(), run_identify),
                                 ("sources", source_scenarios(), run_sources)):
        out[name] = [{**normalized(scenario, runtime), "result": run(runtime, scenario)} for scenario in scenarios]
    return out


CHILDREN = {"rules": child_rules, "flows": child_flows}


def dump(document: dict[str, Any]) -> str:
    """每条用例一行，便于比较差异。"""
    def line(value: Any) -> str:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))

    def block(value: Any) -> str:
        if isinstance(value, list) and value:
            return "[\n" + ",\n".join(line(item) for item in value) + "\n]"
        if isinstance(value, dict) and value:
            return "{\n" + ",\n".join(f"{line(key)}:{line(item)}" for key, item in value.items()) + "\n}"
        return line(value)

    return "{\n" + ",\n".join(f"{line(key)}:{block(value)}" for key, value in document.items()) + "\n}\n"


def count(name: str, value: Any) -> int:
    """逐条比较的结果数。"""
    if name == "match":
        return sum(len(row) for scope in value["results"] for row in scope)
    if name == "disambiguation":
        return sum(len(row) for row in value)
    if name == "same_work":
        return sum(len(cell) for row in value["results"] for cell in row)
    return len(value["cases"] if name == "rule_groups" else value)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        os.environ["TZ"] = TZ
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
    for mode in ("rules", "flows"):
        data = transfer._run_child(mode, python_repo)  # noqa: SLF001
        items = {name: count(name, value) for name, value in data.items() if isinstance(value, (list, dict))}
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{mode}.json").write_text(
            dump({"meta": meta, **data}), encoding="utf-8")
        print(f"{mode}：{items}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
