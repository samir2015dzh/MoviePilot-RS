#!/usr/bin/env python3
"""
从 Python 版导出搜索接口契约（工单 #74）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连数据库、不访问网络：

    /path/to/MoviePilot/.venv/bin/python scripts/export_search_api_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/search_api

站点、作品、资源、用户与凭据都是合成的。输出：

- ``rules.json``：不涉及请求的规则。上次搜索参数的归一、手动分页的来源标识、影视附加信息的来源选择、查询参数与别名合并。
- ``stream.json``：真实 ``_stream_search_events`` 在虚拟时钟上的事件流：合并窗口、数量上限、整体替换拆批、心跳、完成事件去重与出错。
- ``api.json``：真实端点、鉴权依赖、``SearchChain``、规则模块与文件缓存上的 ``/search`` 6 个接口。站点请求、媒体识别、系统配置与
  进度换成记录调用的替身。
- ``supplement.json``：搜索前的影视详情补全。复用 ``export_recognition_contract.py`` 的模拟网络与真实 TMDB、豆瓣模块，格式也与它的场景相同。

站点并发固定为 1，合并窗口在 ``api.json`` 里放大到 30 秒，使事件顺序与合并结果不随机器快慢变化。
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_search_api_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


core = _load("export_search_contract")
transfer = core.transfer
fields, plain, r, reply, site = core.fields, core.plain, core.r, core.reply, core.site
MOVIE, TV, OTHER_TV, GOOD, UHD, LOW, WRONG, EP = (
    core.MOVIE, core.TV, core.OTHER_TV, core.GOOD, core.UHD, core.LOW, core.WRONG, core.EP)
API_TOKEN = "test-api-key-0123456789"
USERS = {"admin": {"id": 1, "name": "admin", "is_superuser": True}, "alice": {"id": 2, "name": "alice", "is_superuser": False},
         "ghost": {"id": 3, "name": "ghost", "is_superuser": False, "disabled": True}}


# ---------------------------------------------------------------------------
# 规则
# ---------------------------------------------------------------------------
PARAMS: list[Any] = [
    None, [], "x", {}, {"keyword": ""}, {"keyword": "星海旅人"}, {"keyword": "tmdb:101"}, {"keyword": "douban: 9 "}, {"keyword": "tmdb:0"},
    {"keyword": "tmdb:"}, {"keyword": "其他:5"}, {"keyword": "a:b:c"}, {"keyword": "imdb:tt01:2"}, {"keyword": " tmdb:7"}, {"keyword": 123}, {"keyword": True},
    {"media_source": "themoviedb", "media_id": "101"}, {"media_source": "tmdb", "media_id": 101}, {"media_source": "tmdb", "media_id": "0"},
    {"media_source": "tmdb", "media_id": " 5 "}, {"media_source": "tmdb"}, {"media_id": "5"}, {"media_source": "plugin_x", "media_id": "k"},
    {"media_source": "bad source", "media_id": "k", "keyword": "词"}, {"keyword": "tmdb:5", "media_source": "douban", "media_id": "9"},
    {"keyword": "词", "type": "电影", "area": "imdbid", "title": "标题", "year": "2024", "season": 0, "episode": 3, "sites": "1,2", "result_type": "media"},
    {"keyword": "词", "season": 1, "episode": 0, "year": 0, "sites": None, "result_type": ""}, {"keyword": "词", "season": "", "other": 1},
    {"keyword": "词", "type": None, "season": None, "episode": None, "area": None},
]
BUILDS: list[dict[str, Any]] = [
    {"keyword": "", "mtype": None, "sites": None}, {"keyword": "词", "mtype": "电视剧", "sites": [1, 2]}, {"keyword": "词", "sites": []},
    {"keyword": "tmdb:5"}, {"media_source": "themoviedb", "media_id": "101", "mtype": "电影", "area": "title", "season": 0, "sites": [3]},
    {"media_source": "douban", "media_id": "9", "area": "imdbid", "season": 12}, {"media_source": "plugin_x", "media_id": "a b", "area": ""},
    {"media_source": "themoviedb", "media_id": "101", "area": None, "mtype": "未知"},
]
SOURCES = [["1", "星海旅人", "ab"], ["plugin", "Star \"Voyager\"/?~", "0123456789abcdef"], ["", "词", "x"], ["12", "a", "b"], ["7", "\U0001f600", "z"]]
BROKEN_SOURCES = [
    "", "=", "!!!!", "bad", "星海", "YWJj", "WyIxIiwgIuivjSJd", "WzEsICJhIiwgImIiXQ", "WyIxIiwgIiIsICJiIl0", "WyIxIiwgImEiLCAiIl0", "WyIxIiwgImEiLCAiYiJd",
    "WyIxIiwgImEiLCAiYiJd==", "WyIx IiwgImEi\nLCAiYiJd", "WyIxIiwgImEiLCAiYiJd!", "WyIxIiwgImEiLCAiYiJ", "WyIxIiwgImEiLCAiYiJdd", "WyIxIiwgImEiLCAiYiJd=AAAA",
    "bnVsbA", "MTIz", "eyIxIjoxLCIyIjoyfQ", "_____w", "WyIxIiwgImEiLCAiYiIsICJjIl0",
]
DOUBAN = {"type": "电影", "title": "星海旅人", "original_title": "Star  Voyager", "media_source": "douban", "media_id": "9", "douban_id": "9", "year": "2024",
          "names": [" 星海旅人 ", "", "STRASSE"]}
AUXILIARY = {**MOVIE, "names": ["star voyager", "straße", "星際旅人"], "hk_title": "星際旅人", "tw_title": "星海旅客", "sg_title": " 星海旅客",
             "genre_ids": [18, 878], "original_language": "en", "origin_country": ["US"], "production_countries": [{"iso_3166_1": "US", "name": "美国"}],
             "tvdb_id": 55, "collection_id": 7, "tmdb_info": {"id": 101}}


def child_rules(payload: dict[str, Any]) -> dict[str, Any]:
    runtime = core.Runtime(payload)
    from app.application.search import state
    from app.chain.media import auxiliary
    from app.chain.search import manual
    from app.domain import media as domain_media
    from app.modules._base.media import MediaAuxiliaryProviderMixin
    from app.schemas.types import MediaSource, MediaType

    out: dict[str, Any] = {"params": [{"params": item, "normalized": state.normalize_search_params(item)} for item in PARAMS]}
    out["builds"] = [{"query": item, "params": state.SearchStateService.build_params(
        **{**item, **({"mtype": MediaType(item["mtype"])} if item.get("mtype") else {})})} for item in BUILDS]

    def decode(source: str) -> Any:
        try:
            return list(manual.decode_source(source))
        except ValueError as error:
            return {"error": str(error)}

    encoded = [manual.encode_source(*item) for item in SOURCES]
    out["sources"] = [{"source": source, "decoded": decode(source)} for source in [*encoded, *BROKEN_SOURCES]]
    out["encoded"] = [{"parts": parts, "source": source} for parts, source in zip(SOURCES, encoded)]

    owner = auxiliary.MediaAuxiliaryOwner
    enabled = []
    for configured in ("", "themoviedb", "douban", "tmdb, Douban,,", "themoviedb,坏的 来源", "坏的 来源", ",", "bangumi", "plugin_x,douban"):
        auxiliary.get_chain_runtime_config_snapshot = lambda value=configured: SimpleNamespace(search_source=value)
        domain_media.configure_search_source_provider(lambda value=configured: value)
        selected = owner._resolve_auxiliary_sources(None)
        enabled.append({"search_source": configured, "enabled": [
            source.value for source in (MediaSource.TMDB, MediaSource("douban")) if domain_media.is_media_source_enabled(selected, source)]})
    out["auxiliary_sources"] = enabled
    build = MediaAuxiliaryProviderMixin._build_auxiliary_meta
    out["auxiliary_meta"] = []
    for spec in (MOVIE, TV, {**TV, "season": 2}, {**TV, "season": 0}, {**TV, "season": 1, "season_years": {}}, DOUBAN, {**MOVIE, "year": None},
                 {**MOVIE, "title": "Star Voyager"}, {"type": "未知", "title": "长夜列车 第二季"}, {**TV, "title": None}):
        media = runtime.media(spec)
        meta = build(media)
        out["auxiliary_meta"].append({"media": fields(media), "meta": {name: plain(getattr(meta, name)) for name in (
            "name", "cn_name", "en_name", "type", "begin_season", "year")}})
    out["auxiliary_merge"] = []
    for main, found in (
        (DOUBAN, []), (DOUBAN, [AUXILIARY]), (DOUBAN, [{**DOUBAN, "names": ["别名"]}, AUXILIARY]), (DOUBAN, [{**AUXILIARY, "tmdb_id": None}]),
        ({**DOUBAN, "imdb_id": "tt9", "genre_ids": [1], "original_language": "zh", "origin_country": ["CN"], "tmdb_info": {"id": 1}}, [AUXILIARY]),
        (DOUBAN, [{**AUXILIARY, "tmdb_info": None, "genre_ids": []}]), (MOVIE, [AUXILIARY]), (MOVIE, [{**DOUBAN, "imdb_id": "tt8"}]),
        ({**DOUBAN, "names": ["\u3000宽 空格\u3000", "ΣΑΣ", "σας"]}, [{**DOUBAN, "names": ["宽\u00a0空格", "σασ", "İi"]}]),
    ):
        media, others = runtime.media(main), [runtime.media(item) for item in found]
        case = {"media": fields(media), "auxiliaries": [fields(item) for item in others]}
        merged = owner._merge_media_auxiliary(media, others, None)
        out["auxiliary_merge"].append({**case, "merged": fields(merged)})
    return out


# ---------------------------------------------------------------------------
# 事件流
# ---------------------------------------------------------------------------
class VirtualLoop(asyncio.SelectorEventLoop):
    """没有就绪事件时直接把时钟拨到下一个定时点。"""

    def __init__(self) -> None:
        self._now = 0.0
        super().__init__()
        select = self._selector.select  # type: ignore[attr-defined]

        def advance(timeout: float | None = None) -> Any:
            if found := select(0):
                return found
            if timeout is None:
                return select(None)
            self._now += max(0.0, timeout)
            return found

        self._selector.select = advance  # type: ignore[attr-defined]

    def time(self) -> float:
        return self._now


def append(*items: Any, **extra: Any) -> dict[str, Any]:
    return {"type": "append", "items": list(items), **extra}


def stream_scenarios() -> list[dict[str, Any]]:
    """每一步是等待秒数与事件；``raise`` 表示上游出错，没有它则正常结束。"""
    numbers = list(range(130))
    done = {"type": "done", "stage": "done", "text": "搜索完成"}
    items = [
        ("空流", []), ("立即出错", [[0, "raise"]]), ("只有心跳", [[46, done]]),
        ("窗口内合并", [[0, append(1, value=10, text="一")], [0.4, append(2, 3, value=20, text="二", extra=None)], [0.4, append()], [0.1, done]]),
        ("每次到达重新计时", [[0, append(1)], [0.9, append(2)], [0.9, append(3)], [0.9, append(4)], [3, done]]),
        ("窗口到期先发送", [[0.5, append(1, stage="searching")], [1.5, append(2)], [20, done]]),
        ("空追加也占窗口", [[0, append()], [5, done]]),
        ("追加缺少资源字段", [[0, {"type": "append", "value": 1}], [0.1, {"type": "append", "items": None, "text": "空"}], [2, done]]),
        ("达到上限立即发送", [[0, append(*numbers[:47])], [0.1, append(47)], [0.1, append(48)], [0.1, done]]),
        ("单次超过上限", [[0, append(*numbers)], [0.1, append(1)]]), ("恰好上限", [[0, append(*numbers[:48])], [40, done]]),
        ("其他事件先交出待发资源", [[0, append(1, 2)], [0.2, {"type": "progress", "stage": "filtering", "value": 98}], [0.2, append(3)]]),
        ("结束时交出待发资源", [[0, append(1)], [0.2, append(2)]]), ("出错时丢弃待发资源", [[0, append(1)], [0.2, "raise"]]),
        ("等待后出错", [[16, "raise"]]),
        ("小替换原样发送", [[0, {"type": "replace", "items": numbers[:48], "stage": "filtered"}], [0, {**done, "items": numbers[:48]}]]),
        ("大替换拆批", [[0, append(1)], [0, {"type": "replace", "stage": "filtered", "items": numbers, "value": 100}], [0, {**done, "items": numbers}]]),
        ("替换为空时保留完成资源", [[0, {"type": "replace", "items": []}], [0, {**done, "items": [1]}]]),
        ("没有替换时保留完成资源", [[0, append(1)], [0, {**done, "items": [1]}]]),
        ("没有阶段的完成保留资源", [[0, {"type": "replace", "items": [1]}], [0, {"type": "done", "items": [1]}]]),
        ("中途完成不去重", [[0, {"type": "replace", "items": [1]}], [0, {"type": "done", "stage": "searching", "items": [1]}], [0, {**done, "items": [1], "total_items": 1}]]),
        ("替换前的完成", [[0, {**done, "items": [1]}], [0, {"type": "replace", "items": [1]}], [0, {**done, "items": [2]}]]),
        ("替换资源不是列表", [[0, {"type": "replace", "items": None, "text": "无"}], [0, done]]),
        ("文本与数字格式", [[0, {"type": "progress", "text": "引号\" 换行\n 反斜杠\\ \u2028 \U0001f600 \x01", "value": 33.33333333333333, "zero": 0.0, "big": 1e16, "small": 1e-7,
                              "nested": {"a": [], "b": {}, "c": [None, True, False]}}]]),
        ("未知类型", [[0, {"stage": "x"}], [0, {"type": "", "items": numbers[:60]}]]),
    ]
    return [{"name": name, "steps": steps} for name, steps in items]


def child_stream(payload: dict[str, Any]) -> dict[str, Any]:
    core.Runtime(payload)
    from app.api.endpoints import search as endpoint

    async def connected() -> bool:
        return False

    request = SimpleNamespace(url=SimpleNamespace(path="/x"), is_disconnected=connected)

    async def source(steps: list[Any]) -> Any:
        for wait, event in steps:
            if wait:
                await asyncio.sleep(wait)
            if event == "raise":
                raise RuntimeError("站点目录不可用")
            yield json.loads(json.dumps(event))

    async def collect(steps: list[Any]) -> list[Any]:
        loop = asyncio.get_running_loop()
        started, frames = loop.time(), []
        async for frame in endpoint._stream_search_events(request, source(steps)):
            frames.append([round(loop.time() - started, 3), frame])
        return frames

    scenarios = []
    for scenario in stream_scenarios():
        loop = VirtualLoop()
        try:
            scenarios.append({**scenario, "frames": loop.run_until_complete(collect(scenario["steps"]))})
        finally:
            loop.close()
    return {"flush": endpoint._SSE_APPEND_FLUSH_INTERVAL, "heartbeat": endpoint._SSE_HEARTBEAT_INTERVAL, "scenarios": scenarios}


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
def get(path: str, *query: tuple[str, str], user: str | None = "admin", **extra: Any) -> dict[str, Any]:
    return {"path": f"/search{path}", "query": [list(item) for item in query], "user": user, **extra}


def media_path(source: str | None = "themoviedb", media_id: str = "101", *query: tuple[str, str], stream: bool = False, **extra: Any) -> dict[str, Any]:
    chosen = [("media_source", source)] if source is not None else []
    return get(f"/media/{media_id}{'/stream' if stream else ''}", *chosen, *query, **extra)


def state_reads(*users: str) -> list[dict[str, Any]]:
    return [get("/last"), *[get("/last/context", user=user) for user in users or ("admin",)]]


def title_stream(keyword: str | None, *query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    return get("/title/stream", *([("keyword", keyword)] if keyword is not None else []), *query, **extra)


def manual_steps(page: str, key: str, *query: tuple[str, str], base: dict[str, Any] | None = None) -> dict[str, Any]:
    """续页请求；来源标识取自前一次响应的 ``sources[index]``。"""
    step = json.loads(json.dumps(base or title_stream("词")))
    step["query"] += [["manual_paging", "true"], ["page", page], *[list(item) for item in query]]
    if key:
        step["source_from"] = key
    return step


def api_scenarios() -> list[dict[str, Any]]:
    movie = {"recognize": MOVIE, "replies": {"1:0": reply(GOOD, WRONG), "2:0": reply(UHD)}}
    show = {"recognize": TV, "by_meta": {"Night Train": TV}, "replies": {"1:0": reply(*EP), "2:0": reply(r(2, "Night.Train.S02E03.1080p.WEB-DL-GRP"))}}
    groups = {"UserFilterRuleGroups": core.RULE_GROUPS, "CustomFilterRules": core.CUSTOM_RULES}
    secret = {"site_cookie": "fake-cookie", "site_ua": "fake-ua", "site_proxy": True, "labels": ["中字"], "page_url": "https://s1.example.org/d/1",
              "downloadvolumefactor": 0.0, "hit_and_run": True}
    detailed = r(1, "Star.Voyager.2024.1080p.BluRay.x264-GRP", "星海旅人 / 国语", **secret)
    manual = [("manual_paging", "1")]
    numbered = {f"1:{page}": reply(r(1, f"Star.Voyager.2024.Part{page}.1080p", enclosure=f"https://s1.example.org/dl/{page}"), more=True) for page in range(4)}
    sizes = {"page_sizes": {"1": 1, "2": 1}}
    failed = reply(outcome="error", error="站点请求失败")
    credentials = [{"user": None}, {"credential": "garbage"}, {"credential": "swapped"}, {"credential": "bearer"}, {"credential": "cookie"},
                   {"credential": "apikey"}, {"user": "ghost"}]
    paths = ["/last", "/last/context", "/title", "/title/stream", "/media/101", "/media/101/stream"]
    scenarios: list[dict[str, Any]] = [
        {"name": "权限", **movie, "steps": [get(path, ("media_source", "themoviedb"), ("keyword", "词"), **{"user": "alice", **credential})
                                          for path in paths for credential in credentials]},
        {"name": "先鉴权再校验", "steps": [get("/media/101", ("page", "x"), user=None), get("/title/stream", ("page", "x"), user=None)]},
        {"name": "没有搜索过", "steps": [*state_reads("admin", "alice"), get("/last", ("page", "1")), get("/last", ("count", "0")), get("/last", ("page", "x"), ("count", "-2"))]},
        {"name": "参数校验", **movie, "steps": [
            media_path(None), media_path("坏的 来源"), media_path(""), media_path("themoviedb", "101", ("page", "0"), ("count", "x")), media_path(None, "101", ("page", "x")),
            media_path(None, stream=True), media_path("plugin source:invalid", stream=True), media_path("themoviedb", "101", ("manual_paging", "maybe"), ("page", "1.5"), stream=True),
            get("/title", ("page", "abc")), get("/title", ("page", "1.0")), get("/title", ("page", "")), get("/title/stream", ("page", ""), ("manual_paging", "")),
            get("/title/stream", ("manual_paging", "2"), ("page", "z")), get("/title", ("keyword", "词"), ("count", "x"))]},
        {"name": "无效取值", **movie, "steps": [
            *[step(("mtype", "综艺"), ("sites", "1")) for step in STREAMS_AND_PLAIN], *[step(("sites", "1,x")) for step in STREAMS_AND_PLAIN],
            *[step(("sites", ",1,,2,")) for step in STREAMS_AND_PLAIN], *[step(("sites", " 1 , +2,1_0")) for step in STREAMS_AND_PLAIN],
            *[step(("sites", "１")) for step in STREAMS_AND_PLAIN], *[step(("mtype", " MOVIE "), ("sites", "")) for step in STREAMS_AND_PLAIN],
            media_path("themoviedb", "101", ("season", "一")), media_path("themoviedb", "101", ("season", "x"), stream=True), media_path("themoviedb", "101", ("season", "")),
            media_path("themoviedb", "0", ("sites", "x")), media_path("themoviedb", "0", ("sites", "x"), stream=True), get("/title/stream", *manual, ("keyword", "词"), ("mtype", "x")),
            get("/title/stream", *manual, ("keyword", "词"), ("sites", "x"))]},
        {"name": "媒体身份", "recognize": None, "steps": [
            media_path(source, media_id, stream=stream) for source, media_id in (
                ("themoviedb", "101"), ("tmdb", "101"), ("douban", "26"), ("bangumi", "8"), ("anilist", "77"), ("imdb", "tt0000101"), ("tvdb", "55"),
                ("plugin_source", "a:b"), ("PLUGIN_SOURCE", "a"), ("themoviedb", "0"), ("themoviedb", "%20"), ("themoviedb", "%20101%20"), ("douban", "%E6%98%9F"))
            for stream in (False, True)] + state_reads()},
        {"name": "按标题", "config": {"SearchFilterRuleGroups": None}, "replies": {"1:0": reply(detailed, WRONG), "2:0": reply(UHD)}, "steps": [
            get("/title", ("keyword", "Star Voyager")), *state_reads("admin", "alice"), get("/last", ("page", "2"), ("count", "2")), get("/last", ("count", "1")),
            get("/last", ("page", "9")), title_stream("Star Voyager", ("sites", "2"), ("mtype", "movie"), user="alice"), *state_reads("admin", "alice")]},
        {"name": "按标题的分页", "replies": {"1:2": reply(GOOD), "1:-1": reply(LOW)}, "sites": [site(1)], "steps": [
            get("/title", ("keyword", "词"), ("page", "2")), get("/title", ("keyword", "词"), ("page", "-1")), title_stream("词", ("page", "2")),
            get("/title", ("keyword", "词"), ("page", "2"), ("count", "1"))]},
        {"name": "浏览首页", "replies": {"1:0": reply(GOOD)}, "steps": [get("/title"), *state_reads(), title_stream(None), title_stream("", *manual), *state_reads()]},
        {"name": "搜索词是媒体编号", "replies": {"1:0": reply(GOOD)}, "steps": [get("/title", ("keyword", "tmdb:101")), *state_reads()]},
        {"name": "按标题过滤", "config": {**groups, "SearchFilterRuleGroups": ["清晰度"]}, "replies": {"1:0": reply(GOOD, LOW), "2:0": reply(UHD)}, "steps": [
            get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), *state_reads()]},
        {"name": "规则清空结果", "config": {**groups, "SearchFilterRuleGroups": ["清晰度"]}, "replies": {"1:0:有": reply(GOOD), "1:0:无": reply(LOW)}, "steps": [
            get("/title", ("keyword", "有")), get("/title", ("keyword", "无")), *state_reads(), title_stream("无"), *state_reads()]},
        {"name": "规则无效", "config": {**groups, "SearchFilterRuleGroups": ["坏规则", "未知规则", "不存在", "仅电影"]}, "replies": {"1:0": reply(GOOD)}, "recognize": MOVIE, "steps": [
            get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), media_path("themoviedb", "101", *manual, stream=True)]},
        {"name": "没有结果", "recognize": MOVIE, "steps": [
            get("/title", ("keyword", "无")), title_stream("无"), title_stream("无", *manual), media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True),
            *state_reads()]},
        {"name": "没有站点", "sites": [], "recognize": MOVIE, "steps": [
            get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True)]},
        {"name": "没有结果保留上次结果", "replies": {"1:0:有": reply(GOOD)}, "steps": [
            get("/title", ("keyword", "有")), get("/title", ("keyword", "无")), *state_reads(), title_stream("无"), *state_reads()]},
        {"name": "站点失败", "recognize": MOVIE, "replies": {"1:0": failed, "2:0": reply(UHD)}, "steps": [
            get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True)]},
        {"name": "全部站点失败", "recognize": MOVIE, "replies": {"1:0": failed, "2:0": reply(outcome="deferred", error="冷却中")}, "steps": [
            get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True)]},
        {"name": "站点目录不可用", "recognize": MOVIE, "replies": {"1:0": reply(GOOD)}, "steps": [
            get("/title", ("keyword", "之前")), *[{**step, "fail": "sites"} for step in (
                get("/title", ("keyword", "词")), title_stream("词"), title_stream("词", *manual), media_path(), media_path(stream=True),
                media_path("themoviedb", "101", *manual, stream=True))], *state_reads()]},
        {"name": "识别服务出错", "steps": [*[{**step, "fail": "recognize"} for step in (
            media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True))], *state_reads()]},
        {"name": "识别失败保留结果缓存", "recognize": None, "replies": {"1:0": reply(GOOD)}, "steps": [
            get("/title", ("keyword", "之前")), media_path(), *state_reads(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True), *state_reads()]},
        {"name": "按媒体", **movie, "steps": [
            media_path(), *state_reads(), media_path("themoviedb", "101", ("page", "2"), ("count", "1"), ("sites", "2,1"), ("mtype", "movie")), *state_reads(),
            media_path(stream=True, user="alice"), *state_reads("admin", "alice")]},
        {"name": "按编号", "recognize": MOVIE, "replies": {"1:0:tt0000101": reply(r(1, "Whatever.2020", None, media_source="imdb", media_id="tt0000101"))}, "steps": [
            media_path("themoviedb", "101", ("area", "imdbid")), media_path("themoviedb", "101", ("area", "imdbid"), stream=True), media_path("themoviedb", "101", ("area", "imdbid"), *manual, stream=True),
            media_path("themoviedb", "101", ("area", ""), stream=True), media_path("themoviedb", "101", ("area", ""), *manual, stream=True), *state_reads()]},
        {"name": "指定季", **show, "steps": [
            media_path("themoviedb", "202", ("season", "1"), ("mtype", "tv")), media_path("themoviedb", "202", ("season", "2"), stream=True), *state_reads(),
            media_path("themoviedb", "202", ("season", "0"), ("mtype", "电视剧"), *manual, stream=True), media_path("themoviedb", "202", ("season", "2"), *manual, stream=True), *state_reads()]},
        {"name": "补全别名", "recognize": {**MOVIE, "names": []}, "supplement": MOVIE, "replies": {"1:0:星際旅人": reply(GOOD)}, "steps": [
            media_path(), media_path(stream=True), media_path("themoviedb", "101", *manual, stream=True), *state_reads()]},
        {"name": "手动分页", "sites": [site(1), site(2)], **sizes, "replies": {**numbered, "2:0": reply(UHD, more=False), "2:1": reply(more=False)},
         "plugins": {"词": [LOW]}, "steps": [
            manual_steps("0", ""), *state_reads(), manual_steps("1", "站点1"), manual_steps("2", "站点1"), manual_steps("1", "站点2"), manual_steps("0", "plugin"), manual_steps("1", "plugin"),
            manual_steps("100", "站点1"), manual_steps("99", "站点1"), *state_reads()]},
        {"name": "重复页按末页处理", "sites": [site(1)], **sizes, "replies": {"1:0": reply(GOOD, more=True), "1:1": reply(GOOD, more=True), "1:2": reply(LOW, more=True)}, "steps": [
            manual_steps("0", ""), manual_steps("1", "站点1"), manual_steps("2", "站点1")]},
        {"name": "空页与重试", "sites": [site(1)], **sizes, "replies": {"1:0": reply(GOOD, more=True), "1:1": failed, "1:3": reply()}, "steps": [
            manual_steps("0", ""), manual_steps("1", "站点1"), manual_steps("2", "站点1"), {**manual_steps("1", "站点1"), "replies": {"1:1": reply(LOW, more=True)}},
            manual_steps("4", "站点1"), manual_steps("3", "站点1")]},
        {"name": "摘要失效时补读上一页", "sites": [site(1)], **sizes, "replies": numbered, "steps": [
            manual_steps("0", ""), manual_steps("3", "站点1"), manual_steps("-5", "站点1")]},
        {"name": "手动分页只看指定页", "sites": [site(1)], "replies": {"1:0": reply(GOOD)}, **sizes, "steps": [
            manual_steps("2", ""), manual_steps("-1", "")]},
        {"name": "来源标识无效", "recognize": MOVIE, **sizes, "steps": [
            *[title_stream("词", *manual, ("source", source)) for source in ("bad", "WyIxIiwgIiIsICJiIl0", "")],
            title_stream("词", *manual, ("source", "WyI5IiwgImEiLCAiYiJd")), title_stream("词", *manual, ("source", "WyIiLCAiYSIsICJiIl0")),
            media_path("themoviedb", "101", *manual, ("source", "bad"), stream=True), title_stream("词", ("source", "bad")), *state_reads()]},
        {"name": "手动分页换名", "recognize": MOVIE, "sites": [site(1), site(2, language="en")], **sizes, "plugins": {"星際旅人": [UHD]}, "replies": {"1:0:星際旅人": reply(GOOD, more=True)}, "steps": [
            media_path("themoviedb", "101", *manual, stream=True), *state_reads(),
            manual_steps("1", "站点1", base=media_path(stream=True))]},
        {"name": "手动分页一次请求全部名称", "recognize": MOVIE, "settings": {"multiple": True}, "sites": [site(1)], **sizes, "replies": {"1:0": reply(GOOD, WRONG), "1:0:星際旅人": failed}, "steps": [
            media_path("themoviedb", "101", *manual, stream=True)]},
        {"name": "手动分页的诊断", "config": {**groups, "SearchFilterRuleGroups": ["清晰度", "空规则", "仅剧集", "仅电影"]}, "recognize": MOVIE,
         "sites": [site(1), site(2), site(3)], **sizes, "replies": {"1:0": reply(GOOD, LOW, WRONG), "2:0": reply(outcome="skipped"), "3:0": reply(outcome="deferred", error="冷却中")}, "steps": [
            media_path("themoviedb", "101", *manual, stream=True), title_stream("词", *manual), *state_reads(), get("/title", ("keyword", "词")), *state_reads()]},
        {"name": "按用户隔离", "recognize": MOVIE, "replies": {"1:0": reply(GOOD)}, "steps": [
            title_stream("甲", *manual, user="admin"), get("/title", ("keyword", "乙"), user="alice"), *state_reads("admin", "alice"),
            get("/last/context", credential="apikey")]},
        {"name": "并发搜索以最后写入为准", "replies": {"1:0:先": reply(GOOD), "1:0:后": reply(UHD)}, "steps": [
            {**title_stream("先"), "hold": "1:0:先", "during": [title_stream("后", user="alice"), *state_reads("admin", "alice")]}, *state_reads("admin", "alice")]},
        {"name": "同一用户的并发搜索", "recognize": MOVIE, "replies": {"1:0:先": reply(GOOD), "1:0": reply(UHD)}, "steps": [
            {**get("/title", ("keyword", "先")), "hold": "1:0:先", "during": [media_path(stream=True), *state_reads()]}, *state_reads()]},
        {"name": "并发时没有结果的一方", "replies": {"1:0:后": reply(UHD)}, "steps": [
            {**get("/title", ("keyword", "先")), "hold": "1:0:先", "during": [title_stream("后")]}, *state_reads()]},
        {"name": "断开取消搜索", "recognize": MOVIE, "replies": {"1:0": reply(GOOD), "2:0": reply(UHD)}, "steps": [
            get("/title", ("keyword", "之前")), {**title_stream("词"), "hold": "2:0:词", "disconnect": True}, *state_reads(),
            {**media_path(stream=True), "hold": "1:0:星海旅人", "disconnect": True}, *state_reads()]},
    ]
    return [{"sites": [site(1), site(2)], **scenario} for scenario in scenarios]


def _plain_title(*query: tuple[str, str]) -> dict[str, Any]:
    return get("/title", ("keyword", "词"), *query)


STREAMS_AND_PLAIN = [
    _plain_title, lambda *query: title_stream("词", *query), lambda *query: media_path("themoviedb", "101", *query),
    lambda *query: media_path("themoviedb", "101", *query, stream=True)]


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    runtime = core.Runtime(payload)
    from app import factory
    from app.adapters.cache.backends import AsyncFileBackend, FileBackend
    from app.adapters.web.security import access
    from app.api.endpoints import search as endpoint
    from app.api.response import ResponseAPIRoute
    from app.application.configuration import TokenRuntimeConfig
    from app.application.security import token as token_module
    from app.chain.search import manual, media
    from app.runtime.cache import Cache
    from app.schemas.token import TokenPayload
    from fastapi import FastAPI, HTTPException
    from fastapi.exceptions import RequestValidationError

    config = TokenRuntimeConfig(secret_key="contract-secret-key-0123456789abcdef", resource_secret_key="contract-resource-key-0123456789abcdef",
                                access_token_expire_minutes=60, resource_access_token_expire_seconds=600)
    token_module._token_config = lambda: config
    original = access.get_runtime_setting
    access.get_runtime_setting = lambda name, *args: {
        "API_TOKEN": API_TOKEN, "RESOURCE_SECRET_KEY": config.resource_secret_key, "RESOURCE_ACCESS_TOKEN_EXPIRE_SECONDS": 600}.get(name) or original(name, *args)

    def validate(token: Any) -> None:
        if any(user.get("disabled") and user["id"] == token.sub for user in USERS.values()):
            raise PermissionError("用户不存在或已禁用")

    access.set_token_identity_validator(validate)
    access.set_superuser_token_payload_provider(lambda: TokenPayload(sub=1, username="admin", super_user=True, level=1, purpose="authentication"))
    cookie_name = access.resource_token_cookie.model.name

    def credential(step: dict[str, Any]) -> dict[str, str]:
        kind = step.get("credential", "login")
        if step["user"] is None:
            return {}
        if kind == "garbage":
            return {"authorization": "Bearer abc", "cookie": f"{cookie_name}=abc"}
        if kind == "apikey":
            return {"x-api-key": API_TOKEN}
        user = USERS[step["user"]]
        bearer, cookie = (token_module.create_access_token(userid=user["id"], username=user["name"], super_user=user["is_superuser"], purpose=purpose)
                          for purpose in ("authentication", "resource"))
        if kind == "swapped":
            bearer, cookie = cookie, bearer
        return {**({"authorization": f"Bearer {bearer}"} if kind != "cookie" else {}), **({"cookie": f"{cookie_name}={cookie}"} if kind != "bearer" else {})}

    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/search")
    endpoint._SSE_APPEND_FLUSH_INTERVAL, endpoint._SSE_HEARTBEAT_INTERVAL = 30, 60

    class ApiStage(core.Stage):
        """在搜索替身上增加挂起、出错与手动分页的编号。"""

        def __init__(self, scenario: dict[str, Any], root: str) -> None:
            super().__init__(runtime, scenario)
            self.held, self.release = asyncio.Event(), asyncio.Event()
            self.hold, self.fail, self.number = None, None, 0
            self.chain.filecache, self.chain.async_filecache = FileBackend(base=Path(root)), AsyncFileBackend(base=Path(root))
            # 手动分页在线程里请求；每页单独完成，诊断里的站点顺序不受集合遍历影响。
            self.chain.search_site_torrents, self.chain.search_plugin_torrents = self.slowly(self.search), self.slowly(self.plugin)
            endpoint.SearchChain = lambda: self.chain
            media.MediaChain = manual.MediaChain = self.media_chain
            manual.uuid4 = self.search_id
            directory = runtime.provider.SitesHelper()

            def sync_sites() -> Any:
                if self.fail == "sites":
                    raise RuntimeError("站点目录不可用")
                return directory.get_indexers()

            async def async_sites() -> Any:
                return sync_sites()

            helper = SimpleNamespace(get_indexers=sync_sites, async_get_indexers=async_sites)
            runtime.provider.SitesHelper = lambda: helper

        @staticmethod
        def slowly(call: Any) -> Any:
            def wrapper(**kwargs: Any) -> Any:
                time.sleep(0.01)
                return call(**kwargs)

            return wrapper

        def search_id(self) -> Any:
            self.number += 1
            return SimpleNamespace(hex=f"{self.number:032x}")

        def media_chain(self) -> Any:
            chain = super().media_chain()
            recognize = chain.async_recognize_media

            async def async_recognize(**kwargs: Any) -> Any:
                found = await recognize(**kwargs)
                if self.fail == "recognize":
                    raise RuntimeError("识别服务不可用")
                return found

            return SimpleNamespace(**{**vars(chain), "async_recognize_media": async_recognize})

        async def async_search(self, **kwargs: Any) -> Any:
            if self.hold and self.hold == f"{kwargs['site']['id']}:{kwargs['page']}:{kwargs['keyword']}":
                self.calls.append(["search", kwargs["site"]["id"], kwargs["keyword"], plain(kwargs["mtype"]), kwargs["page"]])
                self.hold = None
                self.held.set()
                try:
                    await self.release.wait()
                except asyncio.CancelledError:
                    self.calls.append(["cancelled", kwargs["site"]["id"]])
                    raise
                before = len(self.calls)
                found = self.search(**kwargs)
                del self.calls[before:]
                return found
            return await super().async_search(**kwargs)

    async def request(step: dict[str, Any], disconnect: asyncio.Event | None = None) -> dict[str, Any]:
        """直接驱动 ASGI 应用；断开时像服务器一样投递 ``http.disconnect``。"""
        from urllib.parse import unquote, urlencode

        path = f"/api/v1{step['path']}"
        sent: dict[str, Any] = {"body": b""}
        first = True

        async def receive() -> dict[str, Any]:
            nonlocal first
            if first:
                first = False
                return {"type": "http.request", "body": b"", "more_body": False}
            await (disconnect or asyncio.Event()).wait()
            return {"type": "http.disconnect"}

        async def send(message: dict[str, Any]) -> None:
            if message["type"] == "http.response.start":
                sent["status"], sent["headers"] = message["status"], {k.decode(): v.decode() for k, v in message["headers"]}
            else:
                sent["body"] += message.get("body", b"")

        headers = [(b"host", b"testserver"), *[(k.encode(), v.encode()) for k, v in credential(step).items()]]
        scope = {"type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"}, "http_version": "1.1", "method": "GET", "scheme": "http",
                 "path": unquote(path), "raw_path": path.encode(), "query_string": urlencode([tuple(item) for item in step["query"]]).encode(), "root_path": "",
                 "headers": headers, "client": ("127.0.0.1", 1), "server": ("testserver", 80)}
        try:
            await app(scope, receive, send)
        except Exception:  # noqa: BLE001  应用外层在写出 500 之后仍会抛出
            if sent.get("status") != 500:
                raise
        names = ("x-total-count", "x-result-count", "x-page", "x-page-size", "content-type", "cache-control", "x-accel-buffering", "www-authenticate")
        out: dict[str, Any] = {"status": sent["status"], "headers": {name: sent["headers"][name] for name in names if name in sent["headers"]}}
        if sent["headers"].get("content-type", "").startswith("text/event-stream"):
            frames = sent["body"].decode().split("\n\n")
            assert frames.pop() == "", "事件流应以空行结束"
            assert all(frame.startswith("data: ") for frame in frames)
            out["events"] = [json.loads(frame[6:]) for frame in frames]
        else:
            out["json"] = json.loads(sent["body"])
        return out

    async def run(stage: Any, step: dict[str, Any], sources: dict[str, str]) -> dict[str, Any]:
        """执行一步；``during`` 在站点请求挂起期间执行，``disconnect`` 在挂起后断开。"""
        sent = {**step, "query": [list(item) for item in step["query"]]}
        if key := step.get("source_from"):
            sent["query"].append(["source", sources[key]])
        stage.fail = step.get("fail")
        stage.scenario = {**stage.scenario, "replies": {**stage.scenario.get("replies", {}), **step.get("replies", {})}}
        start = len(stage.calls)
        nested: list[Any] = []
        if step.get("hold"):
            stage.held.clear()
            stage.release.clear()
            stage.hold = step["hold"]
            gone = asyncio.Event()
            task = asyncio.create_task(request(sent, gone))
            await asyncio.wait_for(stage.held.wait(), 10)
            if step.get("disconnect"):
                gone.set()
            for inner in step.get("during", []):
                nested.append(await run(stage, inner, sources))
            if not step.get("disconnect"):
                stage.release.set()
            response = await asyncio.wait_for(task, 10)
        else:
            response = await request(sent)
        for event in response.get("events", []):
            for item in event.get("sources", []):
                name = item["site_name"] or "plugin"
                sources[name] = item["source"]
        result = {**{k: v for k, v in step.items() if k != "during"}, "response": response, "calls": stage.calls[start:]}
        if nested:
            result["during"] = nested
        return result

    async def scenario_run(scenario: dict[str, Any]) -> dict[str, Any]:
        root = tempfile.mkdtemp(prefix="mp74-")
        try:
            Cache().clear(region="search.manual.pages")
            stage = ApiStage({**scenario, "settings": {"threadpool": 1, **scenario.get("settings", {})}}, root)
            sources: dict[str, str] = {}
            steps = [await run(stage, step, sources) for step in scenario["steps"]]
            return {**core.normalized(scenario, runtime), "steps": steps}
        finally:
            shutil.rmtree(root)

    async def everything() -> list[Any]:
        return [await scenario_run(scenario) for scenario in api_scenarios()]

    return {"timezone": core.TZ, "now": core.NOW, "users": USERS, "api_token": API_TOKEN, "scenarios": asyncio.run(everything())}


CHILDREN = {"rules": child_rules, "stream": child_stream, "api": child_api}


# ---------------------------------------------------------------------------
# 详情补全
# ---------------------------------------------------------------------------
def supplement_document(python_repo: str) -> dict[str, Any]:
    recognition = _load("export_recognition_contract")
    for old, new in (
        ("recognize_plugin_first=settings.RECOGNIZE_PLUGIN_FIRST,", "recognize_plugin_first=settings.RECOGNIZE_PLUGIN_FIRST,\n            search_source=settings.SEARCH_SOURCE,"),
        ("    raise ValueError(kind)\n", """    if kind == "supplement":
        chain = make_chain("media")
        media = MediaInfo()
        if "media" in call:
            media.from_dict(call["media"])
        else:
            media = await chain.async_recognize_media(
                media_source=media_source(call["media_source"]), media_id=call["media_id"], mtype=media_type(call.get("mtype")),
                episode_group=call.get("episode_group"))
        return {"media": media_dict(await chain.async_supplement_media_info(media)), "meta": None}
    raise ValueError(kind)
"""),
    ):
        if recognition.CHILD_CODE.count(old) != 1:
            raise SystemExit(f"识别契约脚本已变化，找不到唯一的插入点：{old}")
        recognition.CHILD_CODE = recognition.CHILD_CODE.replace(old, new)
    recognition.GENERATOR = GENERATOR
    scenario, tmdb, frodo, js, ok = recognition.scenario, recognition.tmdb, recognition.frodo, recognition.js, recognition.ok

    def by_id(source: str, media_id: str, mtype: str | None = None, **extra: Any) -> dict[str, Any]:
        return {"target": "supplement", "media_source": source, "media_id": media_id, "mtype": mtype, **extra}

    dune = {"id": 438631, "title": "沙丘", "original_title": "Dune: Part One", "release_date": "2021-09-15", "genre_ids": [878, 12],
            "original_language": "en", "overview": "", "popularity": 1.0, "vote_average": 7.8, "vote_count": 1, "adult": False, "poster_path": None,
            "backdrop_path": None}
    detail = {**{key: value for key, value in dune.items() if key != "genre_ids"}, "genres": [{"id": 878, "name": "科幻"}, {"id": 12, "name": "冒险"}],
              "imdb_id": "tt1160419", "belongs_to_collection": {"id": 726871, "name": "沙丘（系列）"}, "status": "Released", "runtime": 155,
              "production_countries": [{"iso_3166_1": "US", "name": "United States of America"}], "origin_country": ["US"], "spoken_languages": [],
              "alternative_titles": {"titles": [{"iso_3166_1": "HK", "title": "沙丘瀚戰", "type": ""}, {"iso_3166_1": "TW", "title": "沙丘", "type": ""}]},
              "translations": {"translations": []}, "credits": {"cast": [], "crew": []}, "images": {"backdrops": [], "posters": [], "logos": []},
              "external_ids": {"imdb_id": "tt1160419"}, "release_dates": {"results": []}}
    dune_tmdb = [tmdb("/search/movie", js({"page": 1, "results": [dune], "total_pages": 1, "total_results": 1})), tmdb("/movie/438631", js(detail))]
    html = {"status": 200, "text": "<html>验证</html>", "content_type": "text/html; charset=utf-8"}
    fight_club = [tmdb("/movie/550", ok("tmdb", "movie_550"))]
    # 按季匹配时会逐个核对搜索结果里的其他剧集。
    others = [tmdb(f"/tv/{number}", recognition.TMDB_NOT_FOUND) for number in (313028, 313024, 65242, 224499)]
    first = {**recognition.DOUBAN_EXPORT.AOT_S2_DETAIL, "id": "26584183", "title": "进击的巨人", "aka": ["進擊的巨人"]}
    aot_first = [frodo("/tv/26584183", js(first)), frodo("/tv/26584183/celebrities", js(recognition.DOUBAN_EXPORT.AOT_S2_CELEBRITIES))]
    scenarios = [
        scenario("douban_movie", "豆瓣主来源：按标识取豆瓣别名，按标题匹配 TMDB 并补上标准字段。", [by_id("douban", "3001114")],
                 recognition.DUNE_DOUBAN + dune_tmdb),
        scenario("tmdb_movie", "TMDB 主来源：同源按标识再识别一次，豆瓣按标题匹配不到时没有补充。", [by_id("themoviedb", "550", "电影")],
                 fight_club + [frodo("/search/weixin", js({"items": []}))]),
        scenario("only_tmdb", "只启用 TMDB 时不查豆瓣。", [by_id("themoviedb", "550", "电影")], fight_club, settings={"SEARCH_SOURCE": "themoviedb"}),
        scenario("only_douban", "只启用豆瓣时不补 TMDB 标准字段。", [by_id("douban", "3001114")], recognition.DUNE_DOUBAN, settings={"SEARCH_SOURCE": "douban"}),
        scenario("all_sources", "来源配置为空表示全部启用。", [by_id("douban", "3001114")], recognition.DUNE_DOUBAN + dune_tmdb, settings={"SEARCH_SOURCE": ""}),
        scenario("no_known_source", "启用的来源都没有补充能力。", [by_id("themoviedb", "550", "电影")], fight_club, settings={"SEARCH_SOURCE": "plugin_x"}),
        scenario("douban_failure", "豆瓣返回验证页时该来源的异常被隔离，其余补充照常。", [by_id("themoviedb", "550", "电影")],
                 fight_club + [frodo("/search/weixin", html)]),
        scenario("tmdb_failure", "TMDB 不可用时保留豆瓣别名，不补标准字段。", [by_id("douban", "3001114")],
                 recognition.DUNE_DOUBAN + [tmdb(path, {"status": 401, "material": "tmdb/invalid_api_key"})
                                            for path in ("/search/movie", "/search/tv", "/search/multi")]),
        scenario("douban_season", "豆瓣剧集带季号与季年份匹配 TMDB。", [by_id("douban", "26816519", "电视剧")], recognition.AOT_DOUBAN + recognition.AOT + others),
        scenario("tmdb_season", "TMDB 剧集没有季号时豆瓣按剧名匹配；指定剧集组时再识别沿用剧集组。",
                 [by_id("themoviedb", "1429", "电视剧"), by_id("themoviedb", "1429", "电视剧", episode_group=recognition.AOT_GROUP)],
                 recognition.AOT_DOUBAN + recognition.AOT + aot_first),
        scenario("raw_media", "主来源没有补充能力、类型不是影视或没有标题时的查询。",
                 [{"target": "supplement", "media": {**DOUBAN, "media_source": "plugin_x", "title": "沙丘", "original_title": "Dune", "year": "2021"}},
                  {"target": "supplement", "media": {"type": "未知", "title": "沙丘", "media_source": "themoviedb", "media_id": "438631", "tmdb_id": 438631}},
                  {"target": "supplement", "media": {"type": "电影", "media_source": "plugin_x", "media_id": "k"}}],
                 recognition.DUNE_DOUBAN + dune_tmdb),
    ]
    recorded = recognition._run_child(python_repo, scenarios)  # noqa: SLF001
    cases = [{**item, **record} for item, record in zip(scenarios, recorded["scenarios"], strict=True)]
    items = {"scenarios": len(cases), "calls": sum(len(case["calls"]) for case in cases), "requests": sum(len(case["requests"]) for case in cases)}
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "items": items, **{"count": items["scenarios"], "calls": items["calls"], "requests": items["requests"]},
        "fake_api_key": recognition.FAKE_KEY, "fake_api_key2": recognition.FAKE_KEY2, "fake_user_uid": recognition.FAKE_UID,
        "load_ts": recognition.LOAD_TS, "call_ts": recognition.CALL_TS, "timezone": recognition.TIMEZONE,
        "baseline_settings": recognition.BASELINE, "constants": recorded["constants"]})
    return {"meta": meta, "materials": recognition._used_materials(scenarios), "scenarios": cases}  # noqa: SLF001


def steps_of(steps: list[Any]) -> int:
    return sum(1 + steps_of(step.get("during", [])) for step in steps)


def count(name: str, value: Any) -> int:
    return sum(steps_of(item["steps"]) for item in value) if name == "requests" else len(value)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        os.environ["TZ"] = core.TZ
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
    for mode in CHILDREN:
        data = transfer._run_child(mode, python_repo)  # noqa: SLF001
        items = {name: count(name, value) for name, value in data.items() if isinstance(value, list)}
        if mode == "api":
            items["requests"] = count("requests", data["scenarios"])
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{mode}.json").write_text(core.dump({"meta": meta, **data}), encoding="utf-8")
        print(f"{mode}：{items}")
    document = supplement_document(python_repo)
    (output / "supplement.json").write_text(core.dump(document), encoding="utf-8")
    print(f"supplement：{document['meta']['items']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
