#!/usr/bin/env python3
"""导出 TMDB 与豆瓣资料接口的契约（工单 #89），供 Rust 移植对照。

在 Python 版（MoviePilot 5e9c74d）的虚拟环境中运行，调用真实端点、处理链与 TMDB、豆瓣模块：

- ``details.json``：季、集、相似、推荐、合集、演员、人物、参演作品与豆瓣详情。上游由本机模拟代理按场景应答（同识别契约），
  记录状态码、响应体、数量响应头、发出的请求与被隔离的模块异常。标了 ``silent`` 的场景上游只接受连接、不应答，记录连接次数。
  标了 ``deviation`` 的场景 Rust 有意不同，响应相同：``paths`` 为 Rust 应发出的请求路径，``connections`` 为连接次数；
- ``cache.json``：TMDB 识别缓存的查看、删除与清空。条目由真实 ``TmdbCache.update`` 写入，另记录每次请求后剩下的键。

不访问外网，不需要数据库。

用法::

    /home/user/MoviePilot/.venv/bin/python scripts/export_media_details_contract.py \
        --python-repo /home/user/MoviePilot --output-dir contracts/media_details
"""

import argparse
import copy
import importlib.util
import json
import os
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import quote

SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


api = _load("export_media_api_contract")
rec, transfer = api.rec, api.transfer
GENERATOR = "scripts/export_media_details_contract.py"
ADMIN, USER, ANONYMOUS = "admin", "user", api.ANONYMOUS
MOVIE, TV, GROUP = api.MOVIE, api.TV, rec.AOT_GROUP
HEADERS = ("x-page", "x-page-size", "x-result-count", "x-total-count", "allow", "location")
get, ok, js, tmdb, frodo = api.get, rec.ok, rec.js, rec.tmdb, rec.frodo
HTML = {"status": 200, "text": "<html>验证</html>", "content_type": "text/html; charset=utf-8"}
BROKEN = js({"status_code": 11, "status_message": "Internal error"}, 500)
KEY_ERROR = {"status": 401, "material": "tmdb/invalid_api_key"}
LIMITED = js({"status_code": 25, "status_message": "Your request count is over the allowed limit."}, 429, headers={"X-RateLimit-Remaining": "0"})


TIMEOUT_REASON = ("Python 经代理请求 HTTPS 时，超时绕过 raise_exception=False 直接抛出，跳过了 TMDB 客户端“未取得响应时重试一次”的规则，也不再算连接失败"
                  "（识别时会当成没有匹配写进缓存）；不经代理时照常重试。Rust 一律重试一次，响应相同。")


def page(number: Any = None, count: Any = None) -> list[tuple[str, str]]:
    return [(name, str(value)) for name, value in (("page", number), ("count", count)) if value is not None]


def windows(path: str) -> list[dict[str, Any]]:
    """``page``、``count`` 的边界：越界、零、负数、很大的数与无效值。"""
    pairs = [(1, 2), (2, 2), (3, 1), (99, None), (0, 1), (-1, 2), (1, 0), (2, -5), (None, 1), (2, None), (10**15, 10**15), ("x", "1.5"), ("", ""), ("+1", " 2 ")]
    return [get(path), *[get(path, *page(*pair)) for pair in pairs]]


def many(template: dict[str, Any], count: int, **fields: Any) -> list[dict[str, Any]]:
    """``count`` 条编号不同的条目。"""
    return [{**template, "id": 9000 + index, **{key: value(index) for key, value in fields.items()}} for index in range(count)]


# ---------------------------------------------------------------------------
# details：输入
# ---------------------------------------------------------------------------
def tmdb_detail_scenarios() -> list[dict[str, Any]]:
    material = rec.MATERIAL["tmdb"]
    similar = material["movie_550_similar"]["results"][0]
    actor = {"adult": False, "gender": 2, "id": 819, "known_for_department": "Acting", "name": "爱德华·诺顿", "original_name": "Edward Norton", "popularity": 7.861,
             "profile_path": "/8nytsqL59SFJTVYVrN72k6qkGgJ.jpg", "cast_id": 4, "character": "Narrator", "credit_id": "52fe4250c3a36847f80149f3", "order": 0}
    credits = js({"id": 550, "cast": many(actor, 30, name=lambda i: f"演员{i}", order=lambda i: i), "crew": [{**actor, "job": "Director"}]})
    seasonal = copy.deepcopy(material["tv_1396_season_1"])
    crew = {key: actor[key] for key in ("adult", "gender", "id", "known_for_department", "name", "original_name", "popularity", "profile_path", "credit_id")}
    seasonal["episodes"][0].update(crew=[{**crew, "department": "Directing", "job": "Director", "extra": 1}],
                                   guest_stars=[{**crew, "character": "客串", "order": 500}, {"id": "7", "order": 1.0}])
    seasonal["episodes"][1].update(crew=None, guest_stars=None, runtime=None, vote_average=8)
    bad_episode = copy.deepcopy(seasonal)
    bad_episode["episodes"][1]["name"] = 5
    bad_seasons = {"id": 71, "name": "x", "seasons": [{"season_number": 1, "name": ["x"]}]}
    odd_seasons = {"id": 72, "name": "x", "seasons": [{"season_number": None, "name": "无季号"}, {"season_number": "2", "episode_count": "8", "vote_average": 7},
                                                      {"name": "缺季号"}, {"season_number": 0, "name": "特别篇", "extra": 1}]}
    invalid_media = {"results": [similar, {**similar, "original_title": 5}]}
    kinds = ["movie", "tv", MOVIE, TV, " Movie ", "TV", "系列", "未知", "unknown", "collection", "动画", "movies", "all", "%20"]
    media_paths = ("/movie/{id}/similar", "/tv/{id}/similar", "/movie/{id}/recommendations", "/tv/{id}/recommendations", "/collection/{id}", "/movie/{id}/credits",
                   "/tv/{id}/credits", "/person/{id}", "/person/{id}/movie_credits", "/person/{id}/tv_credits", "/tv/{id}", "/tv/{id}/season/1", "/tv/episode_group/g{id}")

    def every(number: int) -> list[dict[str, Any]]:
        """同一编号的全部 TMDB 资料接口。"""
        return [get(f"/tmdb/{name}/{number}/{kind}") for name in ("similar", "recommend", "credits") for kind in ("movie", "tv")] + [
            get(f"/tmdb/{name}/{number}") for name in ("collection", "person", "person/credits", "seasons")] + [
            get(f"/tmdb/{number}/1"), get(f"/tmdb/{number}/1", ("episode_group", f"g{number}"))]

    def failing(answer: dict[str, Any], number: int) -> list[dict[str, Any]]:
        return [tmdb(path.format(id=number), answer) for path in media_paths]

    return [
        {"name": "similar", "routes": [tmdb("/movie/550/similar", ok("tmdb", "movie_550_similar")), tmdb("/tv/550/similar", rec.EMPTY_SEARCH)], "requests": [
            *windows("/tmdb/similar/550/movie"), *[get(f"/tmdb/similar/550/{kind}") for kind in kinds]]},
        {"name": "similar_many", "routes": [tmdb("/movie/551/similar", js({"page": 1, "results": many(similar, 45)}))], "requests": [
            get("/tmdb/similar/551/movie"), get("/tmdb/similar/551/movie", *page(3)), get("/tmdb/similar/551/movie", *page(1, 1000))]},
        {"name": "recommend", "routes": [tmdb("/tv/1396/recommendations", ok("tmdb", "tv_1396_recommendations")), tmdb("/movie/1396/recommendations", rec.EMPTY_SEARCH)],
         "requests": [*windows("/tmdb/recommend/1396/tv"), *[get(f"/tmdb/recommend/1396/{kind}") for kind in kinds]]},
        {"name": "collection", "routes": [tmdb("/collection/10", ok("tmdb", "collection_10")), tmdb("/collection/11", js({"id": 11, "parts": []})),
                                          tmdb("/collection/12", js({"id": 12})), tmdb("/collection/-3", rec.TMDB_NOT_FOUND)], "requests": [
            *windows("/tmdb/collection/10"), get("/tmdb/collection/11"), get("/tmdb/collection/12"), get("/tmdb/collection/0"), get("/tmdb/collection/-3")]},
        # 有一条不符合响应模型：落在当前页才是 500；只有合集先转换全部条目，也只在返回时校验。
        {"name": "invalid_media", "routes": [tmdb("/movie/552/similar", js(invalid_media)), tmdb("/tv/552/recommendations", js(invalid_media)),
                                             tmdb("/collection/552", js({"id": 552, "parts": invalid_media["results"]})),
                                             tmdb("/movie/553/similar", js({"results": [similar, "x"]})), tmdb("/movie/554/similar", js({"results": [{}, None, similar]}))],
         "requests": [get("/tmdb/similar/552/movie"), get("/tmdb/similar/552/movie", *page(1, 1)), get("/tmdb/similar/552/movie", *page(2, 1)),
                      get("/tmdb/recommend/552/tv"), get("/tmdb/collection/552"), get("/tmdb/collection/552", *page(1, 1)), get("/tmdb/similar/553/movie"),
                      get("/tmdb/similar/554/movie")]},
        {"name": "credits", "routes": [tmdb("/movie/550/credits", credits), tmdb("/tv/550/credits", js({"id": 550, "cast": [], "crew": []})),
                                       tmdb("/movie/555/credits", js({"id": 555, "cast": [actor, {**actor, "source": "x"}]})),
                                       tmdb("/movie/556/credits", js({"id": 556, "cast": [actor, {**actor, "name": 5}]})),
                                       tmdb("/movie/557/credits", js({"id": 557, "cast": [{**actor, "popularity": "7.5", "gender": "2", "images": {"large": "l", "x": 1}, "roles": None}]}))],
         "requests": [get("/tmdb/credits/550/movie"), *[get("/tmdb/credits/550/movie", *page(n)) for n in (1, 2, 3, 0, -1, -2, 10**17, "x", "")],
                      get("/tmdb/credits/550/movie", *page(1, 2)), *[get(f"/tmdb/credits/550/{kind}") for kind in kinds],
                      *[get(f"/tmdb/credits/{number}/movie") for number in (555, 556, 557)]]},
        {"name": "person", "routes": [tmdb("/person/287", ok("tmdb", "person_287")), tmdb("/person/288", js({**material["person_287"], "name": 5})),
                                      tmdb("/person/289", js({**material["person_287"], "source": "x"})), tmdb("/person/290", js({})), tmdb("/person/0", rec.TMDB_NOT_FOUND)],
         "requests": [get(f"/tmdb/person/{number}") for number in (287, 288, 289, 290, 0)]},
        {"name": "person_credits", "routes": [
            tmdb("/person/287/movie_credits", ok("tmdb", "person_287_movie_credits")), tmdb("/person/287/tv_credits", ok("tmdb", "person_287_tv_credits")),
            tmdb("/person/291/movie_credits", js({"cast": many(similar, 30, release_date=lambda i: f"{1990 + i % 7}-01-{i % 28 + 1:02d}" if i % 5 else "")})),
            tmdb("/person/291/tv_credits", js({"cast": many({"name": "剧", "media_type": "tv"}, 4, first_air_date=lambda i: f"199{i}-06-01")})),
            tmdb("/person/292/movie_credits", js({"cast": [similar]})), tmdb("/person/292/tv_credits", rec.TMDB_NOT_FOUND)], "requests": [
            get("/tmdb/person/credits/287"), get("/tmdb/person/credits/291"), *[get("/tmdb/person/credits/291", *page(n)) for n in (2, 3, 0, -1, "x")],
            get("/tmdb/person/credits/292")]},
        {"name": "seasons", "routes": [tmdb("/tv/1429", ok("tmdb", "tv_1429")), tmdb("/tv/71", js(bad_seasons)), tmdb("/tv/72", js(odd_seasons)),
                                       tmdb("/tv/73", js({"id": 73, "name": "x"})), tmdb("/tv/0", rec.TMDB_NOT_FOUND)],
         "requests": [get("/tmdb/seasons/1429"), *[get("/tmdb/seasons/1429", *page(*pair)) for pair in ((1, 1), (2, 3), (9, None), (None, 2), (0, 1), (1, 201), ("x", "y"))],
                      *[get(f"/tmdb/seasons/{number}") for number in (71, 72, 73, 0)]]},
        {"name": "episodes", "routes": [
            tmdb("/tv/1396/season/1", js(seasonal)), tmdb("/tv/1396/season/2", js(bad_episode)), tmdb("/tv/1396/season/3", js({"id": 3, "episodes": []})),
            tmdb("/tv/1396/season/4", js({"id": 4})), tmdb("/tv/1396/season/-1", rec.TMDB_NOT_FOUND), tmdb("/tv/1396/season/0", ok("tmdb", "tv_1396_season_1"))],
         "requests": [*[get(f"/tmdb/1396/{season}") for season in (1, 2, 3, 4, -1, 0)], get("/tmdb/1396/1", *page(2, 1)), get("/tmdb/1396/1", *page(0, 500)),
                      get("/tmdb/1396/1", ("episode_group", "")), get("/tmdb/1396/1", ("episode_group", "x"), ("page", "x"))]},
        {"name": "episode_group", "routes": [tmdb(f"/tv/episode_group/{GROUP}", ok("tmdb", "episode_group_645589ac")), tmdb("/tv/episode_group/broken", BROKEN)], "requests": [
            *[get(f"/tmdb/1429/{season}", ("episode_group", GROUP)) for season in (0, 1, 2, 99)], get("/tmdb/1429/1", ("episode_group", GROUP), *page(1, 1)),
            get("/tmdb/1429/1", ("episode_group", "broken")), get("/tmdb/0/1", ("episode_group", GROUP))]},
        {"name": "tmdb_not_found", "routes": failing(rec.TMDB_NOT_FOUND, 990001), "requests": every(990001)},
        {"name": "tmdb_server_error", "routes": failing(BROKEN, 990002), "requests": every(990002)},
        {"name": "tmdb_not_json", "routes": failing(HTML, 990003), "requests": every(990003)},
        {"name": "tmdb_invalid_key", "routes": failing(KEY_ERROR, 990004), "requests": every(990004)},
        {"name": "tmdb_rate_limited", "routes": failing(LIMITED, 990005), "requests": every(990005)},
        {"name": "tmdb_empty_object", "routes": failing(js({}), 990006), "requests": every(990006)},
        {"name": "tmdb_disconnected", "routes": [], "drop_hosts": {rec.TMDB: 999}, "requests": every(990007)},
        {"name": "tmdb_timeout", "routes": [], "silent": True, "deviation": {"reason": TIMEOUT_REASON, "connections": 2}, "requests": every(990009)},
        {"name": "tmdb_validation", "routes": [], "requests": [
            *[get(f"/tmdb/{path}") for path in ("similar/abc/movie", "recommend/1.5/tv", "credits/%20/movie", "collection/x", "person/x", "person/credits/x", "seasons/x", "a/b", "1/b", "a/1")],
            get("/tmdb/similar/abc/movie", *page("x", "y")), get("/tmdb/a/b", ("episode_group", "x"), *page("0", "0")),
            *[get(path, user=ANONYMOUS) for path in ("/tmdb/similar/1/movie", "/tmdb/recommend/x/movie", "/tmdb/credits/1/动画", "/tmdb/collection/1", "/tmdb/person/1",
                                                     "/tmdb/person/credits/1", "/tmdb/seasons/1", "/tmdb/1/1")]]},
        {"name": "tmdb_route_order", "routes": [], "requests": [
            *[get(f"/tmdb/{path}") for path in ("cache/5", "cache/1/2", "similar/5", "recommend/5", "credits/5", "collection/5/6", "person/credits", "person/5/6", "seasons/5/6",
                                                "", "5", "1/2/3", "1/2/", "seasons/", "person/credits/")],
            {"method": "POST", "path": "/tmdb/1/2", "query": [], "user": USER}, {"method": "DELETE", "path": "/tmdb/seasons/1", "query": [], "user": USER},
            {"method": "DELETE", "path": "/tmdb/1/2", "query": [], "user": USER}]},
    ]


def douban_detail_scenarios() -> list[dict[str, Any]]:
    material = rec.MATERIAL["douban"]
    person = material["person_27234071"]
    work = {"subject": material["movie_3001114_recommendations"][0], "roles": ["导演"]}
    broken_person = {**person, "id": "5", "modules": [{"type": "work_collections", "payload": {"id": "c5"}}]}
    collections = next(module["payload"]["id"] for module in person["modules"] if module["type"] == "work_collections") if any(
        module.get("type") == "work_collections" for module in person.get("modules") or []) else None
    persons = [frodo("/elessar/subject/27234071", js(person if collections else {**person, "modules": broken_person["modules"]}))]
    collections = collections or "c5"
    works = f"/elessar/work_collections/{collections}/works"
    actor = material["movie_3001114_celebrities"]["actors"][0]
    detail = material["movie_3001114"]
    kinds = ["movie", "tv", MOVIE, TV, "TV", "系列", "未知", "unknown", "动画", "%20"]
    paths = ("/movie/{id}", "/tv/{id}", "/movie/{id}/celebrities", "/tv/{id}/celebrities", "/movie/{id}/recommendations", "/tv/{id}/recommendations", "/elessar/subject/{id}")

    def every(number: int) -> list[dict[str, Any]]:
        return [get(f"/douban/{name}/{number}/{kind}") for name in ("credits", "recommend") for kind in ("movie", "tv")] + [
            get(f"/douban/{name}{number}") for name in ("person/", "person/credits/", "")]

    def failing(answer: dict[str, Any], number: int) -> list[dict[str, Any]]:
        return [frodo(path.format(id=number), answer) for path in paths]

    return [
        {"name": "douban_detail", "routes": rec.DUNE_DOUBAN + rec.AOT_DOUBAN + [
            frodo("/movie/26816519", js({"code": 404, "msg": "not_found"}, 404)), frodo("/movie/61", js({**detail, "id": "61", "title": 5})), frodo("/movie/61/celebrities", js({})),
            frodo("/movie/62", js({**{k: v for k, v in detail.items() if k not in ("subtype", "type")}, "id": "62", "type_name": "动画"})), frodo("/movie/62/celebrities", js({})),
            frodo("/movie/63", js({"title": ""})), frodo("/movie/63/celebrities", js({})), frodo("/tv/63", js({"code": 1, "msg": "x"})), frodo("/movie/64", js({**detail, "id": "64"})), frodo("/movie/64/celebrities", HTML)],
         "requests": [get(f"/douban/{number}") for number in ("3001114", "3001114", "26816519", "61", "62", "63", "64")]},
        {"name": "douban_credits", "routes": rec.DUNE_DOUBAN + rec.AOT_DOUBAN + [
            frodo("/movie/71/celebrities", js({"actors": [actor, {**actor, "name": 5}]})), frodo("/movie/72/celebrities", js({"actors": []})),
            frodo("/movie/73/celebrities", js({"total": 0})), frodo("/tv/3001114/celebrities", js({}, 404))],
         "requests": [get("/douban/credits/3001114/movie"), *[get("/douban/credits/3001114/movie", *page(*pair)) for pair in ((1, 1), (2, 2), (99, None), (0, 0), ("x", None))],
                      *[get(f"/douban/credits/3001114/{kind}") for kind in kinds], get("/douban/credits/26816519/tv"), get("/douban/credits/71/movie"), get("/douban/credits/71/movie", *page(1, 1)),
                      get("/douban/credits/72/movie"), get("/douban/credits/73/movie")]},
        {"name": "douban_recommend", "routes": [
            frodo("/movie/3001114/recommendations", ok("douban", "movie_3001114_recommendations")), frodo("/tv/3001114/recommendations", js({"items": [work["subject"]]})),
            frodo("/movie/81/recommendations", js([work["subject"], {**work["subject"], "id": "81", "title": ["x"]}])), frodo("/movie/82/recommendations", js([])),
            frodo("/movie/83/recommendations", js([{"id": "83", "title": "x", "type_name": "动画"}]))], "requests": [
            *windows("/douban/recommend/3001114/movie"), *[get(f"/douban/recommend/3001114/{kind}") for kind in kinds], get("/douban/recommend/81/movie"),
            get("/douban/recommend/81/movie", *page(1, 1)), get("/douban/recommend/82/movie"), get("/douban/recommend/83/movie")]},
        {"name": "douban_person", "routes": [*persons, frodo("/elessar/subject/91", js({"id": "91", "title": 5})), frodo("/elessar/subject/92", js({"id": "92", "title": "无资料"})),
                                             frodo("/elessar/subject/0", js({"code": 1}))],
         "requests": [get(f"/douban/person/{number}") for number in (27234071, 91, 92, 0)]},
        {"name": "douban_person_credits", "routes": [
            *persons, frodo(works, js({"works": [work, {"roles": []}, {"subject": None}, {"subject": {**work["subject"], "id": "5"}}], "total": 4})),
            frodo("/elessar/subject/5", js(broken_person)), *([] if collections == "c5" else [frodo("/elessar/work_collections/c5/works", js({"works": [{"subject": {"id": "1", "title": "x", "type_name": "动画"}}]}))]),
            frodo("/elessar/subject/6", js({**broken_person, "modules": []})), frodo("/elessar/subject/7", js({**broken_person, "modules": [{"type": "work_collections", "payload": {"id": "c7"}}]})),
            frodo("/elessar/work_collections/c7/works", js({"works": []}))], "requests": [
            get("/douban/person/credits/27234071"), *[get("/douban/person/credits/27234071", *page(n)) for n in (2, 0, -1, "x")],
            *[get(f"/douban/person/credits/{number}") for number in (5, 6, 7)]]},
        {"name": "douban_not_found", "routes": failing(js({"code": 404, "msg": "not_found"}, 404), 990001), "requests": every(990001)},
        {"name": "douban_not_json", "routes": failing(HTML, 990003), "requests": every(990003)},
        {"name": "douban_rejected", "routes": failing(js({"code": 996, "msg": "invalid_request"}), 990004), "requests": every(990004)},
        {"name": "douban_server_error", "routes": failing(js({}, 503), 990005), "requests": every(990005)},
        {"name": "douban_disconnected", "routes": [], "drop_hosts": {rec.FRODO: 999}, "requests": every(990007)},
        {"name": "douban_timeout", "routes": [], "silent": True, "requests": every(990009)},
        {"name": "douban_ip_limited", "routes": failing(js({"code": 0, "msg": "subject_ip_rate_limit"}), 990008), "requests": [get("/douban/990008"), get("/douban/990008")]},
        {"name": "douban_validation", "routes": [], "requests": [
            *[get(f"/douban/{path}") for path in ("person/x", "person/credits/x", "person/credits/1.5")], get("/douban/person/credits/x", *page("y")),
            *[get(path, user=ANONYMOUS) for path in ("/douban/1", "/douban/person/1", "/douban/person/credits/1", "/douban/credits/1/movie", "/douban/recommend/1/动画")]]},
        {"name": "douban_route_order", "routes": [frodo(f"/{kind}/{name}", js({}, 404)) for kind in ("movie", "tv") for name in ("person", "credits")], "requests": [
            *[get(f"/douban/{path}") for path in ("person", "credits", "credits/5", "recommend/5", "person/credits", "", "1/2/3", "a%2Fb", "credits/a%2Fb/movie", "1/", "person/5/")],
            {"method": "POST", "path": "/douban/1", "query": [], "user": USER}, {"method": "DELETE", "path": "/douban/person/1", "query": [], "user": USER}]},
    ]


def target_scenarios() -> list[dict[str, Any]]:
    """编号能改写请求目标的情形：Python 原样拼进地址。"""
    reason = "Python 把编号原样拼进地址，`..`、`?`、`#` 与 `/` 会改写请求的路径与参数；Rust 编码为一个路径段，`.` 与 `..` 不请求。"
    douban = ["/movie/550%3Fa%3Db%23c", "/tv/550%3Fa%3Db%23c"]
    paths = [[*douban], [], [], ["/movie/550%3Fx/celebrities"], ["/tv/550%23x/recommendations"], ["/tv/episode_group/..%2F..%2Fperson%2F287"],
             ["/tv/episode_group/x%3Fapi_key%3Dy"], ["/tv/episode_group/x%23"], []]
    empty = js({}, 404)
    return [{"name": "identifiers_cannot_change_the_target", "deviation": {"reason": reason, "paths": paths}, "routes": [
        tmdb("/person/287", rec.TMDB_NOT_FOUND), tmdb("/tv/episode_group/x", rec.TMDB_NOT_FOUND), tmdb("/tv", rec.TMDB_NOT_FOUND),
        *[frodo(path, empty) for path in ("/movie/550", "/tv/550", "", "/", "/movie", "/tv", "/movie/", "/tv/")]],
        "requests": [get("/douban/550%3Fa%3Db%23c"), get("/douban/%2E%2E"), get("/douban/%2E"), get("/douban/credits/550%3Fx/movie"), get("/douban/recommend/550%23x/tv"),
                     *[get("/tmdb/1429/1", ("episode_group", group)) for group in ("../../person/287", "x?api_key=y", "x#", "..")]]}]


def detail_scenarios() -> list[dict[str, Any]]:
    return tmdb_detail_scenarios() + douban_detail_scenarios() + target_scenarios()


# ---------------------------------------------------------------------------
# cache：输入
# ---------------------------------------------------------------------------
def entry(name: str, kind: str, year: str | None = None, season: int | None = None, /, **info: Any) -> dict[str, Any]:
    """一次写入：元数据与 TMDB 结果；``info`` 为空表示确认没有命中。"""
    return {"meta": {"name": name, "type": kind, "year": year, "season": season}, "info": info}


FIGHT = entry("Fight Club", MOVIE, "1999", id=550, media_type=MOVIE, title="搏击俱乐部", release_date="1999-10-15", poster_path="/p.jpg", backdrop_path="/b.jpg")
FATE = entry("Fate/Zero", TV, "2011", 1, id=45845, media_type=TV, name="命运之夜前传", first_air_date="2011-10-02", poster_path=None)
SPECIAL = entry("What? #1 100% & more+", MOVIE, None, id=7, media_type=MOVIE, title="特殊字符", release_date="")
MISSED = entry("Unknown Thing", "未知", "2099")
SEEDS = [FIGHT, FATE, SPECIAL, MISSED]
KEYS = {"fight": "[电影][zh]Fight Club-1999-None", "fate": "[电视剧][zh]Fate/Zero-2011-1", "special": "[电影][zh]What? #1 100% & more+-None-None", "missed": "[未知][zh]Unknown Thing-2099-None"}


def remove(key: str | None = None, user: str = ADMIN, path: str | None = None) -> dict[str, Any]:
    target = path if path is not None else "/tmdb/cache" if key is None else f"/tmdb/cache/{quote(key, safe='')}"
    return {"method": "DELETE", "path": target, "query": [], "user": user}


def cache_scenarios() -> list[dict[str, Any]]:
    listed = get("/tmdb/cache", user=ADMIN)
    odd = [entry("A", MOVIE, id="550", media_type=MOVIE, title="文本编号", release_date="1999-05-01"), entry("B", MOVIE, id=551, media_type="movie", title="类型不是中文名", release_date="2001-01-01"),
           entry("C", "未知", id=552, title="没有类型", name="剧名", first_air_date="2002-01-01")]
    return [
        {"name": "empty", "seeds": [], "requests": [listed, remove(), remove("x"), listed]},
        {"name": "list_and_delete", "seeds": SEEDS, "share_count": 12, "share_enabled": True, "requests": [
            listed, remove(KEYS["fight"]), remove(KEYS["fight"]), listed, remove(KEYS["fate"]), remove(KEYS["special"]), listed, remove(KEYS["missed"]), listed]},
        {"name": "delete_with_slashes", "seeds": SEEDS, "requests": [
            remove(path="/tmdb/cache/" + quote(KEYS["fate"], safe="/")), remove(path="/tmdb/cache/"), remove(path="/tmdb/cache/nothing/here"), listed]},
        {"name": "clear", "seeds": SEEDS, "share_count": "7", "requests": [remove(), listed, remove()]},
        {"name": "odd_values", "seeds": odd, "share_count": 0, "requests": [listed]},
        {"name": "invalid_title", "seeds": [FIGHT, entry("T", MOVIE, id=5, media_type=MOVIE, title=5, release_date="2001-01-01")], "requests": [listed, remove("[电影][zh]T-None-None"), listed]},
        {"name": "invalid_share_count", "seeds": [FIGHT], "share_count": "很多", "requests": [listed]},
        {"name": "permissions", "seeds": SEEDS, "requests": [
            *[{**request, "user": user} for user in (USER, ANONYMOUS) for request in (listed, remove(), remove(KEYS["fight"]), remove(path="/tmdb/cache/"))], listed]},
        {"name": "route_order", "seeds": [FIGHT], "requests": [
            get("/tmdb/cache/", user=ADMIN), get("/tmdb/cache/5", user=ADMIN), get("/tmdb/cache/5/6", user=ADMIN), get("/tmdb/cache/5", user=ANONYMOUS),
            {"method": "POST", "path": "/tmdb/cache", "query": [], "user": ADMIN}, {"method": "POST", "path": "/tmdb/cache/5", "query": [], "user": ADMIN}]},
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class Silent:
    """接受连接但从不应答的代理，只记录连接数；标了 ``silent`` 的场景经它请求，超时缩短为 ``timeout`` 秒。"""

    timeout = 0.3

    def __init__(self) -> None:
        import socket  # noqa: PLC0415
        import threading  # noqa: PLC0415

        self.listener = socket.create_server(("127.0.0.1", 0))
        self.url = f"http://127.0.0.1:{self.listener.getsockname()[1]}"
        self.active, self.connections = False, []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            connection, _ = self.listener.accept()
            self.connections.append(connection)

    def wrap(self, module: Any) -> None:
        """换掉模块里的异步请求工具。"""
        real = module.AsyncRequestUtils

        def build(*args: Any, **kwargs: Any) -> Any:
            return real(*args, **{**kwargs, **({"proxies": self.url, "timeout": self.timeout} if self.active else {})})

        module.AsyncRequestUtils = build

    def take(self) -> int:
        taken, self.connections = self.connections, []
        for connection in taken:
            connection.close()
        return len(taken)


class Kit:
    """真实端点与处理链的接线。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        self.recognition = api.Recognition(payload_)
        from types import SimpleNamespace  # noqa: PLC0415

        from app.api.endpoints import douban, tmdb as tmdb_endpoint  # noqa: PLC0415
        from app.chain.douban import DoubanChain  # noqa: PLC0415
        from app.chain.tmdb import TmdbChain  # noqa: PLC0415
        from app.modules.douban import apiv2  # noqa: PLC0415
        from app.modules.themoviedb.tmdbv3api import tmdb as tmdb_client  # noqa: PLC0415

        self.silent = Silent()
        self.silent.wrap(tmdb_client)
        self.silent.wrap(apiv2)

        def chain(kind: Any) -> Any:
            instance = object.__new__(kind)
            instance.__dict__.update(self.recognition.scope["make_chain"]("media").__dict__)
            return instance

        self.scenario: dict[str, Any] = {}
        self.routers = {"tmdb": tmdb_endpoint.router, "douban": douban.router}
        tmdb_endpoint.TmdbChain = lambda: chain(TmdbChain)
        douban.DoubanChain = lambda: chain(DoubanChain)
        tmdb_endpoint.get_configured_system_config = lambda: SimpleNamespace(
            get=lambda key: self.scenario.get("share_count") if key.value == "MediaRecognizeShareCount" else None)
        tmdb_endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(media_recognize_share=self.scenario.get("share_enabled", False))
        _, self.build, self.signed_in = api.make_client(None)

    def client(self, overrides: dict[Any, Any]) -> Any:
        client = self.build(overrides)
        for name, router in self.routers.items():
            client.app.include_router(router, prefix=f"/api/v1/{name}")
        return client

    @staticmethod
    def exchange(client: Any, request: dict[str, Any]) -> dict[str, Any]:
        headers = {} if request["user"] == ANONYMOUS else {"x-contract-user": request["user"]}
        response = client.request(request["method"], "/api/v1" + request["path"], params=[tuple(p) for p in request["query"]] or None, headers=headers, follow_redirects=False)
        found = {name: response.headers[name] for name in HEADERS if name in response.headers}
        return {"status": response.status_code, "headers": found, "json": response.json() if response.content else None}


def run(payload_: dict[str, Any], prepare: Any, observe: Any) -> dict[str, Any]:
    kit = Kit(payload_)
    scenarios = []
    with kit.client(kit.signed_in) as client, kit.client({}) as anonymous:
        for scenario in payload_["scenarios"]:
            kit.scenario = scenario
            kit.silent.active = scenario.get("silent", False)
            kit.recognition.start({"routes": [], **scenario})
            prepare(kit, scenario)
            exchanges = []
            for request in scenario["requests"]:
                response = kit.exchange(anonymous if request["user"] == ANONYMOUS else client, request)
                taken = kit.recognition.take(scenario["name"])
                exchanges.append({"request": request, "response": response, **observe(kit, taken)})
            scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges})
    kit.recognition.finish()
    return {"scenarios": scenarios}


def child_details(payload_: dict[str, Any]) -> dict[str, Any]:
    return run(payload_, lambda kit, scenario: None,
               lambda kit, taken: {**taken, **({"connections": kit.silent.take()} if kit.scenario.get("silent") else {})})


def child_cache(payload_: dict[str, Any]) -> dict[str, Any]:
    def cache(kit: Kit) -> Any:
        return kit.recognition.scope["TmdbCache"]()

    def prepare(kit: Kit, scenario: dict[str, Any]) -> None:
        from app.domain.meta.metabase import MetaBase  # noqa: PLC0415
        from app.schemas.types import MediaType  # noqa: PLC0415

        for seed in scenario["seeds"]:
            meta = MetaBase(seed["meta"]["name"])
            meta.en_name, meta.type = seed["meta"]["name"], MediaType(seed["meta"]["type"])
            meta.year, meta.begin_season = seed["meta"]["year"], seed["meta"]["season"]
            info = dict(seed["info"])
            if info.get("media_type") in {MOVIE, TV}:
                info["media_type"] = MediaType(info["media_type"])
            cache(kit).update(meta, info)

    return run(payload_, prepare, lambda kit, taken: {**taken, "keys": [item["key"] for item in cache(kit).list_items()]})


CHILDREN = {"details": (detail_scenarios, child_details), "cache": (cache_scenarios, child_cache)}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--only", choices=sorted(CHILDREN))
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read())
        result = CHILDREN[args.child][1](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        sys.stdout.flush()
        os._exit(0)  # 模拟服务的线程不等待
    if not args.output_dir:
        parser.error("需要 --output-dir")
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    for mode in CHILDREN if args.only is None else [args.only]:
        scenarios = CHILDREN[mode][0]()
        with tempfile.TemporaryDirectory(prefix="mp89c-") as tmp:
            document = transfer._run_child(mode, python_repo, {  # noqa: SLF001
                "tmp": tmp, "material": api.MATERIAL, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "fake_uid": rec.FAKE_UID, "load_ts": rec.LOAD_TS,
                "baseline": rec.BASELINE, "scenarios": scenarios})
        environment = {"baseline": rec.BASELINE, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "load_ts": rec.LOAD_TS, "call_ts": rec.CALL_TS}
        materials = api._materials(scenarios) if mode == "details" else {}  # noqa: SLF001
        counts = {"scenarios": len(scenarios), "exchanges": sum(len(s["exchanges"]) for s in document["scenarios"])}
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **counts})  # noqa: SLF001
        transfer._write(Path(args.output_dir) / f"{mode}.json", {"meta": meta, "environment": environment, "materials": materials, **document})  # noqa: SLF001
        print(f"{mode}：{counts}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
