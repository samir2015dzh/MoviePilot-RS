#!/usr/bin/env python3
"""
从 Python 版导出刮削与 NFO 契约（工单 #44）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_scraping_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/scraping

输出：

- ``nfo.json``：``TmdbScraper``（电影、剧集、季、单集文档生成器与带替身 TMDB 客户端的 ``get_metadata_nfo``）、
  ``DoubanScraper``、``MediaScraperHelper`` 对各种媒体形态的 NFO 原文（``minidom`` 美化输出、转义、编码声明）或异常。
- ``images.json``：``TmdbScraper.get_metadata_img``（替身 TMDB 客户端，记录调用与语言）、``get_season_poster``、
  ``TheMovieDbModule._pick_best_tmdb_image_item`` / ``_process_tmdb_images`` / ``obtain_images``、豆瓣与通用刮削器的
  图片清单、``DoubanModule.obtain_images``。
- ``layout.json``：``ScrapingChain`` 的纯规则：图片后缀与文件名规范化、图片类型解析、季图片过滤、同类图片主体、
  保存目标（含季图片写入根目录）、别名扩展、``ScrapingConfig``/``ScrapingOption`` 解析、``_should_scrape`` 矩阵、
  同类图片存在性判断（替身存储）。
- ``artwork.json``：``normalize_artwork`` 对 JPEG、PNG、WebP（无损/有损/透明）、SVG 变体、其他格式与损坏数据的结果；
  WebP 转出的 PNG 记录模式、尺寸与像素摘要（编码字节随 zlib 实现变化，不比较）。
- ``batch.json``：``ScrapeBatchMixin`` 的批次聚合（登记、记录目标、完成、关闭）发出的 ``MetadataScrape`` 事件载荷。
- ``chain.json``：复用 ``export_recognition_contract.py`` 的 mock 代理子进程，在临时目录树上运行真实
  ``ScrapingChain.scrape_metadata`` / ``scrape_metadata_event``：TMDB、豆瓣、Fanart 刮削器经真实
  ``ModuleInvocationDispatcher`` 调用，图片经启动组合根的 ``_ScrapingHttpAdapter`` 流式下载，存储为真实
  ``LocalStorage``（直接访问模式）；记录请求、每次调用的结果、模块异常与执行后的目录树 ``final_tree``
  （NFO 原文、文件摘要；场景的初始文件 ``tree`` 原样保留）。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_scraping_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent
ROOT_MARK = "<root>"

MOVIE = "电影"
TV = "电视剧"
TMDB = "themoviedb"
DOUBAN = "douban"
IMG = "https://image.tmdb.org/t/p/original"

# ---------------------------------------------------------------------------
# NFO 用例
# ---------------------------------------------------------------------------

MOVIE_FULL = {
    "type": MOVIE, "title": "搏击俱乐部", "original_title": "Fight Club", "year": "1999",
    "release_date": "1999-10-15", "tmdb_id": 550, "imdb_id": "tt0137523", "media_source": TMDB, "media_id": "550",
    "overview": "一个患失眠症的白领遇到了肥皂商人泰勒……", "vote_average": 8.4, "runtime": 139, "content_rating": "R",
    "genres": [{"id": 18, "name": "剧情"}, {"id": 53, "name": "惊悚"}],
    "directors": [{"id": 7467, "name": "大卫·芬奇", "job": "Director"}],
    "actors": [
        {"id": 819, "name": "Edward Norton", "character": "The Narrator", "profile_path": "/8nytsqL59SFJTVYVrN72k6qkGgJ.jpg"},
        {"id": 287, "name": "Brad Pitt", "character": "Tyler Durden", "profile_path": None},
        {"id": 1283, "name": "Helena Bonham Carter", "role": "Marla Singer"},
    ],
    "production_companies": [{"id": 508, "name": "Regency Enterprises"}, {"id": 711, "name": None},
                             {"id": 4700, "name": "The Linson Company"}],
    "production_countries": [{"iso_3166_1": "US", "name": "United States of America"}, {"iso_3166_1": "DE"}],
}

TV_FULL = {
    "type": TV, "title": "绝命毒师", "original_title": "Breaking Bad", "year": "2008", "release_date": "2008-01-20",
    "tmdb_id": 1396, "tvdb_id": 81189, "imdb_id": "tt0903747", "media_source": TMDB, "media_id": "1396",
    "overview": "高中化学老师沃尔特·怀特……", "vote_average": 8.9, "runtime": None, "content_rating": "TV-MA",
    "genres": [{"id": 18, "name": "剧情"}, {"id": 80, "name": "犯罪"}],
    "directors": [], "actors": [{"id": 17419, "name": "Bryan Cranston", "character": "Walter White",
                                 "profile_path": "/7Jahy5LZX2Fo8fGJltMreAI49hC.jpg"}],
    "production_companies": [{"id": 11073, "name": "Sony Pictures Television Studios"}],
    "production_countries": [{"name": "United States of America"}],
}

SEASON_INFO = {
    "air_date": "2008-01-20", "name": "第 1 季", "overview": "第一季简介 & <细节>", "season_number": 1,
    "poster_path": "/1BP4xYv9ZG4ZVHkL7ocOziBbSYH.jpg", "vote_average": 8.3,
    "episodes": [
        {"episode_number": 1, "id": 62085, "name": "试播集", "overview": "沃尔特确诊癌症。", "air_date": "2008-01-20",
         "vote_average": 8.1, "still_path": "/ydlY3iPfeOAvu8gVqrxPoMvzNCn.jpg",
         "crew": [{"id": 66633, "name": "Vince Gilligan", "known_for_department": "Writing"},
                  {"id": 66634, "name": "Vince Director", "known_for_department": "Directing"},
                  {"id": None, "name": None, "known_for_department": "Directing"}],
         "guest_stars": [{"id": 92495, "name": "John Koyama", "known_for_department": "Acting",
                          "profile_path": "/uh4g85qbQGZZ0HH6IQI9fM9VUGS.png"},
                         {"id": 1, "name": "Crew Only", "known_for_department": "Crew"},
                         {"id": 2, "name": "No Photo", "known_for_department": "Acting"}]},
        {"episode_number": 2, "id": "62086", "name": None, "overview": None, "air_date": None, "vote_average": 0,
         "still_path": "/tjDNvbokPLtEnpFyFPyXMOd6Zr1.webp"},
        {"episode_number": 3, "id": "x", "name": "第三集", "air_date": "2008-02-10", "vote_average": 7.0},
        {"episode_number": 4, "id": 0, "name": "第四集", "air_date": "2008"},
        "not-a-dict",
    ],
}


def media(base: dict[str, Any], **changes: Any) -> dict[str, Any]:
    out = json.loads(json.dumps(base))
    for key, value in changes.items():
        if value is ...:
            out.pop(key, None)
        else:
            out[key] = value
    return out


NFO_CASES: list[dict[str, Any]] = [
    # TMDB 电影与剧集
    {"name": "tmdb_movie_full", "kind": "tmdb_movie", "media": MOVIE_FULL},
    {"name": "tmdb_movie_minimal", "kind": "tmdb_movie", "media": {"type": MOVIE}},
    {"name": "tmdb_movie_no_imdb_with_tvdb", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, imdb_id=None, tvdb_id=12345, content_rating=None, runtime=0)},
    {"name": "tmdb_movie_special_chars", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, title="Tom & Jerry <Uncut> \"Edition\" 'x'", original_title="A\tB\r\nC",
                    overview="<b>粗体</b> & ]] > 结尾", year=1999, vote_average=7.0,
                    directors=[{"id": "7\"4&<", "name": "D & <R>"}],
                    genres=[{"name": None}, {"name": "动作 & 冒险"}])},
    {"name": "tmdb_movie_rating_shapes", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, vote_average=0, imdb_id="", tmdb_id=None, runtime=95.5, year=None)},
    {"name": "tmdb_movie_float_rating", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, vote_average=1e-05, runtime=120)},
    {"name": "tmdb_movie_int_rating", "kind": "tmdb_movie", "media": media(MOVIE_FULL, vote_average=8)},
    {"name": "tmdb_movie_cdata_terminator", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, overview="bad ]]> overview")},
    {"name": "tmdb_movie_actor_without_id", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, actors=[{"name": None, "character": None, "role": None}],
                    directors=[{"name": "无 ID"}])},
    {"name": "tmdb_movie_unicode_and_empty_strings", "kind": "tmdb_movie",
     "media": media(MOVIE_FULL, title="", original_title="千と千尋の神隠し 😀", overview="", release_date="")},
    {"name": "tmdb_tv_full", "kind": "tmdb_tv", "media": TV_FULL},
    {"name": "tmdb_tv_minimal", "kind": "tmdb_tv", "media": {"type": TV, "title": "Show"}},
    {"name": "tmdb_tv_multiple_directors", "kind": "tmdb_tv",
     "media": media(TV_FULL, imdb_id=None, directors=[{"id": 1, "name": "A"}, {"id": 2, "name": "B"}],
                    production_countries=[], production_companies=None, genres=None)},
    # 季与单集生成器
    {"name": "tmdb_season_full", "kind": "tmdb_season", "seasoninfo": SEASON_INFO, "season": 1},
    {"name": "tmdb_season_empty", "kind": "tmdb_season", "seasoninfo": {}, "season": 0},
    {"name": "tmdb_season_name_default", "kind": "tmdb_season",
     "seasoninfo": {"air_date": "2019", "overview": "x"}, "season": 12},
    {"name": "tmdb_episode_full", "kind": "tmdb_episode", "episodeinfo": SEASON_INFO["episodes"][0],
     "tmdbid": 1396, "season": 1, "episode": 1},
    {"name": "tmdb_episode_string_id", "kind": "tmdb_episode", "episodeinfo": SEASON_INFO["episodes"][1],
     "tmdbid": 1396, "season": 1, "episode": 2},
    {"name": "tmdb_episode_invalid_id", "kind": "tmdb_episode", "episodeinfo": SEASON_INFO["episodes"][2],
     "tmdbid": 1396, "season": 1, "episode": 3},
    {"name": "tmdb_episode_zero_id_short_date", "kind": "tmdb_episode", "episodeinfo": SEASON_INFO["episodes"][3],
     "tmdbid": 1396, "season": 2, "episode": 10},
    {"name": "tmdb_episode_missing", "kind": "tmdb_episode", "episodeinfo": {}, "tmdbid": 1396, "season": 0,
     "episode": 0},
    {"name": "tmdb_episode_float_rating_and_id", "kind": "tmdb_episode",
     "episodeinfo": {"id": " 77 ", "vote_average": 6.25, "name": "N", "overview": "<o>"},
     "tmdbid": 1396, "season": 3, "episode": 4},
]

# get_metadata_nfo 的调度（替身 TMDB 客户端，记录调用）
NFO_DISPATCH_CASES: list[dict[str, Any]] = [
    {"name": "dispatch_movie", "media": MOVIE_FULL, "season": None, "episode": None},
    {"name": "dispatch_tv", "media": TV_FULL, "season": None, "episode": None},
    {"name": "dispatch_season", "media": TV_FULL, "season": 1, "episode": None,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "dispatch_season_zero_episode_zero", "media": TV_FULL, "season": 0, "episode": 0,
     "responses": {"get_tv_season_detail": {}}},
    {"name": "dispatch_episode", "media": TV_FULL, "season": 1, "episode": 1, "begin_episode": 1,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "dispatch_episode_mapped_number", "media": TV_FULL, "season": 3, "episode": 9, "begin_episode": 2,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "dispatch_episode_begin_none", "media": TV_FULL, "season": 1, "episode": 3, "begin_episode": None,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "dispatch_episode_group", "media": media(TV_FULL, episode_group="645589ac5b4fed0185ce7d2b"),
     "season": 2, "episode": 1, "begin_episode": 1,
     "responses": {"get_tv_group_detail": {"order": 2, "episodes": [
         {"episode_number": 1, "id": 99, "name": "组内第一集", "air_date": "2017-04-01"}]}}},
    {"name": "dispatch_group_season", "media": media(TV_FULL, episode_group="g1", tmdb_id=None), "season": 1,
     "episode": None, "responses": {"get_tv_group_detail": {}}},
    {"name": "dispatch_season_without_tmdbid", "media": media(TV_FULL, tmdb_id=None), "season": 1, "episode": None},
    {"name": "dispatch_episode_without_tmdbid_group", "media": media(TV_FULL, tmdb_id=None, episode_group="g2"),
     "season": 1, "episode": 1, "begin_episode": 1, "responses": {"get_tv_group_detail": SEASON_INFO}},
    {"name": "dispatch_unknown_type", "media": media(TV_FULL, type=None), "season": None, "episode": None},
]

DOUBAN_MOVIE = {
    "type": MOVIE, "title": "沙丘", "year": "2021", "release_date": "2021-10-22", "douban_id": "3001114",
    "media_source": DOUBAN, "media_id": "3001114", "overview": "保罗·厄崔迪……", "vote_average": 7.7,
    "directors": [{"name": "丹尼斯·维伦纽瓦", "id": "1003499"}],
    "actors": [{"name": "提莫西·查拉梅", "character": "Paul", "avatar": {"normal": "https://img1.doubanio.com/a.jpg"},
                "url": "https://movie.douban.com/celebrity/1/"},
               {"name": "丽贝卡·弗格森", "role": "Jessica", "avatar": {}, "url": None}],
}

DOUBAN_CASES: list[dict[str, Any]] = [
    {"name": "douban_movie", "media": DOUBAN_MOVIE, "season": None},
    {"name": "douban_movie_empty", "media": {"type": MOVIE}, "season": None},
    {"name": "douban_tv", "media": media(DOUBAN_MOVIE, type=TV, title="进击的巨人"), "season": None},
    {"name": "douban_season", "media": media(DOUBAN_MOVIE, type=TV), "season": 2},
    {"name": "douban_season_without_date", "media": media(DOUBAN_MOVIE, type=TV, release_date=None), "season": 0},
    {"name": "douban_actor_avatar_none", "media": media(DOUBAN_MOVIE, actors=[{"name": "x", "avatar": None}]),
     "season": None},
    {"name": "douban_special_chars", "media": media(DOUBAN_MOVIE, title="A&B<C>", overview="]]>",
                                                    vote_average=None), "season": None},
]

IMDB_TV = {
    "type": TV, "title": "Severance", "original_title": "Severance", "year": "2022", "release_date": "2022-02-18",
    "media_source": "imdb", "media_id": "tt11280740", "imdb_id": "tt11280740", "overview": "A & B",
    "vote_average": "8.7",
    "season_info": [{"season_number": 1, "episodes": [{"episode_number": 1, "id": "tt11650328"},
                                                      {"episode_number": 2}]}],
    "genres": [{"name": "Drama"}, "Thriller", {"name": ""}],
    "production_companies": ["Red Hour", {"name": "Fifth Season"}],
    "directors": [{"name": "Ben Stiller"}, "Aoife McArdle"],
    "actors": [{"name": "Adam Scott", "character": "Mark", "avatar": {"medium": "https://m/a.jpg"}},
               {"name": "Britt Lower", "role": "Helly", "images": {"large": "https://m/b.png"}},
               {"name": "Zach", "avatar": "not-a-dict"}, "skip"],
    "poster_path": "https://m.example/poster.PNG?x=1", "backdrop_path": "https://m.example/bg.gif",
}

HELPER_CASES: list[dict[str, Any]] = [
    {"name": "helper_movie", "media": media(MOVIE_FULL, media_source=TMDB), "season": None, "episode": None},
    {"name": "helper_tv", "media": IMDB_TV, "season": None, "episode": None},
    {"name": "helper_season", "media": IMDB_TV, "season": 1, "episode": None},
    {"name": "helper_episode_identity", "media": IMDB_TV, "season": 1, "episode": 1},
    {"name": "helper_episode_without_identity", "media": IMDB_TV, "season": 1, "episode": 2},
    {"name": "helper_episode_unknown_season", "media": IMDB_TV, "season": 5, "episode": 1},
    {"name": "helper_tmdb_episode_uses_main_identity", "media": TV_FULL, "season": 1, "episode": 2},
    {"name": "helper_no_identity", "media": {"type": MOVIE, "title": "x", "vote_average": 0}, "season": None,
     "episode": None},
]

# ---------------------------------------------------------------------------
# 图片用例
# ---------------------------------------------------------------------------

MOVIE_IMAGES = {"id": 550, "posters": [
    {"file_path": "/p_low.jpg", "vote_average": 5.1, "vote_count": 3, "iso_639_1": "en"},
    {"file_path": "/p_high.jpg", "vote_average": 5.3, "vote_count": 1, "iso_639_1": "zh"},
    {"file_path": "/p_tie.jpg", "vote_average": 5.3, "vote_count": 1, "iso_639_1": None},
], "backdrops": [
    {"file_path": "/b_a.jpg", "vote_average": None, "vote_count": None},
    {"file_path": "/b_b.png", "vote_average": 0, "vote_count": 2},
], "logos": [
    {"file_path": "/l_en.png", "vote_average": 9, "vote_count": 9, "iso_639_1": "en"},
    {"file_path": "/l_zh_tw.png", "vote_average": 1, "vote_count": 1, "iso_639_1": "zh", "iso_3166_1": "TW"},
    {"file_path": "/l_zh_cn.svg", "vote_average": 1, "vote_count": 1, "iso_639_1": "zh", "iso_3166_1": "CN"},
    {"file_path": "/l_ja.png", "vote_average": 10, "vote_count": 10, "iso_639_1": "ja"},
]}

TMDB_IMG_CASES: list[dict[str, Any]] = [
    {"name": "main_all_present", "media": media(MOVIE_FULL, poster_path=f"{IMG}/poster.jpg",
                                                backdrop_path=f"{IMG}/backdrop.png", logo_path=f"{IMG}/logo.svg",
                                                original_language="en"), "season": None, "episode": None},
    {"name": "main_missing_poster_fetches_images",
     "media": media(MOVIE_FULL, poster_path=None, backdrop_path=f"{IMG}/bd.jpg", original_language="en"),
     "season": None, "episode": None, "responses": {"get_movie_images": MOVIE_IMAGES}},
    {"name": "main_missing_both_tv_images",
     "media": media(TV_FULL, poster_path="", backdrop_path=None, original_language="ja"),
     "season": None, "episode": None, "responses": {"get_tv_images": MOVIE_IMAGES}},
    {"name": "main_images_empty", "media": media(MOVIE_FULL, poster_path=None), "season": None, "episode": None,
     "responses": {"get_movie_images": {}}},
    {"name": "main_non_http_paths_ignored",
     "media": media(MOVIE_FULL, poster_path="/local.jpg", backdrop_path="ftp://x/y.jpg", logo_path="http://h/l"),
     "season": None, "episode": None, "responses": {"get_movie_images": {"posters": [], "backdrops": [{}]}}},
    {"name": "main_original_image_switch",
     "media": media(MOVIE_FULL, poster_path=f"{IMG}/poster.jpg", backdrop_path=f"{IMG}/backdrop.jpg",
                    original_language="en"),
     "season": None, "episode": None, "settings": {"TMDB_SCRAP_ORIGINAL_IMAGE": True},
     "responses": {"get_info": {"poster_path": "/orig_poster.png", "backdrop_path": None, "still_path": "/s.jpg",
                                "title": "Fight Club"}}},
    {"name": "main_original_image_info_missing",
     "media": media(TV_FULL, poster_path=f"{IMG}/p.jpg", backdrop_path=f"{IMG}/b.jpg", original_language=None),
     "season": None, "episode": None, "settings": {"TMDB_SCRAP_ORIGINAL_IMAGE": True},
     "responses": {"get_info": None}},
    {"name": "main_without_tmdbid", "media": media(MOVIE_FULL, tmdb_id=None, poster_path=None,
                                                   backdrop_path=f"{IMG}/b.jpg"),
     "season": None, "episode": None, "settings": {"TMDB_SCRAP_ORIGINAL_IMAGE": True}},
    {"name": "season_poster", "media": TV_FULL, "season": 1, "episode": None,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "season_poster_specials", "media": TV_FULL, "season": 0, "episode": None,
     "responses": {"get_tv_season_detail": {"poster_path": "/sp.png"}}},
    {"name": "season_poster_three_digits", "media": TV_FULL, "season": 100, "episode": None,
     "responses": {"get_tv_season_detail": {"poster_path": "/s100"}}},
    {"name": "season_without_poster", "media": TV_FULL, "season": 2, "episode": None,
     "responses": {"get_tv_season_detail": {"name": "x"}}},
    {"name": "season_detail_empty", "media": TV_FULL, "season": 2, "episode": None,
     "responses": {"get_tv_season_detail": {}}},
    {"name": "season_without_tmdbid", "media": media(TV_FULL, tmdb_id=None), "season": 1, "episode": None},
    {"name": "season_original_language", "media": media(TV_FULL, original_language="en"), "season": 1,
     "episode": None, "settings": {"TMDB_SCRAP_ORIGINAL_IMAGE": True},
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "episode_still", "media": TV_FULL, "season": 1, "episode": 1,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "episode_still_webp", "media": TV_FULL, "season": 1, "episode": 2,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "episode_without_still", "media": TV_FULL, "season": 1, "episode": 3,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "episode_not_found", "media": TV_FULL, "season": 1, "episode": 30,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
    {"name": "episode_season_empty", "media": TV_FULL, "season": 1, "episode": 1,
     "responses": {"get_tv_season_detail": {}}},
    {"name": "episode_group_still", "media": media(TV_FULL, episode_group="g3", original_language="en"),
     "season": 2, "episode": 1, "settings": {"TMDB_SCRAP_ORIGINAL_IMAGE": True},
     "responses": {"get_tv_group_detail": {"episodes": [{"episode_number": 1, "still_path": "/g.jpg"}]}}},
    {"name": "episode_zero_is_season", "media": TV_FULL, "season": 1, "episode": 0,
     "responses": {"get_tv_season_detail": SEASON_INFO}},
]

PICK_CASES: list[dict[str, Any]] = [
    {"images": MOVIE_IMAGES["logos"], "locale": None},
    {"images": MOVIE_IMAGES["logos"], "locale": "zh"},
    {"images": MOVIE_IMAGES["logos"], "locale": "zh-CN"},
    {"images": MOVIE_IMAGES["logos"], "locale": "zh_TW"},
    {"images": MOVIE_IMAGES["logos"], "locale": " ZH - tw "},
    {"images": MOVIE_IMAGES["logos"], "locale": "fr"},
    {"images": MOVIE_IMAGES["logos"], "locale": ""},
    {"images": MOVIE_IMAGES["posters"], "locale": "de"},
    {"images": [{"file_path": "/a", "iso_639_1": ""}, {"file_path": "/b", "iso_639_1": "fr", "vote_average": 9}],
     "locale": "zh"},
    {"images": [{"file_path": "/a", "vote_average": "7.5", "vote_count": "3"},
                {"file_path": "/b", "vote_average": 7.5, "vote_count": 4}], "locale": None},
    {"images": [], "locale": "zh"},
    {"images": None, "locale": "zh"},
]

PROCESS_CASES: list[dict[str, Any]] = [
    {"name": "fill_all", "media": media(MOVIE_FULL), "images": MOVIE_IMAGES, "locale": "zh"},
    {"name": "fill_all_zh_tw", "media": media(MOVIE_FULL), "images": MOVIE_IMAGES, "locale": "zh-TW"},
    {"name": "fill_all_empty_locale", "media": media(MOVIE_FULL), "images": MOVIE_IMAGES, "locale": " "},
    {"name": "keep_existing", "media": media(MOVIE_FULL, poster_path="P", backdrop_path="B", logo_path="L",
                                             logo_language="x"), "images": MOVIE_IMAGES, "locale": "zh"},
    {"name": "list_payload", "media": media(MOVIE_FULL), "images": [MOVIE_IMAGES, {}], "locale": "en"},
    {"name": "logo_language_only_lang", "media": media(MOVIE_FULL),
     "images": {"logos": [{"file_path": "/l.png", "iso_639_1": "EN"}]}, "locale": "en"},
    {"name": "logo_without_language", "media": media(MOVIE_FULL),
     "images": {"logos": [{"file_path": "/l.png", "iso_3166_1": "US"}]}, "locale": "en"},
    {"name": "logo_without_path", "media": media(MOVIE_FULL), "images": {"logos": [{"iso_639_1": "en"}]},
     "locale": "en"},
]

OBTAIN_CASES: list[dict[str, Any]] = [
    {"name": "tmdb_movie", "module": "tmdb", "media": media(MOVIE_FULL), "responses": {"get_movie_images": MOVIE_IMAGES}},
    {"name": "tmdb_tv", "module": "tmdb", "media": media(TV_FULL, original_language="en"),
     "responses": {"get_tv_images": MOVIE_IMAGES}},
    {"name": "tmdb_all_present", "module": "tmdb",
     "media": media(MOVIE_FULL, poster_path="p", backdrop_path="b", logo_path="l")},
    {"name": "tmdb_no_tmdbid", "module": "tmdb", "media": media(MOVIE_FULL, tmdb_id=None)},
    {"name": "tmdb_other_source", "module": "tmdb", "media": media(DOUBAN_MOVIE, tmdb_id=1),
     "settings": {"RECOGNIZE_SOURCE": DOUBAN}},
    {"name": "tmdb_other_source_recognize_tmdb", "module": "tmdb", "media": media(DOUBAN_MOVIE, tmdb_id=1),
     "responses": {"get_movie_images": {}}},
    {"name": "douban_movie", "module": "douban", "media": media(DOUBAN_MOVIE),
     "settings": {"RECOGNIZE_SOURCE": DOUBAN},
     "responses": {"movie_photos": {"photos": [{"image": {"large": {"url": "https://img9.doubanio.com/p1.jpg"}}},
                                               {"image": {"large": {"url": "https://img9.doubanio.com/p2.jpg"}}}]}}},
    {"name": "douban_tv_media_source", "module": "douban", "media": media(DOUBAN_MOVIE, type=TV),
     "responses": {"tv_photos": {"photos": [{"image": {}}]}}},
    {"name": "douban_has_backdrop", "module": "douban", "media": media(DOUBAN_MOVIE, backdrop_path="x")},
    {"name": "douban_no_id", "module": "douban", "media": media(DOUBAN_MOVIE, douban_id=None)},
    {"name": "douban_other_source", "module": "douban", "media": media(MOVIE_FULL, douban_id="1")},
    {"name": "douban_no_photos", "module": "douban", "media": media(DOUBAN_MOVIE),
     "responses": {"movie_photos": {"photos": []}}},
    {"name": "douban_info_none", "module": "douban", "media": media(DOUBAN_MOVIE),
     "responses": {"movie_photos": None}},
]

DOUBAN_IMG_CASES: list[dict[str, Any]] = [
    {"media": media(DOUBAN_MOVIE, poster_path="https://img1.doubanio.com/view/p1.webp",
                    backdrop_path="https://img1.doubanio.com/view/b"), "season": None, "episode": None},
    {"media": media(DOUBAN_MOVIE, poster_path="https://img1.doubanio.com/p.jpg"), "season": 1, "episode": None},
    {"media": media(DOUBAN_MOVIE, poster_path="https://img1.doubanio.com/p.jpg"), "season": None, "episode": 3},
    {"media": media(DOUBAN_MOVIE, poster_path="https://img1.doubanio.com/p.jpg"), "season": None, "episode": 0},
    {"media": media(DOUBAN_MOVIE), "season": None, "episode": None},
]

HELPER_IMG_CASES: list[dict[str, Any]] = [
    {"media": IMDB_TV, "season": None, "episode": None},
    {"media": IMDB_TV, "season": 1, "episode": None},
    {"media": IMDB_TV, "season": None, "episode": 1},
    {"media": media(IMDB_TV, poster_path="https://h/a.JPEG", backdrop_path="https://h/b.webp?x=.png"),
     "season": None, "episode": None},
    {"media": media(IMDB_TV, poster_path=None, backdrop_path=""), "season": None, "episode": None},
]

# ---------------------------------------------------------------------------
# 规则用例
# ---------------------------------------------------------------------------

SUFFIX_INPUTS = [None, "", "poster.jpg", "poster.JPEG", "poster.jpeg", "logo.PNG", "a.webp", "b.svg", "c.gif",
                 "d", "https://h/x/poster.png?size=1", "https://h/x/poster?f=a.png", "https://h/a.b/c",
                 ".jpg", "dir.png/", "x.tar.gz", "show4kbackground.Webp#frag", "SEASON01-POSTER.JPG"]

IMAGE_NAMES = ["poster.jpg", "Poster.PNG", "backdrop.jpg", "fanart.jpg", "background.jpg", "show4kbackground.jpg",
               "movie4kbackground.png", "logo.png", "clearlogo.png", "disc.png", "cdart.png", "banner.jpg",
               "thumb.jpg", "landscape.jpg", "clearart.png", "episode-thumb.jpg", "season01-poster.jpg",
               "season-specials-banner.jpg", "season00-thumb.jpg", "season12-landscape.jpg",
               "season01-show4kbackground.jpg", "season01-episode-thumb.jpg", "seasonposter.jpg", "season-poster.jpg",
               "keyart.jpg", "Breaking.Bad.S01E01.jpg", "breaking.bad.s01e01-thumb.png", "other-thumb.jpg"]

TARGET_CASES: list[dict[str, Any]] = []


def _target(name: str, current: dict[str, Any], item_type: str, metadata: str, hint: str | None,
            parent: Any = "lookup", **settings: Any) -> None:
    TARGET_CASES.append({"name": name, "current": current, "item_type": item_type, "metadata": metadata,
                         "hint": hint, "parent": parent, "settings": settings})


_MOVIE_FILE = {"path": "/movies/Avatar (2009)/avatar.mkv", "type": "file"}
_MOVIE_DIR = {"path": "/movies/Avatar (2009)", "type": "dir"}
_TV_DIR = {"path": "/tv/Show", "type": "dir"}
_SEASON_DIR = {"path": "/tv/Show/Season 1", "type": "dir"}
_SPECIALS_DIR = {"path": "/tv/Show/Specials", "type": "dir"}
_EPISODE = {"path": "/tv/Show/Season 1/Show.S01E01.mkv", "type": "file"}
_target("movie_file_nfo", _MOVIE_FILE, "MOVIE", "NFO", None)
_target("movie_file_nfo_explicit_parent", _MOVIE_FILE, "MOVIE", "NFO", None, parent={"path": "/elsewhere"})
_target("movie_file_nfo_parent_missing", _MOVIE_FILE, "MOVIE", "NFO", None, parent=None)
_target("movie_file_nfo_parent_without_path", _MOVIE_FILE, "MOVIE", "NFO", None, parent={"path": ""})
_target("movie_dir_nfo", _MOVIE_DIR, "MOVIE", "NFO", None)
_target("movie_dir_nfo_trailing_slash", {"path": "/movies/Avatar (2009)/", "type": "dir"}, "MOVIE", "NFO", None)
_target("tv_nfo", _TV_DIR, "TV", "NFO", None)
_target("season_nfo", _SEASON_DIR, "SEASON", "NFO", "ignored.nfo")
_target("episode_nfo", _EPISODE, "EPISODE", "NFO", None)
_target("episode_nfo_parent_missing", _EPISODE, "EPISODE", "NFO", None, parent=None)
_target("movie_file_poster_parent", _MOVIE_FILE, "MOVIE", "POSTER", "Poster.JPEG")
_target("movie_file_poster_parent_missing", _MOVIE_FILE, "MOVIE", "POSTER", "poster.jpg", parent=None)
_target("movie_dir_poster", _MOVIE_DIR, "MOVIE", "POSTER", "poster.jpg")
_target("movie_dir_4k_background", _MOVIE_DIR, "MOVIE", "BACKDROP", "movie4kbackground.webp")
_target("movie_dir_clearlogo", _MOVIE_DIR, "MOVIE", "LOGO", "ClearLogo.PNG?x=1")
_target("movie_dir_no_hint", _MOVIE_DIR, "MOVIE", "POSTER", None)
_target("tv_poster", _TV_DIR, "TV", "POSTER", "poster.jpg")
_target("tv_season_prefixed", _TV_DIR, "TV", "POSTER", "season01-poster.jpg")
for _meta_type, _hint in (("POSTER", "season01-poster.jpg"), ("BANNER", "season01-banner.png"),
                          ("THUMB", "season01-thumb.jpg"), ("BACKDROP", "season01-fanart.jpg"),
                          ("LANDSCAPE", "season01-landscape.jpg"), ("LOGO", "season01-logo.png"),
                          ("POSTER", "poster.jpg"), ("CLEARART", "season01-clearart.png")):
    _target(f"season_{_meta_type.lower()}_{_hint}", _SEASON_DIR, "SEASON", _meta_type, _hint)
    _target(f"season_{_meta_type.lower()}_{_hint}_root_off", _SEASON_DIR, "SEASON", _meta_type, _hint,
            SCRAP_SEASON_IMAGE_TO_ROOT=False)
_target("season_specials_poster", _SPECIALS_DIR, "SEASON", "POSTER", "season-specials-poster.jpg")
_target("season_poster_parent_given", _SEASON_DIR, "SEASON", "POSTER", "Season01-Poster.JPEG",
        parent={"path": "/tv/Show"})
_target("season_poster_parent_missing", _SEASON_DIR, "SEASON", "POSTER", "season01-poster.jpg", parent=None)
_target("season_poster_hint_none", _SEASON_DIR, "SEASON", "POSTER", None)
_target("episode_thumb", _EPISODE, "EPISODE", "THUMB", "episode-thumb.webp")
_target("episode_thumb_parent_missing", _EPISODE, "EPISODE", "THUMB", "episode-thumb.jpg", parent=None)
_target("episode_poster_stays", _EPISODE, "EPISODE", "POSTER", "poster.jpg")

ALIAS_CASES: list[dict[str, Any]] = [
    {"name": "backdrop", "targets": [["/m", "/m/backdrop.jpg"]], "item_type": "MOVIE"},
    {"name": "fanart", "targets": [["/m", "/m/fanart.png"]], "item_type": "MOVIE"},
    {"name": "thumb", "targets": [["/m", "/m/thumb.jpg"]], "item_type": "TV"},
    {"name": "landscape", "targets": [["/m", "/m/LANDSCAPE.jpg"]], "item_type": "TV"},
    {"name": "poster_no_alias", "targets": [["/m", "/m/poster.jpg"]], "item_type": "MOVIE"},
    {"name": "season_prefix", "targets": [["/tv", "/tv/season01-thumb.jpg"], ["/tv/S1", "/tv/S1/thumb.jpg"]],
     "item_type": "SEASON"},
    {"name": "alias_skip_policy", "targets": [["/m", "/m/backdrop.jpg"]], "item_type": "MOVIE",
     "switchs": {"movie_backdrop": "skip"}},
    {"name": "alias_thumb_skip_landscape", "targets": [["/m", "/m/thumb.jpg"]], "item_type": "EPISODE"},
    {"name": "alias_already_present", "targets": [["/m", "/m/backdrop.jpg"], ["/m", "/m/fanart.jpg"]],
     "item_type": "MOVIE"},
    {"name": "alias_switch_off", "targets": [["/m", "/m/backdrop.jpg"]], "item_type": "MOVIE",
     "settings": {"SCRAP_IMAGE_ALIAS": False}},
    {"name": "alias_empty_path", "targets": [["/m", None], ["/m", "/m/thumb"]], "item_type": "MOVIE"},
]

CONFIG_CASES: list[dict[str, Any]] = [
    {"name": "default", "config": None},
    {"name": "empty", "config": {}},
    {"name": "overrides_values", "config": {"movie_nfo": "跳过", "movie_poster": "覆盖", "tv_logo": "MissingOnly",
                                            "season_nfo": "OVERWRITE", "episode_thumb": "skip"}},
    {"name": "legacy_bools", "config": {"movie_nfo": True, "movie_poster": False, "episode_nfo": False}},
    {"name": "extra_supported_pairs", "config": {"episode_poster": "覆盖", "season_logo": "仅缺失",
                                                 "tv_disc": True}},
    {"name": "keys_without_underscore", "config": {"movienfo": "skip", "": "skip"}},
    {"name": "mixed_case_key_not_looked_up", "config": {"Movie_NFO": "skip"}},
    {"name": "invalid_values_keep_default", "config": {"movie_nfo": 1, "tv_nfo": None, "season_nfo": 1.5}},
    {"name": "invalid_policy_text", "config": {"movie_nfo": "sometimes"}},
    {"name": "invalid_target", "config": {"film_nfo": "skip"}},
    {"name": "invalid_metadata", "config": {"movie_trailer": "skip"}},
    {"name": "extra_underscore_metadata", "config": {"movie_nfo_extra": "skip"}},
    {"name": "target_by_value", "config": {"电影_NFO": "跳过"}},
]

SHOULD_SCRAPE = [[policy, exists, overwrite] for policy in ("MISSINGONLY", "SKIP", "OVERWRITE")
                 for exists in (False, True) for overwrite in (False, True)]

EXISTS_CASES: list[dict[str, Any]] = [
    {"name": "exact_file", "dir": "/m", "image": "/m/poster.jpg", "metadata": "POSTER", "items": ["poster.jpg"]},
    {"name": "exact_is_dir", "dir": "/m", "image": "/m/poster.jpg", "metadata": "POSTER", "items": [],
     "dirs": ["poster.jpg"]},
    {"name": "other_extension_and_case", "dir": "/m", "image": "/m/poster.jpg", "metadata": "POSTER",
     "items": ["Poster.PNG"]},
    {"name": "jpeg_normalized", "dir": "/m", "image": "/m/poster.png", "metadata": "POSTER", "items": ["POSTER.Jpeg"]},
    {"name": "unsupported_extension", "dir": "/m", "image": "/m/poster.jpg", "metadata": "POSTER",
     "items": ["poster.gif", "poster.jpg.bak"]},
    {"name": "backdrop_aliases", "dir": "/m", "image": "/m/backdrop.jpg", "metadata": "BACKDROP",
     "items": ["fanart.webp"]},
    {"name": "background_alias", "dir": "/m", "image": "/m/background.jpg", "metadata": "BACKDROP",
     "items": ["show4kbackground.jpg"]},
    {"name": "thumb_landscape_cross", "dir": "/m", "image": "/m/thumb.jpg", "metadata": "THUMB",
     "items": ["landscape.png"]},
    {"name": "landscape_thumb_cross", "dir": "/m", "image": "/m/landscape.jpg", "metadata": "LANDSCAPE",
     "items": ["thumb.svg"]},
    {"name": "episode_thumb_not_aliased", "dir": "/tv/S1", "image": "/tv/S1/Show.S01E01.jpg", "metadata": "THUMB",
     "items": ["thumb.jpg", "show.s01e01-thumb.jpg"]},
    {"name": "episode_thumb_same_stem", "dir": "/tv/S1", "image": "/tv/S1/Show.S01E01.jpg", "metadata": "THUMB",
     "items": ["show.s01e01.PNG"]},
    {"name": "logo_clearlogo", "dir": "/m", "image": "/m/logo.png", "metadata": "LOGO", "items": ["clearlogo.png"]},
    {"name": "season_prefixed_exact_only", "dir": "/tv", "image": "/tv/season01-poster.jpg", "metadata": "POSTER",
     "items": ["poster.jpg", "season01-poster.webp"]},
    {"name": "list_failed", "dir": "/m", "image": "/m/poster.jpg", "metadata": "POSTER", "items": None},
    {"name": "missing", "dir": "/m", "image": "/m/disc.png", "metadata": "DISC", "items": ["cdart.jpg"]},
    {"name": "cache_reused", "dir": "/m", "image": "/m/banner.jpg", "metadata": "BANNER", "items": ["banner.png"],
     "twice": "/m/thumb.jpg"},
]

# ---------------------------------------------------------------------------
# 批次聚合用例
# ---------------------------------------------------------------------------

BATCH_CASES: list[dict[str, Any]] = [
    {"name": "single_batch", "steps": [
        {"op": "register", "task": "a"}, {"op": "register", "task": "b"},
        {"op": "record", "task": "a", "info": {"target": "/lib/Movie (2020)", "files": ["/lib/Movie (2020)/m.mkv"]}},
        {"op": "finish", "task": "a"},
        {"op": "record", "task": "b", "info": {"target": "/lib/Movie (2020)",
                                                "files": ["/lib/Movie (2020)/m.zh.srt", "/lib/Movie (2020)/m.mkv"]}},
        {"op": "close", "batch": "B1"}, {"op": "finish", "task": "b"}]},
    {"name": "close_before_register_flushes_empty", "steps": [
        {"op": "close", "batch": "B1"}, {"op": "register", "task": "a"}, {"op": "finish", "task": "a"}]},
    {"name": "multiple_targets_and_skips", "steps": [
        {"op": "register", "task": "a"}, {"op": "register", "task": "c"}, {"op": "register", "task": "d"},
        {"op": "record", "task": "a", "info": {"target": "/tv/Show", "files": ["/tv/Show/S1/e1.mkv", "", None]}},
        {"op": "record", "task": "c", "info": {"target": "/tv/Other", "files": ["/tv/Other/e1.mkv"],
                                               "need_scrape": False}},
        {"op": "record", "task": "d", "info": {"target": None, "files": ["x"]}},
        {"op": "record", "task": "e", "info": {"target": "/tv/Show", "files": ["/tv/Show/S1/e2.mkv"]}},
        {"op": "finish", "task": "a"}, {"op": "finish", "task": "c"}, {"op": "close", "batch": "B1"},
        {"op": "finish", "task": "d"}]},
    {"name": "meta_filled_from_later_task", "steps": [
        {"op": "register", "task": "nometa"}, {"op": "register", "task": "a"},
        {"op": "record", "task": "nometa", "info": {"target": "/lib/M", "files": ["/lib/M/a.mkv"]}},
        {"op": "record", "task": "a", "info": {"target": "/lib/M", "files": ["/lib/M/a.mkv", "/lib/M/b.mkv"]}},
        {"op": "close", "batch": "B1"}, {"op": "finish", "task": "a"}, {"op": "finish", "task": "nometa"}]},
    {"name": "non_media_and_no_batch", "steps": [
        {"op": "register", "task": "sub"}, {"op": "register", "task": "nobatch"},
        {"op": "record", "task": "sub", "info": {"target": "/lib/M", "files": ["/lib/M/a.srt"]}},
        {"op": "record", "task": "nobatch", "info": {"target": "/lib/M", "files": ["/lib/M/a.mkv"]}},
        {"op": "finish", "task": "sub"}, {"op": "finish", "task": "unknown"}, {"op": "close", "batch": None},
        {"op": "close", "batch": "B1"}]},
    {"name": "direct_event", "steps": [
        {"op": "send", "task": "a", "info": {"target": "/lib/M", "files": ["/lib/M/a.mkv", "/lib/M/a.mkv"]}},
        {"op": "send", "task": "sub", "info": {"target": "/lib/M", "files": ["/lib/M/a.srt"]}},
        {"op": "send", "task": "a", "info": {"target": None, "files": []}},
        {"op": "send", "task": "a", "info": {"target": "/lib/N", "files": None, "need_scrape": False}}]},
    {"name": "two_batches", "steps": [
        {"op": "register", "task": "a"}, {"op": "register", "task": "b2"},
        {"op": "record", "task": "a", "info": {"target": "/lib/A", "files": ["/lib/A/a.mkv"]}},
        {"op": "record", "task": "b2", "info": {"target": "/lib/B", "files": ["/lib/B/b.mkv"]}},
        {"op": "close", "batch": "B2"}, {"op": "finish", "task": "b2"}, {"op": "finish", "task": "a"},
        {"op": "close", "batch": "B1"}, {"op": "close", "batch": "B1"}]},
]

BATCH_TASKS = {
    "a": {"path": "/dl/a.mkv", "batch": "B1", "meta": "A.2020.mkv", "media": "Movie A"},
    "b": {"path": "/dl/b.mkv", "batch": "B1", "meta": "B.2020.mkv", "media": "Movie B"},
    "c": {"path": "/dl/c.mkv", "batch": "B1", "meta": "C", "media": "C"},
    "d": {"path": "/dl/d.mkv", "batch": "B1", "meta": "D", "media": "D"},
    "e": {"path": "/dl/e.mkv", "batch": "B1", "meta": "E", "media": "E"},
    "nometa": {"path": "/dl/n.mkv", "batch": "B1", "meta": None, "media": None},
    "sub": {"path": "/dl/a.srt", "batch": "B1", "meta": "S", "media": "S", "media_file": False},
    "nobatch": {"path": "/dl/x.mkv", "batch": None, "meta": "X", "media": "X"},
    "b2": {"path": "/dl/b2.mkv", "batch": "B2", "meta": "B2", "media": "B2"},
}

# ---------------------------------------------------------------------------
# 子进程：纯规则与生成器
# ---------------------------------------------------------------------------


def _bootstrap(python_repo: str, overrides: dict[str, Any] | None = None) -> dict[str, Any]:
    """导入 Python 版运行时：站点资源占位、运行期设置（可覆盖）与识别装配（同识别契约脚本）。"""
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values = dict(overrides or {})
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    from app.adapters.system import rust as rust_accelerator  # noqa: PLC0415
    from app.domain.meta.customization import configure_customization_provider  # noqa: PLC0415
    from app.domain.meta.releasegroup import configure_release_groups_provider  # noqa: PLC0415
    from app.domain.meta.runtime import configure_recognition_runtime  # noqa: PLC0415
    from app.domain.meta.variant import configure_content_variant_provider  # noqa: PLC0415
    from app.domain.meta.words import configure_custom_words_provider  # noqa: PLC0415
    from app.domain.metainfo import clear_rust_parse_options_cache  # noqa: PLC0415

    configure_customization_provider(lambda: [])
    configure_content_variant_provider(lambda: [])
    configure_release_groups_provider(lambda: [])
    configure_custom_words_provider(lambda: [])
    configure_recognition_runtime(
        media_extensions_provider=lambda: (*settings.RMT_MEDIAEXT, *settings.RMT_SUBEXT, *settings.RMT_AUDIOEXT),
        accelerator=rust_accelerator,
    )
    clear_rust_parse_options_cache()
    import logging  # noqa: PLC0415

    logging.disable(logging.CRITICAL)
    return values


def _raises(err: BaseException) -> dict[str, Any]:
    return {"raises": type(err).__name__, "message": str(err)}


def _media_info(spec: dict[str, Any]) -> Any:
    from app.domain.context import MediaInfo  # noqa: PLC0415

    info = MediaInfo()
    info.from_dict(json.loads(json.dumps(spec)))
    return info


class _Recorder:
    """替身 TMDB / 豆瓣客户端共用的调用记录与应答表。"""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []
        self.responses: dict[str, Any] = {}

    def reset(self, responses: dict[str, Any] | None) -> None:
        self.calls = []
        self.responses = json.loads(json.dumps(responses or {}))

    def answer(self, language: Any, method: str, args: list[Any]) -> Any:
        self.calls.append({"language": language, "method": method, "args": args})
        return json.loads(json.dumps(self.responses.get(method, {} if method != "get_info" else None)))


RECORDER = _Recorder()


class _FakeTmdbApi:
    """``TmdbApi`` 替身：记录构造语言、方法与参数，按用例应答。"""

    def __init__(self, language: Any = None, **_: Any) -> None:
        self.language = language

    def get_tv_season_detail(self, tmdbid: Any, season: Any) -> Any:
        return RECORDER.answer(self.language, "get_tv_season_detail", [tmdbid, season])

    def get_tv_group_detail(self, group_id: Any, season: Any) -> Any:
        return RECORDER.answer(self.language, "get_tv_group_detail", [group_id, season])

    def get_movie_images(self, tmdbid: Any, original_language: Any = None) -> Any:
        return RECORDER.answer(self.language, "get_movie_images", [tmdbid, original_language])

    def get_tv_images(self, tmdbid: Any, original_language: Any = None) -> Any:
        return RECORDER.answer(self.language, "get_tv_images", [tmdbid, original_language])

    def get_info(self, mtype: Any, tmdbid: Any) -> Any:
        return RECORDER.answer(self.language, "get_info", [getattr(mtype, "value", mtype), tmdbid])


class _FakeDoubanApi:
    def movie_photos(self, doubanid: Any) -> Any:
        return RECORDER.answer(None, "movie_photos", [doubanid])

    def tv_photos(self, doubanid: Any) -> Any:
        return RECORDER.answer(None, "tv_photos", [doubanid])


def _image_fields(info: Any) -> dict[str, Any]:
    return {key: getattr(info, key, None) for key in ("poster_path", "backdrop_path", "logo_path", "logo_language")}


def child_nfo(payload: dict[str, Any]) -> Any:  # noqa: C901
    values = _bootstrap(payload["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from app.domain.scraper import MediaScraperHelper  # noqa: PLC0415
    from app.modules.douban.scraper import DoubanScraper  # noqa: PLC0415
    from app.modules.themoviedb import scraper as tmdb_scraper  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    tmdb_scraper.TmdbApi = _FakeTmdbApi
    scraper_cls = tmdb_scraper.TmdbScraper
    values["TMDB_LOCALE"] = "zh"

    def run(fn: Any) -> dict[str, Any]:
        try:
            return {"nfo": fn()}
        except Exception as err:  # noqa: BLE001
            return _raises(err)

    out: dict[str, Any] = {"tmdb": [], "dispatch": [], "douban": [], "helper": []}
    for case in NFO_CASES:
        scraper = scraper_cls()

        def build(case: dict[str, Any] = case, scraper: Any = scraper) -> Any:
            kind = case["kind"]
            if kind == "tmdb_movie":
                doc = scraper._TmdbScraper__gen_movie_nfo_file(mediainfo=_media_info(case["media"]))
            elif kind == "tmdb_tv":
                doc = scraper._TmdbScraper__gen_tv_nfo_file(mediainfo=_media_info(case["media"]))
            elif kind == "tmdb_season":
                doc = scraper_cls._TmdbScraper__gen_tv_season_nfo_file(
                    seasoninfo=json.loads(json.dumps(case["seasoninfo"])), season=case["season"])
            else:
                doc = scraper_cls._TmdbScraper__gen_tv_episode_nfo_file(
                    tmdbid=case["tmdbid"], episodeinfo=json.loads(json.dumps(case["episodeinfo"])),
                    season=case["season"], episode=case["episode"])
            return doc.toprettyxml(indent="  ", encoding="utf-8").decode("utf-8")

        out["tmdb"].append({**case, **run(build)})
    for case in NFO_DISPATCH_CASES:
        RECORDER.reset(case.get("responses"))
        scraper = scraper_cls()
        meta = SimpleNamespace(begin_episode=case.get("begin_episode"))
        result = run(lambda case=case, scraper=scraper, meta=meta: scraper.get_metadata_nfo(
            meta=meta, mediainfo=_media_info(case["media"]), season=case["season"], episode=case["episode"]))
        out["dispatch"].append({**case, **result, "calls": RECORDER.calls})
    for case in DOUBAN_CASES:
        result = run(lambda case=case: DoubanScraper().get_metadata_nfo(
            mediainfo=_media_info(case["media"]), season=case["season"]))
        out["douban"].append({**case, **result})
    for case in HELPER_CASES:
        result = run(lambda case=case: MediaScraperHelper.get_metadata_nfo(
            _media_info(case["media"]), season=case["season"], episode=case["episode"]))
        out["helper"].append({**case, **result})
    out["constants"] = {"tmdb_locale": "zh", "tmdb_image_domain": settings.TMDB_IMAGE_DOMAIN}
    return out


def child_images(payload: dict[str, Any]) -> Any:
    values = _bootstrap(payload["python_repo"])
    from app.domain.scraper import MediaScraperHelper  # noqa: PLC0415
    from app.modules.douban import DoubanModule  # noqa: PLC0415
    from app.modules.douban.scraper import DoubanScraper  # noqa: PLC0415
    from app.modules.themoviedb import TheMovieDbModule  # noqa: PLC0415
    from app.modules.themoviedb import scraper as tmdb_scraper  # noqa: PLC0415

    tmdb_scraper.TmdbApi = _FakeTmdbApi
    base = {"TMDB_LOCALE": "zh", "TMDB_SCRAP_ORIGINAL_IMAGE": False, "RECOGNIZE_SOURCE": TMDB}

    def apply(overrides: dict[str, Any] | None) -> None:
        values.clear()
        values.update(base)
        values.update(overrides or {})

    def pairs(images: Any) -> Any:
        return None if images is None else [[k, v] for k, v in images.items()]

    out: dict[str, Any] = {"tmdb": [], "season_poster": [], "pick": [], "process": [], "obtain": [], "douban": [],
                           "helper": []}
    for case in TMDB_IMG_CASES:
        apply(case.get("settings"))
        RECORDER.reset(case.get("responses"))
        info = _media_info(case["media"])
        try:
            result: dict[str, Any] = {"images": pairs(tmdb_scraper.TmdbScraper().get_metadata_img(
                mediainfo=info, season=case["season"], episode=case["episode"]))}
        except Exception as err:  # noqa: BLE001
            result = _raises(err)
        out["tmdb"].append({**case, **result, "calls": RECORDER.calls, "media_after": _image_fields(info)})
    apply(None)
    for season, info in ((0, {"poster_path": "/a.jpg"}), (1, {"poster_path": "/b.png"}), (9, {"poster_path": "c"}),
                         (10, {"poster_path": "/d.jpg"}), (123, {"poster_path": "/e.jpg"}), (-1, {"poster_path": "/f"}),
                         (2, {}), (3, {"poster_path": ""})):
        name, url = tmdb_scraper.TmdbScraper.get_season_poster(info, season)
        out["season_poster"].append({"season": season, "info": info, "name": name, "url": url})
    for case in PICK_CASES:
        item = TheMovieDbModule._pick_best_tmdb_image_item(json.loads(json.dumps(case["images"])),
                                                           preferred_locale=case["locale"])
        out["pick"].append({**case, "result": item})
    for case in PROCESS_CASES:
        apply({"TMDB_LOCALE": case["locale"]})
        info = _media_info(case["media"])
        TheMovieDbModule._process_tmdb_images(info, json.loads(json.dumps(case["images"])))
        out["process"].append({**case, "media_after": _image_fields(info)})
    for case in OBTAIN_CASES:
        apply(case.get("settings"))
        RECORDER.reset(case.get("responses"))
        info = _media_info(case["media"])
        if case["module"] == "tmdb":
            module = object.__new__(TheMovieDbModule)
            module.tmdb = _FakeTmdbApi(language="zh")
        else:
            module = object.__new__(DoubanModule)
            module.doubanapi = _FakeDoubanApi()
        returned = module.obtain_images(info)
        out["obtain"].append({**case, "returned_same": returned is info, "calls": RECORDER.calls,
                              "media_after": _image_fields(info)})
    apply(None)
    for case in DOUBAN_IMG_CASES:
        images = DoubanScraper.get_metadata_img(_media_info(case["media"]), season=case["season"],
                                                episode=case["episode"])
        out["douban"].append({**case, "images": pairs(images)})
    for case in HELPER_IMG_CASES:
        images = MediaScraperHelper.get_metadata_img(_media_info(case["media"]), season=case["season"],
                                                     episode=case["episode"])
        out["helper"].append({**case, "images": pairs(images)})
    return out


class _FakeStorage:
    """``StorageChain`` 替身（纯规则用例）：父目录查询与目录列举按用例应答并记录。"""

    def __init__(self, parent: Any = "lookup", items: Any = (), dirs: Any = ()) -> None:
        self.parent = parent
        self.items = items
        self.dirs = list(dirs or [])
        self.calls: list[Any] = []

    def get_parent_item(self, fileitem: Any) -> Any:
        from app.schemas.file import FileItem  # noqa: PLC0415

        self.calls.append(["get_parent_item", fileitem.path])
        if self.parent is None:
            return None
        if self.parent == "lookup":
            return FileItem(storage=fileitem.storage, path=str(Path(fileitem.path).parent), type="dir")
        return FileItem(storage=fileitem.storage, path=self.parent["path"], type="dir")

    def get_file_item(self, storage: str, path: Path) -> Any:
        from app.schemas.file import FileItem  # noqa: PLC0415

        self.calls.append(["get_file_item", storage, str(path)])
        if self.items is not None and path.name in self.items:
            return FileItem(storage=storage, path=str(path), type="file", name=path.name)
        if path.name in self.dirs:
            return FileItem(storage=storage, path=str(path), type="dir", name=path.name)
        return None

    def list_files(self, fileitem: Any, recursion: bool = False) -> Any:
        from app.schemas.file import FileItem  # noqa: PLC0415

        self.calls.append(["list_files", fileitem.path, recursion])
        if self.items is None:
            return None
        children = [FileItem(storage=fileitem.storage, path=f"{fileitem.path}/{name}", type="file", name=name)
                    for name in self.items]
        children += [FileItem(storage=fileitem.storage, path=f"{fileitem.path}/{name}", type="dir", name=name)
                     for name in self.dirs]
        return children


def child_layout(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    values = _bootstrap(payload["python_repo"])
    import dataclasses  # noqa: PLC0415

    from app.chain.scraping import ScrapingChain, ScrapingConfig, ScrapingOption  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.types import ScrapingMetadata, ScrapingPolicy, ScrapingTarget  # noqa: PLC0415
    from app.startup.composition.configuration import build_chain_runtime_config  # noqa: PLC0415

    def chain_for(storage: Any, overrides: dict[str, Any] | None = None, switchs: Any = None) -> Any:
        chain = object.__new__(ScrapingChain)
        chain.storagechain = storage
        config = dataclasses.replace(build_chain_runtime_config(settings), **{
            key.lower(): value for key, value in (overrides or {}).items()})
        chain._runtime_config_provider = lambda: config
        chain.scraping_policies = ScrapingConfig(switchs)
        return chain

    def name_of(member: Any) -> Any:
        return None if member is None else member.name

    out: dict[str, Any] = {}
    out["suffix"] = [{"input": value, "output": ScrapingChain._normalize_image_suffix(value)} for value in SUFFIX_INPUTS]
    out["filename"] = [{"input": value, "output": ScrapingChain._normalize_image_filename(value)}
                       for value in SUFFIX_INPUTS]
    out["metadata_type"] = []
    for image_name in IMAGE_NAMES:
        for target in ScrapingTarget:
            for current in (None, "/tv/S1/Breaking.Bad.S01E01.mkv"):
                if current and target != ScrapingTarget.EPISODE:
                    continue
                item = FileItem(storage="local", path=current, type="file") if current else None
                metadata, is_4k = ScrapingChain._get_image_metadata_type(image_name, target, item)
                out["metadata_type"].append({"image": image_name, "item_type": target.name, "current": current,
                                             "metadata": name_of(metadata), "is_4k": is_4k})
    out["season_filter"] = []
    for image_name in ("poster.jpg", "season01-poster.jpg", "Season02-Banner.png", "season-specials-thumb.jpg",
                       "season00-poster.jpg", "seasonx-poster.jpg", "season1-fanart.jpg"):
        for target in ScrapingTarget:
            for season in (None, 0, 1, 2):
                out["season_filter"].append({"image": image_name, "item_type": target.name, "season": season,
                                             "result": ScrapingChain._matches_image_season(image_name, target, season)})
    out["type_stems"] = []
    for path, metadata in (("/m/poster.jpg", "POSTER"), ("/m/backdrop.jpg", "BACKDROP"), ("/m/fanart.jpg", "BACKDROP"),
                           ("/m/thumb.jpg", "THUMB"), ("/m/landscape.jpg", "LANDSCAPE"), ("/m/logo.png", "LOGO"),
                           ("/m/disc.png", "DISC"), ("/m/Show.S01E01.jpg", "THUMB"), ("/m/season01-poster.jpg", "POSTER"),
                           ("/m/clearart.png", "CLEARART"), ("/m/banner.jpg", "BANNER"), ("/m/Poster.JPG", "POSTER")):
        stems = ScrapingChain._image_type_stems(Path(path), ScrapingMetadata[metadata])
        out["type_stems"].append({"path": path, "metadata": metadata, "stems": sorted(stems)})
    out["targets"] = []
    for case in TARGET_CASES:
        storage = _FakeStorage(parent="lookup" if case["parent"] in ("lookup",) else case["parent"])
        explicit = case["parent"] if isinstance(case["parent"], dict) else None
        chain = chain_for(storage, case["settings"])
        current = FileItem(storage="local", **case["current"])
        parent = FileItem(storage="local", path=explicit["path"], type="dir") if explicit else None
        if explicit:
            storage.parent = None
        targets = chain._get_target_fileitems_and_paths(
            current_fileitem=current, item_type=ScrapingTarget[case["item_type"]],
            metadata_type=ScrapingMetadata[case["metadata"]], filename_hint=case["hint"], parent_fileitem=parent)
        single = chain._get_target_fileitem_and_path(
            current_fileitem=current, item_type=ScrapingTarget[case["item_type"]],
            metadata_type=ScrapingMetadata[case["metadata"]], filename_hint=case["hint"], parent_fileitem=parent)
        out["targets"].append({**case, "targets": [[item.path, str(path)] for item, path in targets],
                               "single": [single[0].path, None if single[1] is None else str(single[1])],
                               "calls": storage.calls})
    out["aliases"] = []
    for case in ALIAS_CASES:
        chain = chain_for(_FakeStorage(), case.get("settings"), case.get("switchs"))
        targets = [(FileItem(storage="local", path=d, type="dir"), None if p is None else Path(p))
                   for d, p in case["targets"]]
        expanded = chain._expand_with_aliases(targets, ScrapingTarget[case["item_type"]])
        out["aliases"].append({**case, "expanded": [[item.path, None if path is None else str(path)]
                                                    for item, path in expanded]})
    out["config"] = []
    for case in CONFIG_CASES:
        try:
            config = ScrapingConfig(case["config"])
            table = {f"{t.name}/{m.name}": config.option(t, m).policy.name for t in ScrapingTarget
                     for m in ScrapingMetadata}
            raw: dict[str, Any] = {}
            for a, b in (("Movie", "NFO"), ("movie", "nfo"), ("电影", "NFO"), ("movienfo", ""), ("", "")):
                try:
                    raw[f"{a}/{b}"] = config.option(a, b).policy.name
                except Exception as err:  # noqa: BLE001
                    raw[f"{a}/{b}"] = _raises(err)
            out["config"].append({**case, "options": table, "raw_lookups": raw})
        except Exception as err:  # noqa: BLE001
            out["config"].append({**case, **_raises(err)})
    out["default_config"] = {key: value.name for key, value in ScrapingConfig.get_default_config().items()}
    out["option_parse"] = []
    for value in ("跳过", "skip", "SKIP", "MissingOnly", "仅缺失", "覆盖", "overwrite", "sometimes", True, False, 1, None):
        try:
            option = ScrapingOption("movie", "nfo", value)
            out["option_parse"].append({"value": value, "policy": option.policy.name})
        except Exception as err:  # noqa: BLE001
            out["option_parse"].append({"value": value, **_raises(err)})
    out["should_scrape"] = []
    for policy, exists, overwrite in SHOULD_SCRAPE:
        option = ScrapingOption("movie", "poster", ScrapingPolicy[policy])
        out["should_scrape"].append({"policy": policy, "exists": exists, "overwrite": overwrite,
                                     "result": ScrapingChain._should_scrape(option, exists, overwrite)})
    out["exists"] = []
    for case in EXISTS_CASES:
        storage = _FakeStorage(items=case["items"], dirs=case.get("dirs"))
        chain = chain_for(storage)
        cache: dict[Any, Any] = {}
        directory = FileItem(storage="local", path=case["dir"], type="dir")
        result = [chain._image_exists_for_type(directory, Path(case["image"]), ScrapingMetadata[case["metadata"]],
                                               cache)]
        if case.get("twice"):
            result.append(chain._image_exists_for_type(directory, Path(case["twice"]), ScrapingMetadata.THUMB, cache))
        out["exists"].append({**case, "result": result, "calls": storage.calls})
    out["constants"] = {
        "image_metadata_map": {k: v.name for k, v in ScrapingChain.IMAGE_METADATA_MAP.items()},
        "image_aliases": ScrapingChain.IMAGE_ALIASES,
        "image_extensions": sorted(ScrapingChain.IMAGE_EXTENSIONS),
        "targets": {t.name: t.value for t in ScrapingTarget},
        "metadata": {m.name: m.value for m in ScrapingMetadata},
        "policies": {p.name: p.value for p in ScrapingPolicy},
        "season_zero_names": list(settings.RENAME_FORMAT_S0_NAMES),
    }
    del values
    return out


def _png_info(content: bytes) -> dict[str, Any]:
    import hashlib  # noqa: PLC0415
    from io import BytesIO  # noqa: PLC0415

    from PIL import Image  # noqa: PLC0415

    with Image.open(BytesIO(content)) as image:
        image.load()
        return {"format": image.format, "mode": image.mode, "size": list(image.size),
                "pixels_sha256": hashlib.sha256(image.tobytes()).hexdigest()}


def _artwork_inputs() -> list[tuple[str, bytes, dict[str, Any]]]:
    from io import BytesIO  # noqa: PLC0415

    from PIL import Image  # noqa: PLC0415

    def encode(image: Any, fmt: str, **kwargs: Any) -> bytes:
        with BytesIO() as output:
            image.save(output, format=fmt, **kwargs)
            return output.getvalue()

    rgb = Image.new("RGB", (8, 6))
    rgb.putdata([((x * 31) % 256, (y * 47) % 256, (x * y * 13) % 256) for y in range(6) for x in range(8)])
    rgba = Image.new("RGBA", (5, 4))
    rgba.putdata([((x * 50) % 256, (y * 60) % 256, 90, (x + y) * 30 % 256) for y in range(4) for x in range(5)])
    png = encode(rgba, "PNG")
    jpeg = encode(rgb, "JPEG", quality=90)
    svg = b'<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>'
    bad_crc = bytearray(png)
    bad_crc[29] ^= 0xFF  # IHDR CRC
    return [
        ("jpeg", jpeg, {}),
        ("jpeg_truncated_scan", jpeg[: len(jpeg) // 2], {}),
        ("jpeg_header_only", jpeg[:4], {}),
        ("png_rgba", png, {}),
        ("png_palette", encode(rgb.convert("P"), "PNG"), {}),
        ("png_grayscale", encode(rgb.convert("L"), "PNG"), {}),
        ("png_truncated", png[: len(png) - 20], {}),
        ("png_bad_crc", bytes(bad_crc), {}),
        ("webp_lossless_rgb", encode(rgb, "WEBP", lossless=True), {}),
        ("webp_lossless_rgba", encode(rgba, "WEBP", lossless=True), {}),
        ("webp_lossy", encode(rgb, "WEBP", quality=80), {"lossy": True}),
        ("gif", encode(rgb, "GIF"), {}),
        ("bmp", encode(rgb, "BMP"), {}),
        ("tiff", encode(rgb, "TIFF"), {}),
        ("svg", svg, {}),
        ("svg_xml_decl_bom", b"\xef\xbb\xbf \n<?xml version=\"1.0\"?>\n" + svg, {}),
        ("svg_comment_first", b"<!-- c -->" + svg, {}),
        ("svg_no_namespace", b"<svg width=\"1\"/>", {}),
        ("svg_wrong_namespace", b'<svg xmlns="http://example.com/svg"/>', {}),
        ("svg_prefixed", b'<s:svg xmlns:s="http://www.w3.org/2000/svg"/>', {}),
        ("svg_doctype", b'<?xml version="1.0"?><!DOCTYPE svg><svg xmlns="http://www.w3.org/2000/svg"/>', {}),
        ("svg_entity_lowercase", b'<svg xmlns="http://www.w3.org/2000/svg"><! entity x "y"></svg>', {}),
        ("svg_not_svg_root", b'<?xml version="1.0"?><html/>', {}),
        ("svg_malformed", b"<svg><g></svg>", {}),
        ("text", b"hello, not an image", {}),
        ("empty", b"", {}),
        ("whitespace", b" \r\n\t", {}),
    ]


def child_artwork(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    import PIL  # noqa: PLC0415

    from app.domain.artwork import normalize_artwork  # noqa: PLC0415

    cases = []
    for name, content, extra in _artwork_inputs():
        entry: dict[str, Any] = {"name": name, "input": base64.b64encode(content).decode("ascii"), **extra}
        try:
            output, suffix = normalize_artwork(content)
            entry["suffix"] = suffix
            entry["same"] = output == content
            if output != content:
                entry["png"] = _png_info(output)
        except Exception as err:  # noqa: BLE001
            entry.update(_raises(err))
        cases.append(entry)
    return {"cases": cases, "pillow": PIL.__version__}


def child_batch(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from types import SimpleNamespace  # noqa: PLC0415

    from app.chain.transfer.scrape import ScrapeBatchMixin  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    def plain(value: Any) -> Any:
        if isinstance(value, FileItem):
            return {"storage": value.storage, "path": value.path, "type": value.type}
        return value

    class Host(ScrapeBatchMixin):
        def __init__(self) -> None:
            self._scrape_batches: dict[Any, Any] = {}
            self.success_notification_aggregator = None
            self.events: list[Any] = []
            self.eventmanager = SimpleNamespace(send_event=lambda etype, data: self.events.append(
                {"event": etype.value, "data": {k: plain(v) for k, v in data.items()}}))

        def _is_media_file(self, fileitem: Any) -> bool:
            return not str(fileitem.path).endswith(".srt")

    cases = []
    for case in BATCH_CASES:
        host = Host()
        tasks = {}
        for key, spec in BATCH_TASKS.items():
            tasks[key] = SimpleNamespace(fileitem=FileItem(storage="local", path=spec["path"], type="file"),
                                         transfer_batch_id=spec["batch"], meta=spec["meta"], mediainfo=spec["media"])
        outputs = []
        for step in case["steps"]:
            before = len(host.events)
            op = step["op"]
            task = tasks.get(step.get("task", ""))
            if task is None and step.get("task"):
                task = SimpleNamespace(fileitem=FileItem(storage="local", path="/dl/unknown.mkv", type="file"),
                                       transfer_batch_id="B1", meta=None, mediainfo=None)
            info = None
            if "info" in step:
                target = step["info"]["target"]
                info = SimpleNamespace(
                    need_scrape=step["info"].get("need_scrape", True),
                    target_diritem=FileItem(storage="local", path=target, type="dir") if target else None,
                    file_list_new=step["info"]["files"])
            if op == "register":
                host._register_scrape_batch_task(task)
            elif op == "record":
                host._record_scrape_target(task, info)
            elif op == "finish":
                host._finish_scrape_batch_task(task)
            elif op == "close":
                host._close_scrape_batch(step["batch"])
            elif op == "send":
                host._send_metadata_scrape_event(task, info)
            outputs.append(host.events[before:])
        cases.append({**case, "events": outputs,
                      "remaining": sorted(str(k) for k in host._scrape_batches)})
    return {"cases": cases, "tasks": BATCH_TASKS}


# ---------------------------------------------------------------------------
# 子进程：刮削链端到端（mock 代理）
# ---------------------------------------------------------------------------

CHAIN_HOSTS = ("image.tmdb.org", "assets.fanart.tv", "webservice.fanart.tv", "img1.doubanio.com",
               "img9.doubanio.com")

CHAIN_INJECTION = r'''
import base64 as _b64
import dataclasses as _dc
import hashlib as _hashlib
from io import BytesIO as _BytesIO
from PIL import Image as _Image
from app.chain import scraping as scraping_module
from app.chain.scraping import ScrapingChain, ScrapingConfig
from app.chain.storage import StorageChain as _StorageChainCls
from app.modules.fanart import FanartModule
from app.modules.filemanager.storages.local import LocalStorage
from app.runtime.events import Event
from app.schemas.file import FileItem
from app.schemas.types import EventType, SystemConfigKey
from app.startup.composition.configuration import build_chain_runtime_config
from app.startup.composition.network import _ScrapingHttpAdapter

scraping_module.configure_scraping_http_port(_ScrapingHttpAdapter())
scraping_module.MediaChain = lambda: make_chain("media")
settings.FS_PROXY_ENABLED = False
ROOT = [None]
SWITCHS = [None]


class _SystemConfig(_CounterStub):
    """系统配置替身：存储列表为空（直接走本地存储），刮削开关取自场景。"""

    def get(self, key=None):
        if key == SystemConfigKey.ScrapingSwitchs:
            return SWITCHS[0]
        return None


configure_system_config(_SystemConfig())


def _send_event_sync(self, event_type, data):
    EVENTS.append({"call": CALL_INDEX[0], "event": event_type.value, "data": plain(data)})
    return None


_EventManager.send_event = _send_event_sync


def EXTRA_MODULES():
    module = FanartModule()
    module.init_module()
    return [module]


class _Storage:
    """StorageChain 替身：本地存储直接访问，查询语义同 FileManagerModule。"""

    def __init__(self):
        self.local = LocalStorage()

    def list_files(self, fileitem, recursion=False):
        if fileitem.storage != "local":
            return None
        result = []

        def walk(item):
            items = self.local.list(item)
            if items:
                if recursion:
                    for child in items:
                        if child.type == "dir":
                            walk(child)
                        else:
                            result.append(child)
                else:
                    result.extend(items)

        walk(fileitem)
        return result

    def get_item(self, fileitem):
        if not fileitem.storage or not fileitem.path:
            return None
        return self.get_file_item(storage=fileitem.storage, path=Path(fileitem.path))

    def get_file_item(self, storage, path):
        if storage != "local":
            return None
        return self.local.get_item_strict(path)

    def get_parent_item(self, fileitem):
        if fileitem.storage != "local":
            return None
        return self.local.get_parent(fileitem)

    def upload_file(self, fileitem, path, new_name=None):
        if fileitem.storage != "local":
            return None
        return self.local.upload(fileitem, path, new_name)

    def link_file(self, fileitem, target_file):
        if fileitem.storage != "local":
            return False
        return bool(self.local.link(fileitem, target_file))

    is_bluray_folder = _StorageChainCls.is_bluray_folder
    contains_bluray_subdirectories = staticmethod(_StorageChainCls.contains_bluray_subdirectories)


def _abs(rel):
    return str(Path(ROOT[0]) / rel) if rel else ROOT[0]


def _rel(text):
    return text.replace(ROOT[0], "<root>") if isinstance(text, str) else text


def _item(spec):
    if spec is None:
        return None
    path = _abs(spec["path"])
    item = LocalStorage().get_item(Path(path))
    if item is None:
        item = FileItem(storage="local", path=path, type=spec.get("type", "file"), name=Path(path).name)
    if spec.get("storage"):
        item = item.model_copy(update={"storage": spec["storage"]})
    return item


def _build_tree(tree):
    for rel, content in tree.items():
        path = Path(ROOT[0]) / rel
        if content is None:
            path.mkdir(parents=True, exist_ok=True)
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode("utf-8") if isinstance(content, str) else _b64.b64decode(content["base64"]))


def _png(content):
    try:
        with _Image.open(_BytesIO(content)) as image:
            if image.format != "PNG":
                return None
            image.load()
            return {"mode": image.mode, "size": list(image.size),
                    "pixels_sha256": _hashlib.sha256(image.tobytes()).hexdigest()}
    except Exception:
        return None


def _tree():
    out = []
    root = Path(ROOT[0])
    for path in sorted(root.rglob("*"), key=lambda p: p.relative_to(root).as_posix()):
        rel = path.relative_to(root).as_posix()
        if path.is_dir():
            out.append({"path": rel, "type": "dir"})
            continue
        content = path.read_bytes()
        entry = {"path": rel, "type": "file", "size": len(content),
                 "sha256": _hashlib.sha256(content).hexdigest()}
        if path.suffix == ".nfo":
            entry["text"] = content.decode("utf-8")
        elif path.suffix == ".png":
            entry["png"] = _png(content)
        out.append(entry)
    return out


def _scraping_chain():
    chain = object.__new__(ScrapingChain)
    chain.eventmanager = EVENT_MANAGER
    chain._module_dispatcher = DISPATCHER
    chain.modulemanager = CATALOG
    chain._runtime_config = None
    chain._runtime_config_provider = lambda: build_chain_runtime_config(settings)
    chain.classification_service = None
    chain.storagechain = _Storage()
    chain.scraping_policies = ScrapingConfig.from_system_config()
    return chain


def _media(spec):
    if spec is None:
        return None
    info = MediaInfo()
    info.from_dict(json.loads(json.dumps(spec)))
    return info


def _meta(spec):
    if spec is None:
        return None
    if "path" in spec:
        return MetaInfoPath(Path(_abs(spec["path"])))
    return MetaInfo(spec["title"])


_orig_run_call = run_call


async def run_call(call):
    target = call["target"]
    if target == "scrape":
        chain = _scraping_chain()
        success, message = chain.scrape_metadata(
            fileitem=_item(call["fileitem"]), meta=_meta(call.get("meta")), mediainfo=_media(call.get("media")),
            init_folder=call.get("init_folder", True), parent=_item(call.get("parent")),
            overwrite=call.get("overwrite", False), recursive=call.get("recursive", True))
        return {"success": success, "message": _rel(message)}
    if target == "event":
        chain = _scraping_chain()
        data = {"fileitem": _item(call["fileitem"]) if call.get("fileitem") else None,
                "file_list": [_abs(rel) for rel in call.get("file_list") or []],
                "meta": _meta(call.get("meta")), "mediainfo": _media(call.get("media")),
                "overwrite": call.get("overwrite", False)}
        chain.scrape_metadata_event(Event(EventType.MetadataScrape, data))
        return None
    return await _orig_run_call(call)


_orig_run_scenario = run_scenario


async def run_scenario(scenario):
    tmp_root = Path(tmp) / "root"
    if tmp_root.exists():
        shutil.rmtree(tmp_root)
    tmp_root.mkdir()
    ROOT[0] = str(tmp_root)
    SWITCHS[0] = scenario.get("switchs")
    _build_tree(scenario.get("tree") or {})
    out = await _orig_run_scenario(scenario)
    for entry in out["module_errors"]:
        entry["message"] = _rel(entry["message"])
    out["final_tree"] = _tree()
    return out


result = asyncio.run(main())
'''


def _load_recognition_exporter() -> Any:
    spec = importlib.util.spec_from_file_location("export_recognition_contract",
                                                  SCRIPTS / "export_recognition_contract.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def _image_materials() -> dict[str, str]:
    """场景用的图片素材：固定像素的 JPEG、PNG、WebP 与 SVG（由 Pillow 生成，base64）。"""
    from io import BytesIO  # noqa: PLC0415

    from PIL import Image  # noqa: PLC0415

    def encode(image: Any, fmt: str, **kwargs: Any) -> str:
        with BytesIO() as output:
            image.save(output, format=fmt, **kwargs)
            return base64.b64encode(output.getvalue()).decode("ascii")

    def pattern(mode: str, size: tuple[int, int], seed: int) -> Any:
        image = Image.new(mode, size)
        width, height = size
        pixels = []
        for y in range(height):
            for x in range(width):
                base = ((x + seed) * 37 % 256, (y + seed) * 53 % 256, (x * y + seed) * 11 % 256)
                pixels.append(base + (((x + y) * 40 + seed) % 256,) if mode == "RGBA" else base)
        image.putdata(pixels)
        return image

    return {
        "jpeg_a": encode(pattern("RGB", (6, 4), 1), "JPEG", quality=85),
        "jpeg_b": encode(pattern("RGB", (4, 6), 2), "JPEG", quality=85),
        "jpeg_c": encode(pattern("RGB", (3, 3), 3), "JPEG", quality=85),
        "png_a": encode(pattern("RGBA", (5, 5), 4), "PNG"),
        "png_b": encode(pattern("RGB", (7, 2), 5), "PNG"),
        "webp_a": encode(pattern("RGBA", (4, 4), 6), "WEBP", lossless=True),
        "svg_a": base64.b64encode(b'<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"/>').decode("ascii"),
        "gif_a": encode(pattern("RGB", (2, 2), 7), "GIF"),
    }


def _img(material: str, content_type: str = "image/jpeg") -> dict[str, Any]:
    return {"status": 200, "image": material, "content_type": content_type}


def _chain_scenarios(rec: Any) -> list[dict[str, Any]]:  # noqa: PLR0915
    tmdb, ok, route = rec.tmdb, rec.ok, rec.route
    tmdb_img = "image.tmdb.org"
    fanart_api = "webservice.fanart.tv"
    fanart_img = "assets.fanart.tv"
    movie_detail = tmdb("/movie/550", ok("tmdb", "movie_550"))
    tv_detail = tmdb("/tv/1396", ok("tmdb", "tv_1396"))
    season_1 = tmdb("/tv/1396/season/1", ok("tmdb", "tv_1396_season_1"))
    movie_images = tmdb("/movie/550/images", ok("tmdb", "movie_550_images"))
    fanart_movie = route(fanart_api, "/v3/movies/550", ok("fanart", "movie_550"))
    fanart_tv = route(fanart_api, "/v3/tv/81189", ok("fanart", "tv_81189"))
    fanart_missing_movie = route(fanart_api, "/v3/movies/550", {"status": 404, "json": {"status": "error",
                                                                                      "error message": "Not found"}})
    fanart_missing_tv = route(fanart_api, "/v3/tv/81189", {"status": 404, "json": {"status": "error",
                                                                                  "error message": "Not found"}})
    movie_poster = route(tmdb_img, "/t/p/original/qkrH7rjYKU4KOwwIl6wF6H3ISvm.jpg", _img("jpeg_a"))
    movie_backdrop = route(tmdb_img, "/t/p/original/c6OLXfKAk5BKeR6broC8pYiCquX.jpg", _img("jpeg_b"))
    fight = {"type": MOVIE, "title": "搏击俱乐部", "original_title": "Fight Club", "year": "1999",
             "release_date": "1999-10-15", "tmdb_id": 550, "imdb_id": "tt0137523", "media_source": TMDB,
             "media_id": "550", "overview": "一个失眠的白领……", "vote_average": 8.4, "runtime": 139,
             "genres": [{"id": 18, "name": "剧情"}],
             "directors": [{"id": 7467, "name": "大卫·芬奇"}],
             "actors": [{"id": 819, "name": "Edward Norton", "character": "The Narrator"}],
             "poster_path": f"{IMG}/qkrH7rjYKU4KOwwIl6wF6H3ISvm.jpg",
             "backdrop_path": f"{IMG}/c6OLXfKAk5BKeR6broC8pYiCquX.jpg", "original_language": "en"}
    bb = {"type": TV, "title": "绝命毒师", "original_title": "Breaking Bad", "year": "2008",
          "release_date": "2008-01-20", "tmdb_id": 1396, "tvdb_id": 81189, "imdb_id": "tt0903747",
          "media_source": TMDB, "media_id": "1396", "overview": "化学老师……", "vote_average": 8.9,
          "genres": [{"id": 18, "name": "剧情"}], "original_language": "en",
          "poster_path": f"{IMG}/ztkUQFLlC19CCMYHW9o1zWhJRNq.jpg",
          "backdrop_path": f"{IMG}/tsRy63Mu5cu8etL1X7ZLyf7UP1M.jpg"}
    bb_poster = route(tmdb_img, "/t/p/original/ztkUQFLlC19CCMYHW9o1zWhJRNq.jpg", _img("jpeg_a"))
    bb_backdrop = route(tmdb_img, "/t/p/original/tsRy63Mu5cu8etL1X7ZLyf7UP1M.jpg", _img("png_a", "image/png"))
    season_poster = route(tmdb_img, "/t/p/original/91EIXdWxmp2mHNRsSuDW3WyDJLj.jpg", _img("jpeg_c"))
    no_fanart = {"FANART_ENABLE": False}
    tree_movie = {"movies/Fight Club (1999)/Fight.Club.1999.1080p.mkv": "video",
                  "movies/Fight Club (1999)/Fight.Club.1999.1080p.zh.srt": "sub"}
    movie_file = {"path": "movies/Fight Club (1999)/Fight.Club.1999.1080p.mkv"}
    movie_dir = {"path": "movies/Fight Club (1999)", "type": "dir"}
    tv_tree = {"tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E01.mkv": "e1",
               "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E02.mkv": "e2",
               "tv/Breaking Bad (2008)/Season 1/notes.txt": "n",
               "tv/Breaking Bad (2008)/Extras": None}
    tv_root = {"path": "tv/Breaking Bad (2008)", "type": "dir"}
    season_dir = {"path": "tv/Breaking Bad (2008)/Season 1", "type": "dir"}
    still_1 = route(tmdb_img, "/t/p/original/ydlY3iPfeOAvu8gVqrxPoMvzNCn.jpg", _img("webp_a", "image/webp"))
    still_2 = route(tmdb_img, "/t/p/original/AbMoecO0ZZio0LcgeLxlzdyGs6X.jpg", _img("jpeg_b"))
    # 季目录下的集文件会按 TMDB ID 重新识别：未指定类型时电影接口也会被查询
    tv_as_movie = tmdb("/movie/1396", rec.TMDB_NOT_FOUND)
    tv_routes = [tv_detail, tv_as_movie, season_1, bb_poster, bb_backdrop, season_poster, still_1, still_2]

    def fanart_assets(*names: str) -> list[dict[str, Any]]:
        return [route(fanart_img, f"/fanart/{name}",
                      _img("png_b", "image/png") if name.endswith(".png") else _img("jpeg_c"))
                for name in names]

    fanart_movie_assets = fanart_assets(
        "fight-club-4fd32550b72bf.png", "fight-club-4f15e30ca6244.png", "fight-club-55e2393686745.jpg",
        "fight-club-51b0f866efec4.jpg", "fight-club-512e9ac9bf96d.png", "fight-club-522a5477c7bd3.jpg",
        "fight-club-51b0f879f12e2.jpg")
    fanart_tv_assets = fanart_assets(
        "breaking-bad-535129f7c6ea7.jpg", "breaking-bad-53544be3341bd.jpg", "breaking-bad-4fc3aba903de3.jpg",
        "breaking-bad-504b8e9218ddb.png", "breaking-bad-503d6f03d4bfe.png", "breaking-bad-4fcb7b24428ba.jpg",
        "breaking-bad-503bef388b233.jpg", "breaking-bad-5427fc5ebded7.jpg", "breaking-bad-5877306de208e.jpg")
    scenarios: list[dict[str, Any]] = [
        {"name": "movie_file_full", "settings": no_fanart, "tree": tree_movie,
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "scrape", "fileitem": movie_file, "media": fight}]},
        {"name": "movie_file_not_init_folder", "settings": no_fanart, "tree": tree_movie, "routes": [],
         "calls": [{"target": "scrape", "fileitem": movie_file, "media": fight, "init_folder": False}]},
        {"name": "movie_dir_recursive_with_fanart", "settings": {"FANART_ENABLE": True}, "tree": tree_movie,
         "routes": [movie_poster, movie_backdrop, fanart_movie, *fanart_movie_assets],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "movie_dir_fanart_4k_off_alias_off",
         "settings": {"FANART_ENABLE": True, "SCRAP_4K_BACKGROUND": False, "SCRAP_IMAGE_ALIAS": False},
         "tree": tree_movie, "routes": [movie_poster, movie_backdrop, fanart_movie, *fanart_movie_assets],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "movie_missing_only_keeps_existing", "settings": no_fanart,
         "tree": {**tree_movie, "movies/Fight Club (1999)/Fight.Club.1999.1080p.nfo": "old",
                  "movies/Fight Club (1999)/Poster.PNG": "old-poster"},
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "movie_overwrite_replaces", "settings": no_fanart,
         "tree": {**tree_movie, "movies/Fight Club (1999)/Fight.Club.1999.1080p.nfo": "old",
                  "movies/Fight Club (1999)/poster.jpg": "old-poster", "movies/Fight Club (1999)/fanart.jpg": "x"},
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight, "overwrite": True}]},
        {"name": "movie_policy_matrix", "settings": no_fanart,
         "switchs": {"movie_nfo": "覆盖", "movie_poster": "跳过", "movie_backdrop": "missingonly",
                     "movie_logo": False},
         "tree": {**tree_movie, "movies/Fight Club (1999)/Fight.Club.1999.1080p.nfo": "old",
                  "movies/Fight Club (1999)/backdrop.jpg": "old"},
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "movie_recognize_by_path", "settings": no_fanart,
         "tree": {"dl/Fight.Club.1999.1080p.BluRay.x264-WiKi.mkv": "v"},
         "routes": [*rec.FIGHT_CLUB, movie_images],
         "calls": [{"target": "scrape", "fileitem": {"path": "dl/Fight.Club.1999.1080p.BluRay.x264-WiKi.mkv"},
                    "init_folder": False}]},
        {"name": "movie_recognize_failed", "settings": no_fanart,
         "tree": {"dl/Unknown.Thing.2099.mkv": "v"},
         "routes": [tmdb("/search/movie", rec.EMPTY_SEARCH), tmdb("/search/tv", rec.EMPTY_SEARCH),
                    tmdb("/search/multi", rec.EMPTY_SEARCH)],
         "calls": [{"target": "scrape", "fileitem": {"path": "dl/Unknown.Thing.2099.mkv"}}]},
        {"name": "invalid_inputs", "settings": no_fanart, "tree": {"dl/readme.txt": "x", "dl/a.mkv": "v"},
         "routes": [],
         "calls": [{"target": "scrape", "fileitem": {"path": "dl/readme.txt"}, "media": fight},
                   {"target": "scrape", "fileitem": {"path": "dl/a.mkv"}, "media": {"type": None, "title": "x"}},
                   {"target": "scrape", "fileitem": {"path": "dl/a.mkv", "storage": "alist"}, "media": fight,
                    "init_folder": False}]},
        {"name": "bluray_dir", "settings": no_fanart,
         "tree": {"movies/Fight Club (1999)/BDMV/index.bdmv": "b", "movies/Fight Club (1999)/CERTIFICATE": None,
                  "movies/Fight Club (1999)/extra.mkv": "x"},
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "image_download_failures", "settings": no_fanart, "tree": tree_movie,
         "routes": [route(tmdb_img, "/t/p/original/qkrH7rjYKU4KOwwIl6wF6H3ISvm.jpg", {"status": 500, "text": "x"}),
                    route(tmdb_img, "/t/p/original/c6OLXfKAk5BKeR6broC8pYiCquX.jpg", _img("gif_a", "image/gif"))],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "svg_and_webp_conversion", "settings": no_fanart, "tree": tree_movie,
         "routes": [route(tmdb_img, "/t/p/original/poster.svg", _img("svg_a", "image/svg+xml")),
                    route(tmdb_img, "/t/p/original/backdrop.webp", _img("webp_a", "image/webp")),
                    route(tmdb_img, "/t/p/original/logo.png", _img("jpeg_b"))],
         "calls": [{"target": "scrape", "fileitem": movie_dir,
                    "media": {**fight, "poster_path": f"{IMG}/poster.svg", "backdrop_path": f"{IMG}/backdrop.webp",
                              "logo_path": f"{IMG}/logo.png"}}]},
        {"name": "same_url_multiple_targets", "settings": no_fanart, "tree": tree_movie,
         "routes": [route(tmdb_img, "/t/p/original/same.jpg", _img("jpeg_a"))],
         "calls": [{"target": "scrape", "fileitem": movie_dir,
                    "media": {**fight, "poster_path": f"{IMG}/same.jpg", "backdrop_path": f"{IMG}/same.jpg"}}]},
        {"name": "tv_root_full", "settings": no_fanart, "tree": tv_tree, "routes": tv_routes,
        "calls": [{"target": "scrape", "fileitem": tv_root, "media": bb}]},
        {"name": "tv_root_with_fanart", "settings": {"FANART_ENABLE": True}, "tree": tv_tree,
         "routes": [*tv_routes, fanart_tv, *fanart_tv_assets],
         "calls": [{"target": "scrape", "fileitem": tv_root, "media": bb}]},
        {"name": "tv_season_root_off", "settings": {"FANART_ENABLE": True, "SCRAP_SEASON_IMAGE_TO_ROOT": False},
         "tree": tv_tree, "routes": [*tv_routes, fanart_tv, *fanart_tv_assets],
         "calls": [{"target": "scrape", "fileitem": season_dir, "media": bb}]},
        {"name": "tv_episode_file", "settings": no_fanart, "tree": tv_tree, "routes": tv_routes,
        "calls": [{"target": "scrape",
                    "fileitem": {"path": "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E01.mkv"},
                    "media": bb, "init_folder": False}]},
        {"name": "tv_episode_without_number", "settings": no_fanart,
         "tree": {"tv/Breaking Bad (2008)/Season 1/Breaking.Bad.Special.mkv": "x"}, "routes": [],
         "calls": [{"target": "scrape",
                    "fileitem": {"path": "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.Special.mkv"},
                    "media": bb}]},
        {"name": "tv_episode_missing_identity", "settings": no_fanart, "tree": tv_tree, "routes": [],
         "calls": [{"target": "scrape",
                    "fileitem": {"path": "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E01.mkv"},
                    "media": {**bb, "media_source": None, "media_id": None, "tmdb_id": None}}]},
        {"name": "tv_specials_dir", "settings": no_fanart,
         "tree": {"tv/Breaking Bad (2008)/Specials/readme.txt": "x"},
         "routes": [tmdb("/tv/1396/season/0", {"status": 200, "json": {"air_date": "2009-02-17", "name": "特别篇",
                                                                       "overview": "", "poster_path": "/sp.jpg",
                                                                       "episodes": []}}),
                    route(tmdb_img, "/t/p/original/sp.jpg", _img("jpeg_b"))],
         "calls": [{"target": "scrape", "fileitem": {"path": "tv/Breaking Bad (2008)/Specials", "type": "dir"},
                    "media": bb, "recursive": False}]},
        {"name": "tv_douban_source", "settings": {"FANART_ENABLE": False, "SCRAP_SOURCE": DOUBAN}, "tree": tv_tree,
         "routes": [tv_detail, route("img1.doubanio.com", "/view/photo/p1.jpg", _img("jpeg_b"))],
        "calls": [{"target": "scrape", "fileitem": season_dir,
                    "media": {**bb, "scrape_source": DOUBAN, "poster_path": "https://img1.doubanio.com/view/photo/p1.jpg",
                              "backdrop_path": None, "actors": [{"name": "A", "avatar": {"normal": "u"}}]},
                    "recursive": False},
                   {"target": "scrape", "fileitem": tv_root,
                    "media": {**bb, "scrape_source": DOUBAN, "poster_path": "https://img1.doubanio.com/view/photo/p1.jpg",
                              "backdrop_path": None}, "recursive": False}]},
        {"name": "tv_episode_group", "settings": no_fanart,
         "tree": {"tv/Attack/Season 2/Attack.on.Titan.S02E01.mkv": "x"},
         "routes": [tmdb("/tv/1429", ok("tmdb", "tv_1429")),
                    tmdb(f"/tv/episode_group/{rec.AOT_GROUP}", ok("tmdb", "episode_group_645589ac")),
                    tmdb("/movie/1429", rec.TMDB_NOT_FOUND)],
        "calls": [{"target": "scrape", "fileitem": {"path": "tv/Attack/Season 2/Attack.on.Titan.S02E01.mkv"},
                    "media": {"type": TV, "title": "进击的巨人", "tmdb_id": 1429, "media_source": TMDB,
                              "media_id": "1429", "episode_group": rec.AOT_GROUP}, "init_folder": False}]},
        {"name": "event_file", "settings": no_fanart, "tree": tree_movie, "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "event", "fileitem": movie_file, "media": fight}]},
        {"name": "event_dir_with_file_list", "settings": no_fanart, "tree": tv_tree, "routes": tv_routes,
        "calls": [{"target": "event", "fileitem": tv_root, "media": bb,
                    "file_list": ["tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E02.mkv",
                                  "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E02.mkv",
                                  "tv/Breaking Bad (2008)/Season 1/missing.mkv"]}]},
        {"name": "event_season_root_adds_series", "settings": no_fanart, "tree": tv_tree, "routes": tv_routes,
        "calls": [{"target": "event", "fileitem": season_dir, "media": bb,
                    "file_list": ["tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E01.mkv"]}]},
        {"name": "event_bluray", "settings": no_fanart,
         "tree": {"movies/Fight Club (1999)/BDMV/index.bdmv": "b"}, "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "event", "fileitem": movie_dir, "media": fight,
                    "file_list": ["movies/Fight Club (1999)/BDMV/index.bdmv"]}]},
        {"name": "event_dir_full_overwrite", "settings": no_fanart,
         "tree": {**tree_movie, "movies/Fight Club (1999)/poster.jpg": "old"},
         "routes": [movie_poster, movie_backdrop],
         "calls": [{"target": "event", "fileitem": movie_dir, "media": fight, "overwrite": True}]},
        {"name": "event_invalid", "settings": no_fanart, "tree": tree_movie, "routes": [],
         "calls": [{"target": "event", "fileitem": None, "media": fight},
                   {"target": "event", "fileitem": {"path": "movies/none.mkv"}, "media": fight}]},
        {"name": "fanart_only_missing_movie", "settings": {"FANART_ENABLE": True}, "tree": tree_movie,
         "routes": [movie_poster, movie_backdrop, fanart_missing_movie],
         "calls": [{"target": "scrape", "fileitem": movie_dir, "media": fight}]},
        {"name": "fanart_tv_missing", "settings": {"FANART_ENABLE": True}, "tree": tv_tree,
         "routes": [*tv_routes, fanart_missing_tv],
         "calls": [{"target": "scrape", "fileitem": tv_root, "media": bb, "recursive": False}]},
    ]
    return scenarios


def _run_chain(python_repo: str) -> Any:
    rec = _load_recognition_exporter()
    scenarios = _chain_scenarios(rec)
    images = _image_materials()
    material = {**rec.MATERIAL,
                "fanart": json.loads(rec.TMDB_MATERIAL_PATH.read_text(encoding="utf-8"))["fanart"]}
    code = rec.CHILD_CODE
    replacements = (
        ('HOSTS = ("api.themoviedb.org", ', "HOSTS = (" + ", ".join(repr(h) for h in CHAIN_HOSTS) + ", \"api.themoviedb.org\", "),
        ('        elif "json" in spec:\n',
         '        elif "image" in spec:\n'
         '            body = __import__("base64").b64decode(IMAGES[spec["image"]])\n'
         '            content_type = spec.get("content_type", "image/jpeg")\n'
         '        elif "json" in spec:\n'),
        ('RECORDED_HEADERS = ("user-agent", "content-type", "accept", "x-moviepilot-user-uid")',
         'RECORDED_HEADERS = ("user-agent", "content-type", "accept", "x-moviepilot-user-uid", "referer")\n'
         'IMAGES = payload["images"]'),
        ("    CATALOG.modules = [tmdb_module, douban_module]\n",
         "    CATALOG.modules = [tmdb_module, douban_module] + EXTRA_MODULES()\n"),
        ("import types\n", "import shutil\nimport types\n"),
        ("result = asyncio.run(main())\n", CHAIN_INJECTION),
    )
    for old, new in replacements:
        assert code.count(old) == 1, old
        code = code.replace(old, new)
    baseline = {**rec.BASELINE, "FANART_API_KEY": rec.FAKE_KEY, "FANART_LANG": "zh,en", "SCRAP_SOURCE": TMDB,
                "SCRAP_SEASON_IMAGE_TO_ROOT": True, "SCRAP_IMAGE_ALIAS": True, "SCRAP_4K_BACKGROUND": True,
                "TMDB_SCRAP_ORIGINAL_IMAGE": False, "FANART_ENABLE": False}
    tmp = tempfile.mkdtemp(prefix="mpscr-")
    payload = {"python_repo": python_repo, "tmp": tmp, "material": material, "scenarios": scenarios,
               "baseline": baseline, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2,
               "fake_uid": rec.FAKE_UID, "load_ts": rec.LOAD_TS, "images": images}
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", "TMPDIR": tmp}
        os.mkdir(tmp + "/config")
        process = subprocess.run([sys.executable, "-I", "-B", "-X", "utf8", "-c", code],
                                 input=json.dumps(payload, ensure_ascii=False), env=env, cwd=tmp, capture_output=True,
                                 text=True, check=False)
        if process.returncode != 0:
            raise SystemExit(f"刮削链子进程失败：\n{process.stderr[-8000:]}\n{process.stdout[-2000:]}")
        recorded = json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)
    cases = [{**item, **record} for item, record in zip(scenarios, recorded["scenarios"], strict=True)]
    used = sorted({resp["material"] for sc in scenarios for entry in sc["routes"] for resp in entry["responses"]
                   if "material" in resp})
    materials = {}
    for key in used:
        group, name = key.split("/", 1)
        materials[key] = material[group][name]
    return {"constants": recorded["constants"], "python": recorded["python"], "baseline_settings": baseline,
            "fake_api_key": rec.FAKE_KEY, "fake_api_key2": rec.FAKE_KEY2, "fake_user_uid": rec.FAKE_UID,
            "load_ts": rec.LOAD_TS, "call_ts": rec.CALL_TS, "materials": materials, "images": images,
            "scenarios": cases}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------

CHILDREN = {"nfo": child_nfo, "images": child_images, "layout": child_layout, "artwork": child_artwork,
            "batch": child_batch}


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpscu-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo}), env=env, cwd=tmp, capture_output=True, text=True,
            check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-6000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, packages: tuple[str, ...], extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in packages},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    nfo = _run_child("nfo", python_repo)
    images = _run_child("images", python_repo)
    layout = _run_child("layout", python_repo)
    artwork = _run_child("artwork", python_repo)
    batch = _run_child("batch", python_repo)
    chain = _run_chain(python_repo)

    counts = {key: len(nfo[key]) for key in ("tmdb", "dispatch", "douban", "helper")}
    _write(output / "nfo.json", {"meta": _meta(python_repo, (), {"counts": counts}), **nfo})
    _write(output / "images.json", {
        "meta": _meta(python_repo, (), {"counts": {key: len(value) for key, value in images.items()}}), **images})
    _write(output / "layout.json", {
        "meta": _meta(python_repo, (), {"counts": {key: len(value) for key, value in layout.items()
                                                   if isinstance(value, list)}}), **layout})
    _write(output / "artwork.json", {
        "meta": _meta(python_repo, ("pillow",), {"count": len(artwork["cases"])}), "cases": artwork["cases"]})
    _write(output / "batch.json", {"meta": _meta(python_repo, (), {"count": len(batch["cases"])}), **batch})
    scenarios = chain["scenarios"]
    chain_meta = _meta(python_repo, ("requests", "httpx2", "pillow", "moviepilot-rust"), {
        "scenarios": len(scenarios), "calls": sum(len(item["calls"]) for item in scenarios),
        "requests": sum(len(item["requests"]) for item in scenarios)})
    chain_meta["python"] = chain.pop("python")
    _write(output / "chain.json", {"meta": chain_meta, **chain})
    print(f"刮削契约：NFO {sum(counts.values())} 例、链场景 {len(scenarios)} 个（{chain_meta['calls']} 次调用、"
          f"{chain_meta['requests']} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
