#!/usr/bin/env python3
"""导出 `/media` 查询接口（工单 #77）的契约：`contracts/media_api/{query,status,mapping,convert,client}.json`。

- ``query``：搜索、详情、季、剧集组与剧集组季五个接口经真实端点与识别链执行，TMDB、豆瓣、Fanart 由本机 CONNECT 代理用
  仓库内已有的素材应答（识别契约的同一套接线），不访问外网；
- ``status``：批量状态接口在一次性库上执行真实的媒体库与订阅查询，共享关系端口是按表应答的替身；
- ``mapping``：共享关系查询与按需查找两个接口，端口与匹配函数都是替身；
- ``convert``：其他来源到 TMDB 的身份转换与按需匹配，端口是替身，数据源同 ``query``；
- ``client``：共享关系的 HTTP 客户端对本机服务的收发、缓存、冷却与超时，时钟由脚本推进。

用法：``python -I scripts/export_media_api_contract.py --python-repo <Python 仓库> --output-dir contracts/media_api
--pg-url <可建库的管理连接>``。
"""
from __future__ import annotations

import argparse
import importlib.util
import io
import json
import os
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


sub = _load("export_subscribe_contract")
site, transfer = sub.site, sub.transfer
rec = _load("export_recognition_contract")

GENERATOR = "scripts/export_media_api_contract.py"
MOVIE, TV = "电影", "电视剧"
TMDB, DOUBAN = "themoviedb", "douban"
FANART = "webservice.fanart.tv"
FIXED_UTC = sub.FIXED_UTC
ANONYMOUS = "anonymous"
AOT_GROUP = rec.AOT_GROUP
LONG_ID = "9" * 257


# ---------------------------------------------------------------------------
# query：输入
# ---------------------------------------------------------------------------
def get(path: str, *query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    return {"method": "GET", "path": path, "query": [list(pair) for pair in query], "user": "user", **extra}


def search(title: str | None, *query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    return get("/media/search", *([("title", title)] if title is not None else []), *query, **extra)


def seasons(*query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    return get("/media/seasons", *query, **extra)


def detail(media_id: str, source: str | None, type_name: str | None, *query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    pairs = [("media_source", source)] if source is not None else []
    pairs += [("type_name", type_name)] if type_name is not None else []
    return get(f"/media/{media_id}", *pairs, *query, **extra)


def source(*values: str) -> list[tuple[str, str]]:
    return [("media_source", value) for value in values]


def query_scenarios() -> list[dict[str, Any]]:
    ok, js, tmdb, frodo, route = rec.ok, rec.js, rec.tmdb, rec.frodo, rec.route
    html = {"status": 200, "text": "<html>验证</html>", "content_type": "text/html; charset=utf-8"}
    broken = {"status": 500, "json": {"status_code": 11, "status_message": "Internal error"}}
    fanart = [route(FANART, "/v3/movies/550", ok("fanart", "movie_550")), route(FANART, "/v3/tv/81189", ok("fanart", "tv_81189"))]
    dune_tmdb = [tmdb("/search/multi", ok("tmdb", "search_multi_dune")), tmdb("/search/movie", ok("tmdb", "search_multi_dune")),
                 tmdb("/search/tv", rec.EMPTY_SEARCH)]
    dune_douban = [frodo("/search/weixin", ok("douban", "search_dune"))]
    both = source("douban", "themoviedb")
    aot_plain = json.loads(json.dumps(rec.MATERIAL["tmdb"]["tv_1429"]))
    aot_plain["seasons"] = []
    empty_seasons = js(aot_plain)
    movie_only = [tmdb("/movie/550", ok("tmdb", "movie_550")), tmdb("/movie/550/images", ok("tmdb", "movie_550_images")), tmdb("/tv/550", rec.TMDB_NOT_FOUND)]
    aot_douban_plain = json.loads(json.dumps(rec.DOUBAN_EXPORT.AOT_S2_DETAIL))
    aot_douban_plain.pop("episodes_count", None)
    return [
        {"name": "search_media", "routes": dune_tmdb + dune_douban, "requests": [
            search("沙丘"), search("沙丘", ("type", "media"), ("page", "1"), ("count", "3")),
            search("沙丘", ("page", "2"), ("count", "3")), search("沙丘", ("page", "99")),
            search("沙丘", ("count", "0")), search("沙丘", ("page", "0"), ("count", "3")), search("沙丘", ("page", "-1"), ("count", "3")),
            search("沙丘", ("count", "-3")), search("沙丘", ("page", "2"), ("count", "-3")),
            search("沙丘", *source("themoviedb"), ("count", "2")), search("沙丘", *source("douban"), ("count", "2")),
            search("沙丘", *both, ("count", "2")), search("沙丘", *source("douban,themoviedb"), ("count", "2")),
            search("沙丘", *source(" tmdb , douban ,"), ("count", "2")), search("沙丘", *source("douban", "douban,TMDB"), ("count", "2")),
            search("沙丘", *source(""), ("count", "2")), search("沙丘", *source(",", " "), ("count", "2")),
            search("沙丘", *source("bangumi")), search("沙丘", *source("imdb", "anilist", "tvdb")),
            search("沙丘", *source("bangumi", "douban"), ("count", "1")),
            search("沙丘 2021"), search("电影 沙丘", ("count", "2")), search("电视剧 沙丘", ("count", "2")),
        ]},
        {"name": "search_media_order_follows_setting", "settings": {"SEARCH_SOURCE": "douban,themoviedb"}, "routes": dune_tmdb + dune_douban,
         "requests": [search("沙丘", ("count", "20"))]},
        {"name": "search_single_configured_source", "settings": {"SEARCH_SOURCE": "douban"}, "routes": dune_tmdb + dune_douban,
         "requests": [search("沙丘"), search("沙丘", *source("themoviedb"), ("count", "1"))]},
        {"name": "search_unlisted_source_sorts_after", "settings": {"SEARCH_SOURCE": "bangumi,douban"}, "routes": dune_tmdb + dune_douban,
         "requests": [search("沙丘", *both, ("count", "20")), search("沙丘")]},
        # ``SEARCH_SOURCE`` 为空的情况没有场景：设置模型会把空值换成 ``themoviedb``，端点读不到空值。
        {"name": "search_media_season", "routes": rec.AOT + rec.AOT_DOUBAN, "requests": [
            search("进击的巨人 第二季"), search("进击的巨人 第二季", *source("douban")), search("进击的巨人 第二季", *source("themoviedb"))]},
        {"name": "search_media_empty_title", "routes": [tmdb("/search/multi", rec.EMPTY_SEARCH), frodo("/search/weixin", js({"items": []}))], "requests": [search(""), search("   ")]},
        {"name": "search_media_source_failure", "routes": [tmdb("/search/multi", {"status": 401, "material": "tmdb/invalid_api_key"})] + dune_douban,
         "requests": [search("沙丘", ("count", "2"))]},
        {"name": "search_media_all_fail", "routes": [tmdb("/search/multi", broken), tmdb("/search/collection", broken), frodo("/search/weixin", html)],
         "requests": [search("沙丘"), search("沙丘", ("type", "collection"))]},
        {"name": "search_media_disconnected", "routes": dune_douban, "drop_hosts": {"api.themoviedb.org": 99},
         "requests": [search("沙丘", ("count", "1"))]},
        {"name": "search_collection", "routes": [tmdb("/search/collection", ok("tmdb", "search_collection_dune"))], "requests": [
            search("沙丘", ("type", "collection")), search("沙丘", ("type", "collection"), ("count", "1"), ("page", "2")),
            search("沙丘", ("type", "collection"), *source("douban")), search("沙丘", ("type", "collection"), *source("themoviedb"), ("count", "1")),
            search("", ("type", "collection"))]},
        {"name": "search_person", "routes": [tmdb("/search/person", ok("tmdb", "search_person_brad_pitt")),
                                             frodo("/search/subjects", ok("douban", "person_search_villeneuve"))], "requests": [
            search("布拉德皮特", ("type", "person")), search("布拉德皮特", ("type", "person"), *source("douban")),
            search("布拉德皮特", ("type", "person"), *source("themoviedb"), ("count", "1")),
            search("布拉德皮特", ("type", "演员"), ("count", "1")), search("布拉德皮特", ("type", ""), ("count", "1")),
            search("", ("type", "person"))]},
        {"name": "search_person_failure", "routes": [tmdb("/search/person", broken), frodo("/search/subjects", html)],
         "requests": [search("布拉德皮特", ("type", "person"))]},
        {"name": "search_validation", "routes": dune_douban, "requests": [
            search(None), search("沙丘", ("page", "x"), ("count", "1.5")), search("沙丘", ("page", ""), ("count", "")),
            search("沙丘", *source("nope")), search("沙丘", *source("douban", "nope", "bad source")), search("沙丘", *source("douban,nope")),
            search("沙丘", *source("a:b")), search(None, ("page", "x"), *source("a b,c:d", "nope")),
            search("沙丘", user=ANONYMOUS), search(None, user=ANONYMOUS)]},
        {"name": "detail_tmdb_movie", "settings": {"FANART_ENABLE": True}, "routes": movie_only + fanart, "requests": [
            detail("550", TMDB, MOVIE), detail("550", "tmdb", "movie"), detail(" 550 ", " TMDB ", " Movie ")]},
        {"name": "detail_without_fanart", "settings": {"FANART_ENABLE": False}, "routes": movie_only + fanart, "requests": [detail("550", TMDB, "movie")]},
        {"name": "detail_fanart_failure", "settings": {"FANART_ENABLE": True}, "routes": movie_only + [route(FANART, "/v3/movies/550", broken)],
         "requests": [detail("550", TMDB, "电影")]},
        {"name": "detail_tmdb_tv", "settings": {"FANART_ENABLE": True}, "routes": rec.BREAKING_BAD + fanart, "requests": [
            detail("1396", TMDB, TV), detail("1396", TMDB, "tv")]},
        {"name": "detail_tmdb_tv_groups", "settings": {"FANART_ENABLE": False},
         "routes": rec.AOT + [tmdb("/tv/1429/images", js({"id": 1429, "backdrops": [], "logos": [], "posters": []}))], "requests": [detail("1429", TMDB, "tv")]},
        {"name": "detail_tmdb_missing", "routes": [tmdb("/movie/990001", rec.TMDB_NOT_FOUND), tmdb("/tv/990001", rec.TMDB_NOT_FOUND)],
         "requests": [detail("990001", TMDB, MOVIE), detail("990001", TMDB, TV), detail("990001", TMDB, "未知")]},
        {"name": "detail_tmdb_failure", "routes": [tmdb("/movie/550", {"status": 401, "material": "tmdb/invalid_api_key"}), tmdb("/movie/551", html)],
         "requests": [detail("550", TMDB, MOVIE), detail("551", TMDB, MOVIE)]},
        {"name": "detail_unknown_type", "settings": {"FANART_ENABLE": False}, "routes": movie_only, "requests": [detail("550", TMDB, "未知")]},
        {"name": "detail_douban", "settings": {"FANART_ENABLE": True}, "routes": rec.DUNE_DOUBAN + rec.AOT_DOUBAN + [
            frodo("/movie/3001114/photos", ok("douban", "movie_3001114_photos")), frodo("/tv/26816519/photos", js({"photos": [], "total": 0}))], "requests": [
            detail("3001114", DOUBAN, MOVIE), detail("26816519", DOUBAN, TV)]},
        {"name": "detail_douban_failure", "routes": [frodo("/movie/3001115", html), frodo("/tv/3001115", html), frodo("/movie/3001116", js({}, 404))],
         "requests": [detail("3001115", DOUBAN, MOVIE), detail("3001116", DOUBAN, MOVIE)]},
        {"name": "detail_other_sources", "routes": [], "requests": [
            detail("300", "bangumi", TV), detail("5", "anilist", TV), detail("plugin", "nope", TV), detail("tt0137523", "imdb", MOVIE), detail("81189", "tvdb", TV)]},
        {"name": "detail_invalid_identity", "routes": [], "requests": [
            detail("0", TMDB, MOVIE), detail("%20", TMDB, MOVIE), detail("abc", TMDB, MOVIE), detail("0", DOUBAN, MOVIE)]},
        {"name": "detail_validation", "routes": [], "requests": [
            detail("550", None, None), detail("550", TMDB, None), detail("550", None, MOVIE), detail("550", "a:b", MOVIE), detail("550", "", MOVIE), detail("550", " ", MOVIE),
            detail("550", "a b", None), detail("550", None, None, user=ANONYMOUS), detail("550", TMDB, MOVIE, user=ANONYMOUS)]},
        {"name": "detail_invalid_type", "routes": [], "requests": [detail("550", TMDB, "动画"), detail("550", TMDB, "movies"), detail("550", TMDB, "")]},
        {"name": "seasons_tmdb", "routes": rec.AOT, "requests": [
            seasons(("media_source", TMDB), ("media_id", "1429")), seasons(("media_source", "tmdb"), ("media_id", " 1429 "), ("season", "2")),
            seasons(("media_source", TMDB), ("media_id", "1429"), ("season", "0")), seasons(("media_source", TMDB), ("media_id", "1429"), ("season", "9")),
            seasons(("media_source", TMDB), ("media_id", "1429"), ("page", "1"), ("count", "1")),
            seasons(("media_source", TMDB), ("media_id", "1429"), ("title", "搏击俱乐部"), ("season", "1"))]},
        {"name": "seasons_tmdb_missing", "routes": [tmdb("/tv/990001", rec.TMDB_NOT_FOUND), tmdb("/tv/990002", empty_seasons), tmdb("/tv/990003", broken)],
         "requests": [seasons(("media_source", TMDB), ("media_id", media_id)) for media_id in ("990001", "990002", "990003")]
         + [seasons(("media_source", TMDB), ("media_id", "990001"), ("title", "进击的巨人"))]},
        {"name": "seasons_douban", "routes": rec.AOT_DOUBAN + [frodo("/tv/26816520", js({**aot_douban_plain, "id": "26816520"})),
                                                             frodo("/tv/26816520/celebrities", js(rec.DOUBAN_EXPORT.AOT_S2_CELEBRITIES)),
                                                             frodo("/tv/26816521", html)],
         "requests": [seasons(("media_source", DOUBAN), ("media_id", "26816519")), seasons(("media_source", DOUBAN), ("media_id", "26816519"), ("season", "2")),
                      seasons(("media_source", DOUBAN), ("media_id", "26816519"), ("season", "5")), seasons(("media_source", DOUBAN), ("media_id", "26816520")),
                      seasons(("media_source", DOUBAN), ("media_id", "26816521"))]},
        {"name": "seasons_other_identities", "routes": [], "requests": [
            seasons(("media_source", "bangumi"), ("media_id", "300")), seasons(("media_source", TMDB), ("media_id", "abc")),
            seasons(("media_source", TMDB)), seasons(("media_id", "1429")), seasons(("media_source", TMDB), ("media_id", "0")),
            seasons(("media_source", TMDB), ("media_id", ""), ("title", "进击的巨人")), seasons(), seasons(("title", "")), seasons(("season", "1"))]},
        {"name": "seasons_by_title", "routes": rec.AOT, "requests": [
            seasons(("title", "进击的巨人")), seasons(("title", "进击的巨人"), ("season", "3")), seasons(("title", "进击的巨人"), ("season", "9")),
            seasons(("title", "进击的巨人"), ("year", "2013"), ("season", "1")), seasons(("title", "进击的巨人 第二季"))]},
        {"name": "seasons_by_title_without_list", "routes": [rec.AOT[0], tmdb("/tv/1429", empty_seasons), *rec.AOT[2:]],
         "requests": [seasons(("title", "进击的巨人")), seasons(("title", "进击的巨人"), ("season", "4"))]},
        {"name": "seasons_by_title_not_found", "routes": [tmdb(path, rec.EMPTY_SEARCH) for path in ("/search/tv", "/search/movie", "/search/multi")],
         "requests": [seasons(("title", "不存在的剧集")), seasons(("title", "不存在的剧集"), ("season", "1"))]},
        {"name": "seasons_by_title_failure", "routes": [tmdb(path, broken) for path in ("/search/tv", "/search/movie", "/search/multi")],
         "requests": [seasons(("title", "进击的巨人"))]},
        {"name": "seasons_validation", "routes": [], "requests": [
            seasons(("media_source", "a:b"), ("season", "x")), seasons(("media_source", ""), ("media_id", "1")), seasons(("season", "1.5")), seasons(("season", "")), seasons(("page", "x"), ("count", "y")),
            seasons(("page", "0"), ("count", "-1")), seasons(("count", "99999")), seasons(user=ANONYMOUS)]},
        {"name": "groups", "routes": rec.AOT + rec.BREAKING_BAD + [tmdb("/tv/990001", rec.TMDB_NOT_FOUND), tmdb("/tv/990003", broken)], "requests": [
            get("/media/groups/1429"), get("/media/groups/1429", ("page", "1"), ("count", "1")), get("/media/groups/1396"), get("/media/groups/990001"),
            get("/media/groups/990003"), get("/media/groups/0"), get("/media/groups/-5"), get("/media/groups/abc"), get("/media/groups/1.5"),
            get("/media/groups/1429", ("page", "x")), get("/media/groups/1429", user=ANONYMOUS)]},
        {"name": "group_seasons", "routes": rec.AOT + [tmdb("/tv/episode_group/broken", broken), tmdb("/tv/episode_group/html", html)], "requests": [
            get(f"/media/group/seasons/{AOT_GROUP}"), get(f"/media/group/seasons/%20{AOT_GROUP}%20", ("page", "1"), ("count", "1")),
            get(f"/media/group/seasons/{rec.AOT_TYPE6_GROUPS[0]}"), get("/media/group/seasons/0"), get("/media/group/seasons/%20"),
            get("/media/group/seasons/broken"), get("/media/group/seasons/html"), get(f"/media/group/seasons/{AOT_GROUP}", ("count", "x")),
            get(f"/media/group/seasons/{AOT_GROUP}", user=ANONYMOUS)]},
        {"name": "route_order", "settings": {"FANART_ENABLE": False}, "routes": [], "requests": [
            get("/media/search"), get("/media/mapping"), get("/media/groups"), get("/media/group"), get("/media/status"),
            get("/media/status", ("media_source", TMDB), ("type_name", TV)), get("/media/status", user=ANONYMOUS),
            get("/media/mapping/match"), get("/media/group/seasons"),
            {"method": "POST", "path": "/media/seasons", "query": [], "user": "user"},
            {"method": "POST", "path": "/media/550", "query": [], "user": "user"}]},
    ]


# ---------------------------------------------------------------------------
# convert：输入
# ---------------------------------------------------------------------------
def convert(media_source: str, media_id: str, mtype: str | None = None, season: int | None = None) -> dict[str, Any]:
    return {"op": "convert", "media_source": media_source, "media_id": media_id, "type": mtype, "season": season}


def match(media_source: str, media_id: str, mtype: str, season: int | None = None) -> dict[str, Any]:
    return {"op": "match", "media_source": media_source, "media_id": media_id, "type": mtype, "season": season}


def target(tmdb_id: int, tmdb_type: str, tmdb_season: int | None = None) -> dict[str, Any]:
    return {"tmdb_id": tmdb_id, "tmdb_type": tmdb_type, "tmdb_season": tmdb_season}


def convert_scenarios() -> list[dict[str, Any]]:
    ok, js, tmdb, frodo = rec.ok, rec.js, rec.tmdb, rec.frodo
    html = {"status": 200, "text": "<html>验证</html>", "content_type": "text/html; charset=utf-8"}
    dune = [tmdb("/search/movie", ok("tmdb", "search_multi_dune")), tmdb("/movie/438631", js({
        "id": 438631, "title": "沙丘", "original_title": "Dune", "release_date": "2021-09-15", "genres": [{"id": 878, "name": "科幻"}]}))]
    fight = [tmdb("/movie/550", ok("tmdb", "movie_550")), tmdb("/tv/550", rec.TMDB_NOT_FOUND)]
    find = [tmdb("/find/tt0137523", ok("tmdb", "find_imdb_tt0137523")), tmdb("/find/tt0903747", ok("tmdb", "find_imdb_tt0903747")),
            tmdb("/find/tt9999999", js({"movie_results": [], "tv_results": [], "person_results": []}))]
    others = [tmdb(f"/tv/{media_id}", rec.TMDB_NOT_FOUND) for media_id in (224499, 313024, 313028, 65242, 344851)]
    aot_first = json.loads(json.dumps(rec.DOUBAN_EXPORT.AOT_S2_DETAIL))
    aot_first.update({"id": "26816530", "title": "进击的巨人 第九季", "original_title": "進撃の巨人 Season 9", "year": "2013"})
    unknown = json.loads(json.dumps(rec.DOUBAN_EXPORT.AOT_S2_DETAIL))
    unknown.update({"id": "26816531", "title": "", "original_title": ""})
    return [
        {"name": "douban_movie", "mappings": {}, "routes": rec.DUNE_DOUBAN + dune, "calls": [
            convert(DOUBAN, "3001114", MOVIE), match(DOUBAN, "3001114", "movie"), convert(DOUBAN, "3001114")]},
        {"name": "douban_tv_season", "mappings": {}, "routes": rec.AOT_DOUBAN + rec.AOT + others, "calls": [
            convert(DOUBAN, "26816519", TV), convert(DOUBAN, "26816519", TV, 1), match(DOUBAN, "26816519", "tv"), match(DOUBAN, "26816519", "tv", 2)]},
        {"name": "douban_tv_unlisted_season", "mappings": {}, "routes": [frodo("/tv/26816530", js(aot_first)),
                                                                      frodo("/tv/26816530/celebrities", js(rec.DOUBAN_EXPORT.AOT_S2_CELEBRITIES))] + rec.AOT + others,
         "calls": [convert(DOUBAN, "26816530", TV), match(DOUBAN, "26816530", "tv"), match(DOUBAN, "26816530", "tv", 8)]},
        {"name": "douban_without_result", "mappings": {}, "routes": [
            frodo("/tv/26816531", js(unknown)), frodo("/tv/26816531/celebrities", js({})), frodo("/movie/3001115", html), *rec.DUNE_DOUBAN,
            *[tmdb(path, rec.EMPTY_SEARCH) for path in ("/search/movie", "/search/tv", "/search/multi")]], "calls": [
            match(DOUBAN, "26816531", "tv"), match(DOUBAN, "3001115", "movie"), match(DOUBAN, "3001114", "movie"), convert(DOUBAN, "3001114", MOVIE)]},
        {"name": "imdb", "mappings": {}, "routes": find + fight + rec.BREAKING_BAD + others, "calls": [
            convert("imdb", "tt0137523", MOVIE), convert("imdb", " TT0137523 "), match("imdb", "tt0137523", "movie"), match("imdb", "tt0903747", "tv"),
            match("imdb", "tt0903747", "tv", 2), match("imdb", "tt0137523", "tv"), match("imdb", "tt9999999", "movie"), match("imdb", "0137523", "movie"),
            match("imdb", "ttabc", "movie")]},
        {"name": "shared_mapping", "mappings": {"douban:3001114": target(550, "movie"), "bangumi:300": target(1429, "tv", 3),
                                                "anilist:5": target(1429, "tv"), "douban:26816519": target(990001, "tv", 2)},
         "routes": fight + rec.AOT + rec.AOT_DOUBAN + others + [tmdb("/tv/990001", rec.TMDB_NOT_FOUND)], "calls": [
            convert(DOUBAN, "3001114", MOVIE, 4), match(DOUBAN, "3001114", "movie"), convert("bangumi", "300", TV, 1), match("bangumi", "300", "tv", 1),
            match("anilist", "5", "tv", 2), match(DOUBAN, "26816519", "tv")]},
        {"name": "without_builtin_rule", "mappings": {}, "routes": [], "calls": [
            convert("bangumi", "300", TV), match("anilist", "5", "tv", 1), match("tvdb", "81189", "tv"), convert("bangumi", "0"), convert(DOUBAN, "  "),
            convert("bangumi", LONG_ID, TV), convert("bangumi", "300", TV, 10001), convert("bangumi", "300", TV, -1)]},
        {"name": "without_port", "mappings": None, "routes": find + fight, "calls": [
            convert("imdb", "tt0137523", MOVIE), match("imdb", "tt0137523", "movie")]},
    ]


# ---------------------------------------------------------------------------
# status：输入
# ---------------------------------------------------------------------------
def item(iid: int, server: str, item_id: str, item_type: str, title: str, year: str | None, media: tuple[str, str] | None, **cols: Any) -> dict[str, Any]:
    return {"id": iid, "server": server, "library": "1", "item_id": item_id, "item_type": item_type, "title": title, "original_title": title, "year": year,
            "media_source": media and media[0], "media_id": media and media[1], "path": f"/media/{iid}", "seasoninfo": None, "note": None,
            "lst_mod_date": "2026-12-01 10:00:00", **cols}


ITEMS = [
    item(1, "主服务器", "a1", TV, "剧甲", "2024", (TMDB, "100"), seasoninfo={"0": [1], "1": [1, 2, 3], "2": []}),
    item(2, "主服务器", "a2", MOVIE, "影乙", "2024", (TMDB, "201")),
    item(3, "副服务器", "b3", MOVIE, "影丙", "2020", None),
    item(4, "副服务器", "b4", TV, "剧丁", None, None, seasoninfo={"2": [1, 2]}),
    item(5, "主服务器", "a5", TV, "映射剧", "2019", (TMDB, "500"), seasoninfo={"1": [1], "3": [1]}),
    item(6, "主服务器", "a6", MOVIE, "映射影", "2018", (TMDB, "600")),
    item(7, "主服务器", "a7", TV, "豆瓣剧", "2017", (DOUBAN, "700"), seasoninfo={"1": [1]}),
]
STATUS_SUBSCRIBES = [
    sub.subscribe(1, "剧甲", TV, TMDB, "100", "admin"),
    sub.subscribe(2, "剧甲", TV, TMDB, "100", "user", season=2, best_version=1),
    sub.subscribe(3, "剧甲", TV, TMDB, "100", "user", season=3, best_version=1, best_version_full=1),
    sub.subscribe(4, "剧甲", TV, TMDB, "100", "", season=4),
    sub.subscribe(5, "剧甲", TV, TMDB, "100", None, season=5),
    sub.subscribe(6, "影乙", MOVIE, DOUBAN, "200", "user", year="2024"),
    sub.subscribe(7, "投影剧", TV, TMDB, "300", "user", season=1, year="2025"),
    sub.subscribe(8, "投影剧", TV, TMDB, "300", "admin", season=2, year="2025"),
    sub.subscribe(9, "旧记录", TV, None, None, "user", identity_key=None, year="2016", season=1),
    sub.subscribe(10, "无年份", MOVIE, "bangumi", "42", "admin", year=None),
    sub.subscribe(11, "剧甲", TV, TMDB, "100", "user", season=0),
]
STATUS_MAPPINGS = {
    "douban:900": target(500, "tv", 3), "douban:901": target(500, "tv"), "douban:902": target(600, "movie"), "bangumi:903": target(500, "tv", 9),
    "bangumi:904": target(999, "movie"), "douban:905": target(600, "movie"), "anilist:906": target(500, "tv", 1),
}
# 订阅身份投影的替身：键为“来源:标识”。
STATUS_PROJECTIONS = {"douban:300": {"id": 300}, "bangumi:301": {"id": 300, "season": 2}, "anilist:302": {"id": 300, "season": None}}


def card(media: tuple[str, str] | None = None, mtype: str | None = None, **extra: Any) -> dict[str, Any]:
    out: dict[str, Any] = {} if media is None else {"media_source": media[0], "media_id": media[1]}
    return {**out, **({} if mtype is None else {"mtype": mtype}), **extra}


def post(body: Any = None, user: str = "user", **extra: Any) -> dict[str, Any]:
    return {"method": "POST", "path": "/media/status", "user": user, **({"raw": extra["raw"]} if "raw" in extra else {"body": body}),
            **{k: v for k, v in extra.items() if k != "raw"}}


# 季号只覆盖 64 位整数范围：Rust 侧的宽松整数转换（mp-auth 的 ``optional_int``）统一不支持更大的整数。
def status_requests() -> list[dict[str, Any]]:
    show, other = (TMDB, "100"), ("bangumi", "42")
    by_library = [
        card(show, TV), card(show, TV, season=1), card(show, TV, season=2), card(show, TV, season=3), card(show, TV, season=0), card(show, TV, season=8),
        card(show), card(show, MOVIE), card(show, TV, title="别的标题", year="1999"), card(("tmdb", " 100 "), TV), card((TMDB, "201"), MOVIE),
        card((TMDB, "201"), TV), card((TMDB, "999"), MOVIE, title="影乙", year="2024"), card((TMDB, "999"), MOVIE, title="影乙", year="2023"),
        card((DOUBAN, "700"), TV, season=1), card((DOUBAN, "700"), TV, season=2),
    ]
    by_title = [
        card(title="影丙", year="2020", mtype=MOVIE), card(title="影丙", mtype=MOVIE), card(title="影丙", year="2021", mtype=MOVIE), card(title="影丙"),
        card(title="影丙", year="2020", mtype=TV), card(title="剧丁", mtype=TV), card(title="剧丁 第二季", mtype=TV), card(title="剧丁 S03", mtype=TV),
        card(title="剧丁 第二季", mtype=TV, season=3), card(title="剧甲 第1季", year="2024", mtype=TV), card(title="", mtype=TV), card(title="   "), card(),
        card(year="2020", mtype=MOVIE), card(season=1), card(title="剧甲", year="2024", mtype=TV, season=1), card(title="The.Show.S01E02.1080p.WEB-DL.x264", mtype=TV),
    ]
    by_mapping = [
        card((DOUBAN, "900"), TV), card((DOUBAN, "900"), TV, season=1), card((DOUBAN, "901"), TV), card((DOUBAN, "901"), TV, season=1),
        card((DOUBAN, "901"), TV, season=2), card((DOUBAN, "902"), MOVIE), card((DOUBAN, "902"), MOVIE, season=1), card((DOUBAN, "902"), TV, season=1),
        card(("bangumi", "903"), TV), card(("bangumi", "904"), MOVIE), card((DOUBAN, "905"), TV), card((DOUBAN, "900")), card((DOUBAN, "998"), MOVIE),
        card((DOUBAN, "900"), "系列"), card((DOUBAN, "900"), "未知"), card(("bangumi", LONG_ID), TV), card(("bangumi", "903"), TV, season=10001),
        card(("bangumi", "903"), TV, season=-1), card((TMDB, "404"), MOVIE), card(("anilist", "906"), TV, title="无关 第二季"), card(("plugin-x", "1"), TV),
    ]
    by_subscription = [
        card((DOUBAN, "200"), MOVIE), card((DOUBAN, "200"), TV), card((DOUBAN, "200")), card((DOUBAN, "300"), TV), card((DOUBAN, "300"), TV, season=2),
        card(("bangumi", "301"), TV), card(("bangumi", "301"), TV, season=2), card(("anilist", "302"), TV, season=1), card(("anilist", "302"), MOVIE),
        card((DOUBAN, "300")), card(title="旧记录", year="2016", mtype=TV), card(title="旧记录", mtype=TV, season=1), card(title="旧记录", mtype=TV, season=2),
        card(title="旧记录", year="2016"), card(title="投影剧", year="2025", mtype=TV), card(title="投影剧 第二季", mtype=TV), card(title="投影剧", year="2024", mtype=TV),
        card(title="无年份", year="2020", mtype=MOVIE), card(other, MOVIE), card(other, MOVIE, title="影乙", year="2024"), card(("bangumi", "bad"), TV),
        card(("bangumi", "bad"), TV, title="剧甲", year="2024"),
    ]
    out = [post(by_library), post(by_library, user="admin"), post(by_title), post(by_title, user="admin"), post(by_mapping), post(by_mapping, user="admin"),
           post(by_subscription), post(by_subscription, user="admin"), post(by_subscription, user="other")]
    out += [post([card(show, TV, season=i % 3) for i in range(50)]), post([card(show, TV)] * 51), post([card(show, TV)] * 50 + [1]), post([]),
            post([card(show, TV)], user=ANONYMOUS), post([], user=ANONYMOUS)]
    one = card(show, TV)
    out += [post([bad]) for bad in (
        1, "文本", None, [], True, {"media_source": TMDB}, {"media_id": "100"}, {"media_source": TMDB, "media_id": "0"}, {"media_source": TMDB, "media_id": " "},
        {"media_source": None, "media_id": None}, {"media_source": "nope", "media_id": "1"}, {"media_source": "a:b", "media_id": "1"},
        {"media_source": 1, "media_id": "1"}, {"media_source": TMDB, "media_id": 100}, {"media_source": "", "media_id": ""}, {"title": 1}, {"title": None, "year": 2024},
        {"mtype": "tv"}, {"mtype": 1}, {"mtype": ""}, {"season": "3"}, {"season": "x"}, {"season": 1.5}, {"season": 2.0}, {"season": True}, {"season": ""},
        {"season": []}, {"extra": 1, "title": "影丙"}, {"media_source": "nope", "title": 1, "year": [], "mtype": "x", "season": "y"},
    )]
    out += [post([one, 1, {"season": "x"}, one]), post([1] * 51), post({"items": [one]}), post("文本"), post(None), post(1),
            {"method": "POST", "path": "/media/status", "user": "user"}, post(raw="[{"), post(raw=""), post(raw="null"),
            post(raw='[{"season": 9223372036854775807}]'), post(raw='[{"season": 1e3}]'), post(raw='[{"title": "影丙", "title": "剧丁", "mtype": "电视剧"}]')]
    return out


# ---------------------------------------------------------------------------
# mapping：输入
# ---------------------------------------------------------------------------
SHARED = {"douban:900": target(500, "tv", 3), "douban:902": target(600, "movie"), "bangumi:903": target(500, "tv")}
MATCHED = {"douban:910": target(700, "tv", 2), "imdb:tt0137523": target(550, "movie"), "bangumi:911": None}


def relation(*query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    return get("/media/mapping", *query, **extra)


def lookup(body: Any = None, mode: str = "ready", user: str = "user", **extra: Any) -> dict[str, Any]:
    return {"method": "POST", "path": "/media/mapping/match", "user": user, "mode": mode,
            **({"raw": extra["raw"]} if "raw" in extra else {"body": body})}


def mapping_requests() -> list[dict[str, Any]]:
    def q(media_source: str | None = None, media_id: str | None = None, *more: tuple[str, str], **extra: Any) -> dict[str, Any]:
        pairs = [(k, v) for k, v in (("media_source", media_source), ("media_id", media_id)) if v is not None]
        return relation(*pairs, *more, **extra)

    out = [
        q(DOUBAN, "900"), q(DOUBAN, "900", ("type", "tv")), q(DOUBAN, "900", ("type", "tv"), ("season", "3")), q(DOUBAN, "902", ("type", "movie")),
        q("bangumi", "903"), q(DOUBAN, "999"), q(" Douban ", " 900 "), q("plugin-x", "1"), q(DOUBAN, "902", ("type", "movie"), ("season", "1")),
        q(DOUBAN, "900", mode="missing"), q(DOUBAN, "900", user="admin"), q(DOUBAN, "900", user=ANONYMOUS), q(user=ANONYMOUS),
        q(), q(DOUBAN), q(None, "900"), q(TMDB, "900"), q("tmdb", "900"), q("nope", "900"), q("a:b", "1"), q("", "900"), q(DOUBAN, "0"), q(DOUBAN, ""),
        q(DOUBAN, "  "), q(DOUBAN, LONG_ID), q(DOUBAN, "9" * 256), q(DOUBAN, "900", ("type", "电视剧")), q(DOUBAN, "900", ("type", "")),
        q(DOUBAN, "900", ("type", " tv ")), q(DOUBAN, "900", ("season", "-1")), q(DOUBAN, "900", ("season", "10000")), q(DOUBAN, "900", ("season", "10001")),
        q(DOUBAN, "900", ("season", "x")), q(DOUBAN, "900", ("season", "")), q(DOUBAN, "900", ("season", "1.0")), q(DOUBAN, "900", ("season", " 3 ")),
        q(DOUBAN, "900", ("title", "剧")), q(DOUBAN, "900", ("b", "1"), ("a", "2")), q(TMDB, "0", ("type", "x"), ("season", "-1"), ("other", "1")),
        q(DOUBAN, "900", ("media_id", "902")), q(DOUBAN, "900", ("extra", "1"), ("extra", "2")), q(DOUBAN, "900", ("page", "1"), ("count", "2")),
    ]
    good = {"media_source": DOUBAN, "media_id": "910", "type": "tv"}
    out += [
        lookup({"media_source": DOUBAN, "media_id": "900", "type": "tv", "season": 3}), lookup(good), lookup(good), lookup({**good, "season": 2}),
        lookup({"media_source": "imdb", "media_id": "tt0137523", "type": "movie"}), lookup({"media_source": "bangumi", "media_id": "911", "type": "tv"}),
        lookup({"media_source": "bangumi", "media_id": "911", "type": "tv"}), lookup({"media_source": "anilist", "media_id": "bad", "type": "tv"}),
        lookup({"media_source": "anilist", "media_id": "bad", "type": "tv"}), lookup({"media_source": " DOUBAN ", "media_id": " 910 ", "type": "tv", "season": None}),
        lookup(good, mode="missing"), lookup(good, mode="busy"), lookup(good, mode="closed"),
        lookup({"media_source": DOUBAN, "media_id": "900", "type": "tv"}, mode="busy"), lookup({"media_source": DOUBAN, "media_id": "900", "type": "tv"}, mode="closed"),
        lookup(good, user="admin"), lookup(good, user=ANONYMOUS), lookup({}, user=ANONYMOUS), lookup({}, mode="missing"),
    ]
    out += [lookup(body) for body in (
        {}, None, [], [good], 1, "文本", {"media_source": DOUBAN, "media_id": "910"}, {"media_source": DOUBAN, "type": "tv"}, {"media_id": "910", "type": "tv"},
        {**good, "media_source": TMDB}, {**good, "media_source": None}, {**good, "media_source": 1}, {**good, "media_id": 910}, {**good, "media_id": ""},
        {**good, "media_id": "0"}, {**good, "media_id": None}, {**good, "media_id": LONG_ID}, {**good, "type": None}, {**good, "type": "电视剧"}, {**good, "type": " tv "},
        {**good, "type": 1}, {**good, "season": "2"}, {**good, "season": "x"}, {**good, "season": -1}, {**good, "season": 10001}, {**good, "season": 1.5},
        {**good, "season": True}, {**good, "type": "movie", "season": 1}, {**good, "type": "movie", "season": "x"},
        {**good, "title": "剧", "b": None}, {"z": 1, **good, "season": "x", "a": 2}, {**good, "media_source": TMDB, "media_id": "0", "type": "x", "season": -1, "extra": {}},
    )]
    out += [lookup(raw='{"media_source": "douban", "media_id": "910", "type": "tv", "season": %s}' % season) for season in (
        "9223372036854775807", "-9223372036854775808", "2e0")]
    out += [lookup(raw="{"), lookup(raw=""), {k: v for k, v in lookup().items() if k != "body"}]
    return out


# ---------------------------------------------------------------------------
# client：输入
# ---------------------------------------------------------------------------
def reply(payload_: Any = None, status: int = 200, **extra: Any) -> dict[str, Any]:
    return {"status": status, **({"text": extra.pop("text")} if "text" in extra else {"json": payload_}), **extra}


def found(media_source: str, media_id: str, mtype: str, season: int | None, **values: Any) -> dict[str, Any]:
    return {"code": 0, "message": "ok", "data": {"item": {"media_source": media_source, "media_id": media_id, "type": mtype, "season": season, **values}}}


def ask(media_source: str, media_id: str, mtype: str | None = None, season: int | None = None) -> dict[str, Any]:
    return {"op": "query", "query": {"media_source": media_source, "media_id": media_id, "type": mtype, "season": season}}


def share(media_source: str, media_id: str, mtype: str, season: int | None, **values: Any) -> dict[str, Any]:
    return {"op": "share", "mapping": {"media_source": media_source, "media_id": media_id, "type": mtype, "season": season, **values}}


def advance(seconds: float) -> dict[str, Any]:
    return {"op": "advance", "seconds": seconds}


def configure(**values: Any) -> dict[str, Any]:
    return {"op": "configure", "settings": values}


def client_scenarios() -> list[dict[str, Any]]:
    aot = found(DOUBAN, "900", "tv", 2, **target(500, "tv", 3))
    miss = {"code": 0, "data": {"item": None}}
    one = ask(DOUBAN, "900", "tv", 2)
    invalid = [
        reply({"code": 1, "data": {"item": None}}), reply({"data": {"item": None}}), reply({"code": 0}), reply({"code": 0, "data": None}), reply({"code": 0, "data": []}),
        reply([]), reply(None), reply(text="不是 JSON"), reply(text=""), reply({"code": "0", "data": {}}), reply(miss, status=201), reply(miss, status=404),
        reply(miss, status=500), reply(miss, status=429, headers={"Retry-After": "1"}), reply(miss, status=302, headers={"Location": "/elsewhere"}),
        reply(found(TMDB, "900", "tv", 2, **target(500, "tv"))), reply(found(DOUBAN, "900", "tv", 2, tmdb_id=0, tmdb_type="tv")),
        reply(found(DOUBAN, "900", "tv", 2, tmdb_id=2 ** 31, tmdb_type="tv")), reply(found(DOUBAN, "900", "tv", 2, tmdb_type="tv")),
        reply(found(DOUBAN, "900", "tv", 2, tmdb_id=1, tmdb_type="movie", tmdb_season=1)), reply(found(DOUBAN, "900", "movie", 2, **target(1, "movie"))),
        reply(found(DOUBAN, "900", "tv", 2, **target(500, "tv"), extra=1)), reply(found(DOUBAN, "900", "tv", 10001, **target(500, "tv"))),
        reply({"code": 0, "data": {"item": []}}), reply({"code": 0, "data": {"item": "x"}}), {"drop": True},
    ]
    accepted = [
        reply({"code": False, "data": {}}), reply({"code": 0.0, "data": {"item": None}}), reply(found(" Douban ", " 900 ", "tv", 2, **target(500, "tv"))),
        reply(found(DOUBAN, "900", "tv", "2", tmdb_id="500", tmdb_type="tv", tmdb_season="3")), reply(found(DOUBAN, "900", "tv", None, **target(500, "tv", 0))),
        reply({"code": 0, "data": {"item": {"media_source": DOUBAN, "media_id": "900", "type": "tv", "tmdb_id": 500.0, "tmdb_type": "tv"}}}),
        reply(found(DOUBAN, "900", "tv", 2, **target(600, "movie"))),
    ]
    mismatched = [reply(found(*args, **target(500, "tv"))) for args in (
        ("bangumi", "900", "tv", 2), (DOUBAN, "901", "tv", 2), (DOUBAN, "900", "movie", None), (DOUBAN, "900", "tv", 3))]
    shared = share(DOUBAN, "900", "tv", 2, **target(500, "tv", 3))
    return [
        {"name": "parameters", "replies": [reply(miss)], "steps": [
            ask(DOUBAN, "900"), ask(DOUBAN, "900", "movie"), ask("bangumi", "a b&c=中/文", "tv", 0), ask("imdb", "tt1", None, 5), ask("plugin-x", "Aa", "tv", 10000)]},
        {"name": "positive_cache", "replies": [reply(aot)], "steps": [
            one, one, ask(DOUBAN, "900", "tv"), advance(3599), one, advance(1), one, advance(3601), one]},
        {"name": "negative_cache", "replies": [reply(miss)], "steps": [one, one, advance(599), one, advance(1), one]},
        {"name": "failure_cooldown", "replies": [reply(miss, status=503), reply(aot)], "steps": [
            one, one, ask("bangumi", "1", "tv"), shared, ask("bangumi", "2"), advance(29), ask("bangumi", "1", "tv"), advance(1), ask("bangumi", "1", "tv"), one]},
        {"name": "failure_cached_for_cooldown", "replies": [reply(miss, status=503), reply(aot)], "steps": [one, advance(30), one]},
        {"name": "timeout", "replies": [reply(aot, delay_ms=1500), reply(aot)], "steps": [one, one, advance(30), one]},
        {"name": "invalid_responses", "replies": invalid, "steps": [s for _ in invalid for s in (one, advance(31))]},
        {"name": "accepted_responses", "replies": accepted, "steps": [s for _ in accepted for s in (one, advance(3601))]},
        {"name": "mismatched_responses", "replies": mismatched, "steps": [s for _ in mismatched for s in (one, advance(601))]},
        {"name": "untyped_query", "replies": [reply(found(DOUBAN, "900", "tv", 2, **target(500, "tv", 3))), reply(found(DOUBAN, "900", "movie", None, **target(600, "movie")))],
         "steps": [ask(DOUBAN, "900"), ask(DOUBAN, "900", None, 2)]},
        {"name": "share_confirmed", "replies": [reply(aot)], "steps": [shared, one, ask(DOUBAN, "900", "tv"), advance(3601), one]},
        {"name": "share_overridden", "replies": [reply(found(DOUBAN, "900", "tv", 2, **target(777, "tv", 1)))], "steps": [shared, one]},
        {"name": "share_rejected", "replies": [reply(miss)], "steps": [shared, one, advance(601), one]},
        {"name": "share_failed_keeps_local", "replies": [reply(miss, status=500), reply(miss)], "steps": [shared, one, advance(3599), one, advance(1), one]},
        {"name": "share_invalid_reply_keeps_local", "replies": [reply({"code": 1}), reply(miss)], "steps": [
            share("imdb", "tt1", "movie", None, **target(550, "movie")), ask("imdb", "tt1", "movie"), advance(31), share("imdb", "tt1", "movie", None, **target(551, "movie")),
            ask("imdb", "tt1", "movie")]},
        {"name": "share_redirect", "replies": [reply(miss, status=302, headers={"Location": "/elsewhere"}), reply(miss)], "steps": [shared, one]},
        {"name": "share_timeout", "replies": [reply(aot, delay_ms=900), reply(aot)], "steps": [shared, one, ask("bangumi", "1"), advance(30), ask("bangumi", "1")]},
        {"name": "switches", "replies": [reply(aot)], "steps": [
            configure(MEDIA_RECOGNIZE_SHARE=False), one, shared, configure(MEDIA_RECOGNIZE_SHARE=True, host=""), one, shared, configure(host="  "), one,
            configure(host="{server}//"), one, configure(MEDIA_RECOGNIZE_SHARE=False), one, configure(MEDIA_RECOGNIZE_SHARE=True, host=" {server} "), one,
            configure(host="{server}/base/"), one]},
        {"name": "refused", "replies": [reply(aot)], "steps": [configure(host="http://127.0.0.1:1"), one, configure(host="{server}"), ask("bangumi", "1"), advance(30), one]},
    ]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "user": {"id": 2, "name": "user", "is_superuser": False, "permissions": {}},
    "other": {"id": 3, "name": "other", "is_superuser": False, "permissions": {}},
}


class Port:
    """共享关系端口替身：按“来源:标识”应答并记录调用。"""

    def __init__(self, table: dict[str, Any]) -> None:
        self.table, self.calls = table, []

    def answer(self, query: Any) -> Any:
        from app.schemas.mapping import MediaMapping  # noqa: PLC0415

        value = self.table.get(f"{query.media_source.value}:{query.media_id}")
        if value is None:
            return None
        try:
            return MediaMapping(media_source=query.media_source, media_id=query.media_id, type=query.type or value["tmdb_type"], season=query.season, **value)
        except ValueError:
            return None  # 电影带季号：合不成有效关系

    async def async_query(self, query: Any) -> Any:
        self.calls.append({"op": "query", **query.model_dump(mode="json")})
        return self.answer(query)

    def share(self, mapping: Any) -> None:
        self.calls.append({"op": "share", **mapping.model_dump(mode="json")})


def make_client(python_repo_ready: Any) -> tuple[Any, Any, Any]:  # noqa: ARG001
    """真实端点、真实路由顺序与响应处理；带 ``x-contract-user`` 的请求视为已登录，否则走真实的令牌校验。"""
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from starlette.exceptions import HTTPException  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import media as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}

    def build(overrides: dict[Any, Any]) -> Any:
        app = FastAPI()
        app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
        app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
        app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
        app.router.route_class = ResponseAPIRoute
        app.include_router(endpoint.router, prefix="/api/v1/media")
        # 未登录的请求走真实的令牌校验：会话与运行目录在校验前就被解析，用空值代替。
        app.dependency_overrides.update({auth_deps.get_async_session: lambda: None, auth_deps.get_host_runtime: lambda: None, **overrides})
        return TestClient(app, raise_server_exceptions=False)

    signed_in = {auth_deps.get_current_active_user: principal, auth_deps.get_current_active_user_async: principal,
                 access.verify_token: lambda: SimpleNamespace(sub=1, username="user")}
    return endpoint, build, signed_in


def exchange(client: Any, anonymous: Any, request: dict[str, Any]) -> dict[str, Any]:
    kwargs: dict[str, Any] = {"headers": {}, "params": [tuple(pair) for pair in request.get("query") or []]}
    if request["user"] == ANONYMOUS:
        client = anonymous
    else:
        kwargs["headers"]["x-contract-user"] = request["user"]
    if "raw" in request or "body" in request:
        content = request["raw"] if "raw" in request else json.dumps(request["body"], ensure_ascii=False)
        kwargs["content"] = content.encode()
        kwargs["headers"]["content-type"] = "application/json"
    response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
    return {"status": response.status_code, "json": response.json()}


def recognition(payload_: dict[str, Any]) -> dict[str, Any]:
    """执行识别契约子进程的接线部分（模拟代理、模块目录与识别链工厂），另加 Fanart 主机。"""
    from types import ModuleType  # noqa: PLC0415

    # 闭源资源包不在仓内，这里只需要类名。
    sites = ModuleType("app.application.site.sites")
    sites.SitesHelper = object  # type: ignore[attr-defined]
    sys.modules[sites.__name__] = sites
    code = rec.CHILD_CODE[:rec.CHILD_CODE.index("async def run_call(call):")]
    hosts = '"mp-server.example", "share.example")'
    if hosts not in code:
        raise SystemExit("识别契约脚本的主机清单已变化")
    code = code.replace(hosts, hosts[:-1] + f', "{FANART}")', 1)
    tail = rec.CHILD_CODE[rec.CHILD_CODE.index("HTTPX_UA = "):rec.CHILD_CODE.index("def cache_state():")]
    scope: dict[str, Any] = {"__name__": "recognition"}
    stdin, sys.stdin = sys.stdin, io.StringIO(json.dumps(payload_))
    try:
        exec(compile(code + tail, "recognition", "exec"), scope)  # noqa: S102
    finally:
        sys.stdin = stdin
    return scope


class Recognition:
    """识别接线的场景级复位与记录。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        self.scope = recognition(payload_)
        from app.modules.fanart import FanartModule  # noqa: PLC0415

        self.fanart, self.unmatched = FanartModule, []
        self.settings = self.scope["settings"]
        self.settings.FANART_API_KEY, self.settings.FANART_LANG = rec.FAKE_KEY, "zh,en"

    def start(self, scenario: dict[str, Any]) -> None:
        scope = self.scope
        self.settings.FANART_ENABLE = False
        scope["apply_settings"](scenario.get("settings"))
        scope["MemoryBackend"]._region_caches.clear()  # noqa: SLF001
        scope["TmdbCache"]().clear()
        scope["MoviePilotServerHelper"].clear_recognize_share_state()
        scope["reset_limiters"]()
        scope["UA_COUNTER"][0] = 0
        scope["EVENT_MANAGER"].configure(None)
        modules = [scope["TheMovieDbModule"](), scope["DoubanModule"](), self.fanart()]
        for module in modules:
            module.init_module()
        scope["CATALOG"].modules = modules
        scope["proxy"].configure(scenario["routes"], scenario.get("drop_hosts") or {})
        self.clear()

    def clear(self) -> None:
        for name in ("SLEEPS", "SHARE_HITS", "MODULE_ERRORS", "EVENTS"):
            self.scope[name].clear()
        with self.scope["proxy"].lock:
            self.scope["proxy"].log.clear()
            self.scope["proxy"].unmatched.clear()

    def finish(self) -> None:
        """场景脚本没有覆盖到的请求说明素材不全，不能导出。"""
        if self.unmatched:
            raise SystemExit("有未匹配的请求：\n" + "\n".join(sorted(set(self.unmatched))))

    def take(self, name: str) -> dict[str, Any]:
        """本次调用发出的请求（并发请求的先后不确定，按内容排序）与被隔离的模块异常。"""
        proxy = self.scope["proxy"]
        with proxy.lock:
            log, unmatched = [dict(entry) for entry in proxy.log], list(proxy.unmatched)
        self.unmatched.extend(f"{name}: {request}" for request in unmatched)
        requests = []
        for entry in log:
            entry = self.scope["normalize_entry"](entry)
            requests.append(entry if entry.get("dropped") else {k: entry.get(k) for k in ("connect", "method", "path", "query", "route", "response")})
        errors = [{k: v for k, v in error.items() if k in ("module", "method", "error")} for error in self.scope["MODULE_ERRORS"]]
        out = {"requests": sorted(requests, key=lambda r: json.dumps(r, sort_keys=True)), "module_errors": errors}
        self.clear()
        return out


def child_query(payload_: dict[str, Any]) -> dict[str, Any]:
    kit = Recognition(payload_)
    from types import SimpleNamespace  # noqa: PLC0415

    from app.chain.tmdb import TmdbChain  # noqa: PLC0415

    endpoint, build, signed_in = make_client(None)

    def tmdb_chain() -> Any:
        chain = object.__new__(TmdbChain)
        chain.__dict__.update(kit.scope["make_chain"]("media").__dict__)
        return chain

    endpoint.MediaChain = lambda: kit.scope["make_chain"]("media")
    endpoint.TmdbChain = tmdb_chain
    endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(search_source=kit.settings.SEARCH_SOURCE)
    scenarios = []
    with build(signed_in) as client, build({}) as anonymous:
        for scenario in payload_["scenarios"]:
            kit.start(scenario)
            exchanges = []
            for request in map(sub._sorted, scenario["requests"]):  # noqa: SLF001
                response = exchange(client, anonymous, request)
                exchanges.append({"request": request, "response": response, **kit.take(scenario["name"])})
            scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges})
    kit.finish()
    return {"scenarios": scenarios}


def child_convert(payload_: dict[str, Any]) -> dict[str, Any]:
    import asyncio  # noqa: PLC0415

    kit = Recognition(payload_)
    from app.application.server.mapping import configure_media_mapping_port  # noqa: PLC0415
    from app.schemas.mapping import MediaMappingQuery  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    async def call(spec: dict[str, Any]) -> Any:
        chain = kit.scope["make_chain"]("media")
        if spec["op"] == "match":
            result = await chain.async_match_media_mapping(MediaMappingQuery(**{k: spec[k] for k in ("media_source", "media_id", "type", "season")}))
            return result and result.model_dump(mode="json")
        return kit.scope["plain"](await chain.async_convert_media_identity(
            target_source=MediaSource.TMDB, media_source=MediaSource(spec["media_source"]), media_id=spec["media_id"],
            mtype=spec["type"] and MediaType(spec["type"]), season=spec["season"]))

    async def run() -> list[dict[str, Any]]:
        scenarios = []
        for scenario in payload_["scenarios"]:
            kit.start(scenario)
            port = None if scenario["mappings"] is None else Port(scenario["mappings"])
            configure_media_mapping_port(port)
            calls = []
            for spec in scenario["calls"]:
                result = await call(spec)
                calls.append({**spec, "result": result, "port": list(port.calls) if port else [], **kit.take(scenario["name"])})
                if port:
                    port.calls.clear()
            scenarios.append({**scenario, "calls": calls})
        return scenarios

    scenarios = asyncio.run(run())
    kit.finish()
    return {"scenarios": scenarios}


def child_status(payload_: dict[str, Any]) -> dict[str, Any]:
    sub._setup(payload_["python_repo"])  # noqa: SLF001
    from sqlalchemy import text  # noqa: PLC0415

    from app.api.dependencies import history as history_deps  # noqa: PLC0415
    from app.api.dependencies import subscription as subscription_deps  # noqa: PLC0415
    from app.application.mediaserver import MediaServerQueryService  # noqa: PLC0415
    from app.application.server.mapping import configure_media_mapping_port  # noqa: PLC0415
    from app.db.oper.mediaserver import MediaServerOper  # noqa: PLC0415

    class Runtime(sub.Runtime):
        async def project(self, *, target_source: Any, media_source: Any, media_id: str, mtype: Any, season: Any) -> Any:  # noqa: ARG002
            if media_id == "bad":
                raise RuntimeError("投影失败")
            return STATUS_PROJECTIONS.get(f"{media_source}:{media_id}")

    rt = Runtime(payload_["db_url"])
    port = Port(STATUS_MAPPINGS)
    configure_media_mapping_port(port)
    seed = site._rows_sql("mediaserveritem", ITEMS) + site._rows_sql("subscribe", STATUS_SUBSCRIBES)  # noqa: SLF001
    with rt.engine.begin() as conn:
        for statement in seed:
            conn.execute(text(statement.replace(":", "\\:")))

    def per_request(factory: Any) -> Any:
        async def dependency():  # type: ignore[no-untyped-def]  # noqa: ANN202
            async with rt.afactory() as session:
                yield factory(session)
        return dependency

    _, build, signed_in = make_client(None)
    services = {subscription_deps.get_subscription_query_service: per_request(rt.queries),
                history_deps.get_mediaserver_query_service: per_request(lambda s: MediaServerQueryService(repository=MediaServerOper(s)))}
    client, anonymous = build({**signed_in, **services}), build(services)
    exchanges = []
    for request in map(sub._sorted, status_requests()):  # noqa: SLF001
        response = exchange(client, anonymous, request)
        exchanges.append({"request": request, "response": response, "port": list(port.calls)})
        port.calls.clear()
    rt.close()
    return {"principals": PRINCIPALS, "seed": seed, "mappings": STATUS_MAPPINGS, "projections": STATUS_PROJECTIONS, "exchanges": exchanges}


def child_mapping(payload_: dict[str, Any]) -> dict[str, Any]:
    sub._setup(payload_["python_repo"])  # noqa: SLF001
    import asyncio  # noqa: PLC0415

    from app.application.server import lookup as lookup_module  # noqa: PLC0415
    from app.schemas.mapping import MediaMapping  # noqa: PLC0415

    class Tasks:
        """任务登记替身：关闭后与真实登记器一样拒绝新任务。"""

        def __init__(self, closed: bool) -> None:
            self.closed = closed

        def create(self, coroutine: Any, *, owner: str) -> Any:  # noqa: ARG002
            if self.closed:
                coroutine.close()
                raise RuntimeError("任务登记器正在关闭")
            return asyncio.get_running_loop().create_task(coroutine)

    endpoint, build, signed_in = make_client(None)
    port, matches = Port(SHARED), []

    async def matcher(query: Any) -> Any:
        matches.append(query.model_dump(mode="json"))
        if query.media_id == "bad":
            raise RuntimeError("匹配失败")
        value = MATCHED.get(f"{query.media_source.value}:{query.media_id}")
        return value and MediaMapping(**query.model_dump(), **value)

    def make(closed: bool = False) -> Any:
        return lookup_module.MediaMappingLookup(matcher, port=lambda: port, tasks=lambda: Tasks(closed))

    busy = make()
    busy._flights = dict.fromkeys(("1", "2", "3", "4"))  # noqa: SLF001
    lookups = {"ready": make(), "busy": busy, "closed": make(closed=True), "missing": None}
    mode = {"now": "ready"}
    endpoint.get_media_mapping_lookup = lambda: lookups[mode["now"]]
    endpoint.get_media_mapping_port = lambda: None if mode["now"] == "missing" else port
    exchanges = []
    with build(signed_in) as client, build({}) as anonymous:
        for request in map(sub._sorted, mapping_requests()):  # noqa: SLF001
            mode["now"] = request.setdefault("mode", "ready")
            response = exchange(client, anonymous, request)
            exchanges.append({"request": request, "response": response, "port": list(port.calls), "matches": list(matches)})
            port.calls.clear()
            matches.clear()
    return {"principals": PRINCIPALS, "mappings": SHARED, "matches": MATCHED, "exchanges": exchanges}


# ---------------------------------------------------------------------------
# client：真实客户端对本机服务
# ---------------------------------------------------------------------------
class MappingServer:
    """按次序应答的本机 HTTP 服务（最后一个应答重复使用），记录收到的请求。"""

    def __init__(self) -> None:
        import http.server  # noqa: PLC0415
        import threading  # noqa: PLC0415
        import time  # noqa: PLC0415

        outer = self
        self.replies: list[dict[str, Any]] = []
        self.log: list[dict[str, Any]] = []
        self.cursor = 0

        class Handler(http.server.BaseHTTPRequestHandler):
            def handle_any(self) -> None:
                size = int(self.headers.get("content-length") or 0)
                body = self.rfile.read(size).decode() if size else None
                path, _, query = self.path.partition("?")
                # 与传输实现有关的头不记录；HTTP 库缺省的 User-Agent 含版本号，写成占位。
                headers = {k.lower(): v for k, v in self.headers.items() if k.lower() not in ("host", "content-length", "accept-encoding", "connection")}
                if headers.get("user-agent", "").startswith("python-httpx"):
                    headers["user-agent"] = "<httpx-default>"
                spec = outer.replies[min(outer.cursor, len(outer.replies) - 1)]
                outer.cursor += 1
                outer.log.append({"method": self.command, "path": path, "query": query, "headers": headers, "body": body and json.loads(body)})
                time.sleep(spec.get("delay_ms", 0) / 1000)
                self.close_connection = True
                if spec.get("drop"):
                    return
                content = (spec["text"] if "text" in spec else json.dumps(spec["json"], ensure_ascii=False)).encode()
                try:
                    self.send_response(spec["status"])
                    for name, value in {"Content-Type": "application/json", "Content-Length": str(len(content)), "Connection": "close",
                                        **spec.get("headers", {})}.items():
                        self.send_header(name, value)
                    self.end_headers()
                    self.wfile.write(content)
                except OSError:
                    pass  # 客户端超时后已断开

            do_GET = do_POST = handle_any

            def log_message(self, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def start(self, replies: list[dict[str, Any]]) -> None:
        self.replies, self.cursor, self.log = replies, 0, []


def child_client(payload_: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload_["python_repo"], {})  # noqa: SLF001
    import asyncio  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app.adapters.external import mapping as module  # noqa: PLC0415
    from app.schemas.mapping import MediaMapping, MediaMappingQuery  # noqa: PLC0415

    server, clock, values = MappingServer(), {"now": 1000.0}, {}
    module.time = SimpleNamespace(monotonic=lambda: clock["now"])
    module.get_runtime_setting = values.get
    module.get_task_registry = lambda: SimpleNamespace(create=lambda coroutine, owner: asyncio.get_running_loop().create_task(coroutine))  # noqa: ARG005

    async def run() -> list[dict[str, Any]]:
        scenarios = []
        for scenario in client_scenarios():
            server.start(scenario["replies"])
            values.clear()
            values.update(MP_SERVER_HOST=server.url, MEDIA_RECOGNIZE_SHARE=True, PROXY=None)
            client = module.MediaMappingClient()
            steps = []
            for step in scenario["steps"]:
                sent, result = len(server.log), None
                if step["op"] == "advance":
                    clock["now"] += step["seconds"]
                elif step["op"] == "configure":
                    changes = dict(step["settings"])
                    if "host" in changes:
                        values["MP_SERVER_HOST"] = changes.pop("host").replace("{server}", server.url)
                    values.update(changes)
                elif step["op"] == "query":
                    found_ = await client.async_query(MediaMappingQuery(**step["query"]))
                    result = found_ and found_.model_dump(mode="json")
                else:
                    client.share(MediaMapping(**step["mapping"]))
                    while client._inflight:  # noqa: SLF001
                        await asyncio.sleep(0.002)
                steps.append({**step, "result": result, "requests": server.log[sent:]})
            scenarios.append({**scenario, "steps": steps})
        return scenarios

    return {"constants": {name.lower(): getattr(module, name) for name in (
        "QUERY_TIMEOUT", "REPORT_TIMEOUT", "POSITIVE_TTL", "NEGATIVE_TTL", "FAILURE_TTL", "CACHE_LIMIT", "INFLIGHT_LIMIT")},
        "scenarios": asyncio.run(run())}


CHILDREN = {"query": child_query, "convert": child_convert, "status": child_status, "mapping": child_mapping, "client": child_client}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def _materials(scenarios: list[dict[str, Any]]) -> dict[str, Any]:
    """场景引用到的素材，随契约一起输出，回放时不依赖素材文件。"""
    names = sorted({r["material"] for s in scenarios for route in s["routes"] for r in route["responses"] if "material" in r})
    out: dict[str, Any] = {}
    for name in names:
        group, key = name.split("/", 1)
        out.setdefault(group, {})[key] = MATERIAL[group][key]
    return out


MATERIAL = {**rec.MATERIAL, "fanart": json.loads(rec.TMDB_MATERIAL_PATH.read_text(encoding="utf-8"))["fanart"]}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t77")
    parser.add_argument("--only", choices=sorted(CHILDREN))
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        sys.stdout.flush()
        os._exit(0)  # 模拟服务的线程不等待

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def recognition_payload(scenarios: list[dict[str, Any]]) -> dict[str, Any]:
        import tempfile  # noqa: PLC0415

        return {"tmp": tempfile.gettempdir(), "material": MATERIAL, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "fake_uid": rec.FAKE_UID,
                "load_ts": rec.LOAD_TS, "baseline": rec.BASELINE, "scenarios": scenarios}

    def write(name: str, extra: dict[str, Any], document: dict[str, Any]) -> None:
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001
        transfer._write(output / f"{name}.json", {"meta": meta, **document})  # noqa: SLF001
        print(f"{name}：{extra}")

    def chain_document(mode: str) -> dict[str, Any]:
        import tempfile  # noqa: PLC0415

        scenarios = query_scenarios() if mode == "query" else convert_scenarios()
        with tempfile.TemporaryDirectory(prefix="mp77c-") as tmp:
            document = transfer._run_child(mode, python_repo, {**recognition_payload(scenarios), "tmp": tmp})  # noqa: SLF001
        return {"environment": {"baseline": rec.BASELINE, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "load_ts": rec.LOAD_TS, "call_ts": rec.CALL_TS},
                "materials": _materials(scenarios), **document}

    for mode in CHILDREN if args.only is None else [args.only]:
        if mode in ("query", "convert"):
            document = chain_document(mode)
            items = "exchanges" if mode == "query" else "calls"
            write(mode, {"scenarios": len(document["scenarios"]), items: sum(len(s[items]) for s in document["scenarios"])}, document)
        elif mode == "status":
            document = site._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
                "status", python_repo, {"db_url": url}, env))
            cards = sum(len(e["request"].get("body") or []) for e in document["exchanges"] if e["response"]["status"] == 200)
            write(mode, {"exchanges": len(document["exchanges"]), "cards": cards, "fixed_utc": FIXED_UTC}, document)
        elif mode == "mapping":
            document = transfer._run_child(mode, python_repo)  # noqa: SLF001
            write(mode, {"exchanges": len(document["exchanges"])}, document)
        else:
            document = transfer._run_child(mode, python_repo)  # noqa: SLF001
            write(mode, {"scenarios": len(document["scenarios"]), "steps": sum(len(s["steps"]) for s in document["scenarios"])}, document)
    return 0


if __name__ == "__main__":
    sys.exit(main())
