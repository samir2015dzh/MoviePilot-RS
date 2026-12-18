#!/usr/bin/env python3
"""
从 Python 版导出下载待确认、失败冷却与成功结算契约（工单 #54）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_records_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_records \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres

输出：

- ``repository.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上，用真实的
  ``TransactionalDownloadPendingRepository``、``TransactionalDownloadFailureRepository`` 与
  ``DownloadFailureOper`` 执行操作序列。每个场景先清空 ``downloadpending``、``downloadfailure`` 并写入种子行，
  再依次执行操作，记录每步结果（快照按字段展开），最后记录两张表的行原文（全部列按 ``::text`` 读出）。
- ``rules.json``：规则样例。待确认的目标键、唯一键、季集对应关系、阻塞判断与扫描暂停目标（真实
  ``app/chain/download/pending.py`` 与 ``app/application/download/pending.py``）；失败与已有任务指纹、冷却时长、
  已有任务拒绝原因、资源键、限流冷却（真实 ``DownloadFailureOwner`` 与 ``app/domain/torrent.py``）；
  ``_record_download_failure``、``_record_duplicate_download_backoff`` 与 ``_record_unconfirmed_download`` 写给
  仓储的值（仓储换成记录调用的替身）；待确认记录还原出的媒体、元数据与种子。媒体、元数据、种子与上下文用只带
  规则所读属性的替身对象表示（字段见每例 ``input``），``episode_selection_for_context`` 换成返回样例给定的值，
  ``download_hashes`` 换成返回样例给定的哈希。
- ``outbox.json``：真实 ``TransactionalChainDurableEventWriter.download_added`` 在一次性库上的成功结算：
  ``uuid4`` 固定，``publish`` 为按样例返回、返回 ``False`` 或抛错的替身；记录提交后的完成结果或异常，以及
  ``downloadhistory``、``downloadfiles``、``outboxmessage`` 的全部行。

时钟固定为 ``FIXED_NOW``（时区 Asia/Shanghai）。每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留
必需项），一次性库名随机、用完即删。
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit, urlunsplit

GENERATOR = "scripts/export_download_records_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent
FIXED_NOW = "2026-12-10T08:00:00+00:00"
OCCURRENCE = "0123456789abcdef0123456789abcdef"
TABLES = ("downloadpending", "downloadfailure")

MOVIE = "电影"
TV = "电视剧"
TMDB = "themoviedb"


# ---------------------------------------------------------------------------
# 样例构造
# ---------------------------------------------------------------------------
def media(kind: str | None = TV, title: str | None = "示例剧", year: str | None = "2024", *,
          source: str | None = TMDB, media_id: str | None = "100", season: int | None = None,
          **extra: Any) -> dict[str, Any]:
    return {"type": kind, "title": title, "year": year, "media_source": source, "media_id": media_id,
            "season": season, "category": extra.get("category"), "episode_group": extra.get("episode_group"),
            "backdrop_path": extra.get("backdrop_path"), "poster_path": extra.get("poster_path")}


def meta(org: str | None = "Show.S01E01.1080p", season: str = "S01", episode: str = "E01",
         seasons: list[int] | None = None, episodes: list[int] | None = None) -> dict[str, Any]:
    return {"org_string": org, "season": season, "episode": episode,
            "season_list": [1] if seasons is None else seasons, "episode_list": [1] if episodes is None else episodes}


def torrent(**cols: Any) -> dict[str, Any]:
    base = {"site": 3, "site_name": "站点甲", "site_downloader": None, "title": "Show.S01E01.1080p",
            "description": "第一集", "size": 1073741824.0, "pri_order": 2,
            "page_url": "https://pt.example.org/details.php?id=42&hit=1", "enclosure": None}
    return {**base, **cols}


def context(m: Any = None, mt: Any = None, t: Any = None, **extra: Any) -> dict[str, Any]:
    return {"media": media() if m is None else m, "meta": meta() if mt is None else mt,
            "torrent": torrent() if t is None else t, **extra}


def snapshot(key: str, target: str, **cols: Any) -> dict[str, Any]:
    base = {"pending_key": key, "target_key": target, "submitted_at": "2026-12-10 15:00:00",
            "expires_at": "2026-12-10 17:00:00", "media_type": TV, "title": "示例剧", "year": "2024",
            "media_source": TMDB, "media_id": "100", "season": None, "episodes": None, "downloader": "qb",
            "hashes": [], "torrent_name": "Show", "source": None, "subscription_id": None, "payload": None,
            "last_checked_at": None}
    return {**base, **cols}


TV_KEY = "电视剧:tmdb:100"
MOVIE_KEY = "电影:tmdb:200"
SUB = 'Subscribe|{"id": 7, "name": "示例剧"}'

PENDING_RECORDS = [
    snapshot("p1", TV_KEY, season=1, episodes=[1, 2]),
    snapshot("p2", TV_KEY, season=2),
    snapshot("p3", TV_KEY, payload={"seasons": [3, 4, True]}),
    snapshot("p4", TV_KEY, payload={"seasons": "bad"}, episodes=[9]),
    snapshot("p5", MOVIE_KEY, media_type=MOVIE),
    snapshot("p6", "电视剧:tmdb:300", season=1, episodes=[]),
]


def rules_cases() -> list[dict[str, Any]]:  # noqa: PLR0915
    cases: list[dict[str, Any]] = []

    def add(fn: str, **inputs: Any) -> None:
        cases.append({"fn": fn, "input": inputs})

    for source in (None, "", "Subscribe|", SUB, 'Subscribe|{"id": "8"}', 'Subscribe|{"id": true}',
                   'Subscribe|{"id": 8.9}', 'Subscribe|{"id": "x"}', 'Subscribe|[1]', 'Subscribe|{"id": null}',
                   'Subscribe|{bad', "RSS|1", 'Subscribe|{"id": " 12 "}', 'Subscribe|{"id": 1e3}'):
        add("parse_subscription_id", source=source)
    for m in (None, media(), media(MOVIE, source="tmdb", media_id=" 200 "), media(source=None),
              media(source="douban", media_id="0"), media(title="  标题  ", year=None, source=None),
              media(title="", source=None), media(kind=None), media(source="Bad Source", media_id="5"),
              media(source="bangumi", media_id="77", year="1999")):
        add("pending_target_key", media=m)
    for target, season, episodes, hashes, resource in (
            (TV_KEY, 1, [3, 1, 2], ["b" * 40, "a" * 40], "pt.example.org:id=42"),
            (TV_KEY, None, None, [], "title=示例|size=1"),
            (MOVIE_KEY, None, [], ["c" * 64], ""),
            ("电视剧:示例:2024", 0, [5], [], "中文资源")):
        add("pending_key", target_key=target, season=season, episodes=episodes, hashes=hashes, resource=resource)
    for raw in (None, [], {"season": 1}, {"season": True}, {"season": "1"},
                {"season": 2, "source_season": 1, "episode_map": [[1, 13], [2, 14]]},
                {"season": 0, "source_season": "x", "episode_map": [[1, 2, 3], [True, 1], [4, 5], "bad"]},
                {"season": 3, "source_season": False, "episode_map": "bad"}):
        add("selection", raw=raw)
    for target, season in ((TV_KEY, 1), (TV_KEY, 2), (TV_KEY, 3), (TV_KEY, 5), ("", 1), ("电视剧:tmdb:300", 1),
                           ("other", 1)):
        add("pending_scope", records=PENDING_RECORDS, target_key=target, season=season)
    for target, seasons in ((MOVIE_KEY, []), (TV_KEY, [5, 6]), (TV_KEY, [2]), ("", [1]), ("other", [1])):
        add("pending_blocks", records=PENDING_RECORDS, target_key=target, seasons=seasons)
    missing = [[1, {"episodes": [], "total_episode": 4, "start_episode": None}],
               [2, {"episodes": [7, 8], "total_episode": 10, "start_episode": 7}],
               [3, {"episodes": [], "total_episode": 0, "start_episode": None}],
               [5, {"episodes": [], "total_episode": 3, "start_episode": 2}],
               [6, {"episodes": [], "total_episode": 2, "start_episode": None}]]
    records_scan = [*PENDING_RECORDS, snapshot("p7", TV_KEY, season=6, episodes=[2])]
    for target, kind, seasons in ((MOVIE_KEY, MOVIE, []), ("other", MOVIE, []), (TV_KEY, TV, missing),
                                  (TV_KEY, TV, []), (TV_KEY, None, missing), ("", TV, missing)):
        add("pending_scan", records=records_scan, target_key=target, media_type=kind, missing=seasons)
    for message in (None, "", "站点当天下载已达上限", "每日下载次数限制", "Daily download limit reached",
                    "请在 30 秒后重试", "请在３０秒后再试", "下载太频繁，请 2 分钟后再试", "rate limit, retry after 120s",
                    "1 小时后重试", "too many requests", "429 Too Many Requests", "限流", "种子下载失败 404",
                    "请求过于频繁，请稍后再试", "Retry-After: 45", "今天下载次数已满", "wait 0 seconds"):
        add("rate_limit_cooldown", message=message)
    for t in (None, torrent(), torrent(page_url=None, enclosure="[Cookie]https://x.org/dl.php?torrentid=9&k=1"),
              torrent(page_url="https://x.org/t/55?hash=&tid=", enclosure=None),
              torrent(page_url="https://x.org/t/55/", enclosure=None),
              torrent(page_url="https://[::1/x?id=1", enclosure="https://y.org/d?id=2"),
              torrent(page_url="magnet:?xt=urn:btih:abc", enclosure=None),
              torrent(page_url=None, enclosure=None, title="标题", size=0),
              torrent(page_url=None, enclosure=None, title=None, size=12.5),
              torrent(page_url="//cdn.example/x;p?q=1", enclosure=None),
              torrent(page_url="https://x.org/a?id=%E4%B8%AD+%20", enclosure=None),
              torrent(page_url="https://x.org/a?ID=1&torrent_id=3&id=", enclosure=None)):
        add("resource_key", torrent=t)
    for message in (None, "已有任务已暂停", "已有任务已暂停：qb", "已有任务处于错误状态：x", "已有任务中未找到目标集数",
                    "已有任务的文件列表暂时无法读取", "已有任务的目标文件已被取消选择", "已有任务的状态暂时无法读取",
                    "已有任务的修改未能确认", "  已有任务已暂停", "无法读取种子文件"):
        add("rejection", message=message)
    for message, probe in ((None, False), ("无法读取种子文件", False), ("换票失败：404", False),
                           ("临时下载地址失效：not found", False), ("种子数据有误", True), ("种子数据有误", False),
                           ("已有任务已暂停", False), ("已有任务的文件列表暂时无法读取", False), ("NOT FOUND", False),
                           ("站点当天下载已达上限", False), ("网络超时", False), ("专辑资源", False)):
        add("failure_ttl", message=message, episode_probe=probe)
    contexts = {
        "tv": context(),
        "movie": context(media(MOVIE, "电影甲", "2020", media_id="200"), meta("Movie.2020", "", "", [], []),
                         torrent(site=None, site_name="站点乙")),
        "no_identity": context(media(source=None, media_id=None)),
        "no_meta": context(mt=None) | {"meta": None},
        "no_torrent": context() | {"torrent": None},
        "no_type": context(media(kind=None)),
        "episode_list": context(mt=meta(episode="", episodes=[3, 1, 2])),
        "media_season": context(media(season=2), meta(season="", episode="")) ,
        "zero_site": context(t=torrent(site=0, site_name=None, page_url=None, title="T", size=0)),
    }
    for name, ctx in contexts.items():
        for backoff in (False, True):
            add("failure_fingerprint", name=name, context=ctx, resource_backoff=backoff, source=SUB,
                downloader_scope="qb")
    add("failure_fingerprint", name="rss", context=contexts["tv"], resource_backoff=True, source="RSS",
        downloader_scope="")
    selection = {"season": 2, "source_season": 1, "episode_map": [[1, 13]]}
    for name in ("tv", "movie", "no_meta", "no_torrent", "zero_site"):
        for target, episodes, sel in ((False, None, None), (True, None, None), (True, [3, 1], None),
                                      (True, [3, 1], selection)):
            add("existing_fingerprint", name=name, context=contexts[name], downloader_scope="qb", episodes=episodes,
                target_specific=target, selection=sel)
    for name, error, extra in (
            ("tv", "种子下载失败", {}),
            ("tv", "已有任务已暂停", {"downloader": "qb"}),
            ("tv", "已有任务中未找到目标集数", {"episodes": [4, 2], "selection": selection}),
            ("movie", "站点当天下载已达上限", {"source": "x" * 1200, "downloader": "tr"}),
            ("episode_list", None, {"ttl_seconds": 60, "downloader_scope": "scope"}),
            ("no_identity", "网络超时", {"episodes": [1, 2, 3, 5]}),
            ("no_torrent", "错误", {}),
            ("zero_site", "x" * 1500, {"resource_backoff": True, "source": SUB}),
            ("tv", "已有任务已暂停", {"resource_backoff": True, "source": SUB, "downloader": "qb"})):
        add("record_failure", name=name, context=contexts[name], error_msg=error,
            downloader=extra.get("downloader"), source=extra.get("source"), episodes=extra.get("episodes"),
            ttl_seconds=extra.get("ttl_seconds"), resource_backoff=extra.get("resource_backoff", False),
            downloader_scope=extra.get("downloader_scope"), selection=extra.get("selection"))
    for name, source, episodes in (("tv", SUB, [2, 1]), ("tv", "RSS", None), ("movie", SUB, None),
                                   ("no_torrent", SUB, None)):
        add("duplicate_backoff", name=name, context=contexts[name], downloader="qb", source=source,
            episodes=episodes, downloader_scope="scope")
    prepared = {"download_dir": "/downloads/tv", "folder_name": "Show", "download_episodes": "E01-E02",
                "file_list": ["Show/a.MKV", "Show/b.nfo", "Show/c", "Show/.mkv", "Show/d.", "e.mp4"],
                "site_downloader": "site-dl"}
    for name, ctx, extra in (
            ("tv", contexts["tv"], {"episodes": [2, 1], "selection": selection, "source": SUB}),
            ("tv_whole", context(mt=meta(seasons=[1, 2], episodes=[])), {"media_extensions": []}),
            ("tv_meta_episodes", context(mt=meta(episodes=[5, 4])), {"actual_downloader": "real"}),
            ("tv_media_season", context(media(season=3), meta(seasons=[], episodes=[])), {"downloader": "dl"}),
            ("movie", contexts["movie"], {"channel": "Telegram", "userid": 42, "username": "u",
                                          "custom_words": "a => b", "user_specified": True}),
            ("no_target", context(media(kind=None)), {}),
            ("rich", context(media(category="动漫", episode_group="g1", backdrop_path="/b.jpg",
                                   poster_path="/p.jpg"), meta(seasons=[1], episodes=[1]),
                             subscription_download={"id": 1}, origin_media={"title": "原"},
                             confirmed_full_coverage=True, selected_episodes=[1, 2]),
             {"episodes": [1], "source": 'Subscribe|{"id": "9"}', "hashes": ["F" * 40, "a" * 40]})):
        add("unconfirmed", name=name, context=ctx, prepared=prepared, episodes=extra.get("episodes"),
            selection=extra.get("selection"), channel=extra.get("channel"), source=extra.get("source"),
            downloader=extra.get("downloader"), userid=extra.get("userid"), username=extra.get("username"),
            custom_words=extra.get("custom_words"), actual_downloader=extra.get("actual_downloader"),
            user_specified=extra.get("user_specified", False),
            media_extensions=extra.get("media_extensions", [".mkv", ".mp4"]),
            hashes=extra.get("hashes", ["a" * 40]))
    for record in (
            snapshot("r1", TV_KEY, season=2, episodes=[3, 4], torrent_name="Show.S02E03-E04.1080p",
                     payload={"media": {"type": TV, "title": "示例剧", "year": 2024, "media_source": "tmdb",
                                        "media_id": 100, "category": "国产剧", "episode_group": "g",
                                        "poster_path": "/p.jpg", "backdrop_path": ""},
                              "meta": {"org_string": "Show.S02E03-E04.1080p", "season_list": [2],
                                       "episode_list": [3, 4]},
                              "torrent": {"site": 3, "site_name": "站点甲", "title": "Show", "description": "d",
                                          "size": 0, "pri_order": None}}),
            snapshot("r2", MOVIE_KEY, media_type=MOVIE, title="电影甲", year=None, torrent_name="Movie.2020.1080p",
                     payload={"media": "bad", "meta": {"season_list": "bad", "episode_list": [True, 2]}}),
            snapshot("r3", TV_KEY, season=4, episodes=[6], torrent_name=None, title="示例剧",
                     payload={"media": {"type": "坏类型"}, "meta": {"season_list": [1, 3, 2]}}),
            snapshot("r4", TV_KEY, season=5, episodes=None, torrent_name="Show.S01.Complete", payload=None,
                     media_source=None, media_id=None)):
        add("restore", record=record)
    return cases


def op(name: str, **args: Any) -> dict[str, Any]:
    return {"op": name, **args}


def pending_write(key: str, target: str = TV_KEY, **cols: Any) -> dict[str, Any]:
    base = {"pending_key": key, "target_key": target, "submitted_at": "2026-12-10 16:00:00",
            "expires_at": "2026-12-10 18:00:00", "media_type": TV, "title": "示例剧", "year": "2024",
            "media_source": TMDB, "media_id": "100", "season": 1, "episodes": [1, 2], "downloader": "qb",
            "hashes": ["a" * 40], "torrent_name": "Show", "source": SUB, "subscription_id": 7,
            "payload": {"媒体": "示例", "n": 1, "list": [1, "二"]}, "last_checked_at": None}
    return {**base, **cols}


def failure_write(fingerprint: str, **cols: Any) -> dict[str, Any]:
    base = {"fingerprint": fingerprint, "failed_at": "2026-12-10 16:00:00", "next_retry_at": "2026-12-10 17:00:00",
            "media_type": TV, "title": "示例剧", "year": "2024", "media_source": TMDB, "media_id": "100",
            "seasons": "S01", "episodes": "E01", "site": 3, "site_name": "站点甲", "torrent_id": "pt:id=1",
            "torrent_name": "Show", "torrent_size": 1.5, "downloader": "qb", "source": SUB,
            "error_message": "种子下载失败"}
    return {**base, **cols}


def fseed(row_id: int, fingerprint: str, next_retry_at: str | None, **cols: Any) -> dict[str, Any]:
    return {"id": row_id, "fingerprint": fingerprint, "type": TV, "title": "旧", "retry_count": 2,
            "first_failed_at": "2026-12-01 10:00:00", "last_failed_at": "2026-12-09 10:00:00",
            "next_retry_at": next_retry_at, "error_message": "旧原因", **cols}


def pseed(row_id: int, key: str, target: str, **cols: Any) -> dict[str, Any]:
    return {"id": row_id, "pending_key": key, "target_key": target, "submitted_at": "2026-12-09 10:00:00",
            "expires_at": "2026-12-09 12:00:00", "type": TV, "hashes": ["b" * 40], **cols}


REPOSITORY_SCENARIOS: list[dict[str, Any]] = [
    {"name": "待确认写入、查询与删除", "seed": {"downloadpending": [
        pseed(1, "k1", TV_KEY, season=1, episodes=[1], subscription_id=7, media_source=TMDB, media_id="100",
              payload={"seasons": [1]}),
        pseed(2, "k2", MOVIE_KEY, type=MOVIE, episodes=["x", 2, True], hashes=["ABC", "", None, 5]),
        pseed(3, "k3", TV_KEY, payload=[1, 2], episodes={"a": 1}, hashes={"h": "bad"}, media_source="tmdb", media_id="5")]},
     "steps": [
         op("list_all"),
         op("list_by_target_keys", target_keys=[TV_KEY, "", TV_KEY, "none"]),
         op("list_by_target_keys", target_keys=["", ""]),
         op("list_by_subscription_id", subscription_id=7),
         op("list_by_subscription_id", subscription_id=8),
         op("get_by_key", pending_key="k2"),
         op("get_by_key", pending_key=""),
         op("get_by_key", pending_key="missing"),
         op("upsert", record=pending_write("k4")),
         op("upsert", record=pending_write("k1", season=None, episodes=None, hashes=[], payload=None,
                                           subscription_id=None, source=None, media_source=None, media_id=None,
                                           last_checked_at="2026-12-10 15:30:00")),
         op("upsert", record=pending_write("k5", media_source="douban", media_id="d1", payload={"seasons": [2, 3]})),
         op("touch_checked", pending_key="k4", checked_at="2026-12-10 16:05:00"),
         op("touch_checked", pending_key="missing", checked_at="2026-12-10 16:05:00"),
         op("get_by_key", pending_key="k4"),
         op("delete_by_key", pending_key="k2"),
         op("delete_by_key", pending_key=""),
         op("delete_by_key", pending_key="missing"),
         op("delete_by_target_key", target_key=TV_KEY),
         op("delete_by_target_key", target_key=""),
         op("list_all"),
     ]},
    {"name": "失败冷却记录、查询与清理", "seed": {"downloadfailure": [
        fseed(1, "f1", "2026-12-10 17:00:00"),
        fseed(2, "f2", "2026-12-10 15:00:00", retry_count=None),
        fseed(3, "f3", None),
        fseed(4, "f4", "2026-12-01 00:00:00"),
        fseed(5, "f5", "2026-12-02 00:00:00")]},
     "steps": [
         op("get_active", fingerprints=["f1", "f2", "f3", "", "f1", "none"], now_time="2026-12-10 16:00:00"),
         op("get_active", fingerprints=[], now_time="2026-12-10 16:00:00"),
         op("record_failure", failure=failure_write("f1")),
         op("record_failure", failure=failure_write("f2", media_source=None, media_id=None, site=None,
                                                    torrent_size=None, error_message="")),
         op("record_failure", failure=failure_write("new", media_source="tmdb", media_id="7")),
         op("record_failure", failure=failure_write("new", failed_at="2026-12-10 16:30:00",
                                                    next_retry_at="2026-12-11 16:30:00", title="新标题")),
         op("get_active", fingerprints=["f1", "f2", "new"], now_time="2026-12-10 16:00:00"),
         op("delete_by_fingerprints", fingerprints=["f3", "", "f3", "none"]),
         op("delete_by_fingerprints", fingerprints=[]),
         op("delete_expired", before_time="2026-12-05 00:00:00", limit=1),
         op("delete_expired", before_time="2026-12-05 00:00:00", limit=500),
         op("delete_expired", before_time="2026-12-05 00:00:00", limit=500),
     ]},
]


def outbox_history(**cols: Any) -> dict[str, Any]:
    base = {"path": "/downloads/tv/Show", "type": TV, "title": "示例剧", "year": "2024", "media_source": TMDB,
            "media_id": "100", "seasons": "S01", "episodes": "E01-E02", "image": None, "poster": None,
            "downloader": "qb", "download_hash": "a" * 40, "torrent_name": "Show.S01E01", "torrent_description": "d",
            "torrent_site": "站点甲", "userid": None, "username": "admin", "channel": None,
            "date": "2026-12-10 16:00:00", "note": {"source": "订阅"}, "media_category_id": None,
            "media_category": None, "classification_rule_id": None, "classification_policy_revision": None,
            "classification_source": None, "episode_group": None, "custom_words": None}
    return {**base, **cols}


EVENT = {"hash": "a" * 40, "context": {"media_info": {"title": "示例剧"}, "torrent_info": {"title": "Show"}},
         "username": "admin", "downloader": "qb", "episodes": [1, 2], "source": SUB, "task_action": "add"}
NOTIFICATION = {"title": "示例剧 S01 E01-E02 开始下载", "text": "站点：站点甲", "userid": None}
PROCESSING = {"hash": "a" * 40, "downloader": "qb", "episodes": [1, 2]}
FILES = [{"downloader": "qb", "download_hash": "a" * 40, "fullpath": "/downloads/tv/Show/a.mkv",
          "savepath": "/downloads/tv", "filepath": "Show/a.mkv", "torrentname": "Show", "state": 1},
         {"downloader": "qb", "download_hash": "a" * 40, "fullpath": "/downloads/tv/Show/b.mkv",
          "savepath": "/downloads/tv", "filepath": "Show/b.mkv", "torrentname": "Show", "state": 0}]

OUTBOX_SCENARIOS: list[dict[str, Any]] = [
    {"name": "通知、文件与立即投递", "history": outbox_history(), "files": FILES, "event": EVENT,
     "notification": NOTIFICATION, "processing": PROCESSING, "publish": "ok"},
    {"name": "无通知无文件", "history": outbox_history(media_source=None, media_id=None, note=None), "files": [],
     "event": {**EVENT, "episodes": [], "hash": None, "username": None}, "notification": None,
     "processing": PROCESSING, "publish": "ok"},
    {"name": "插件事件未确认", "history": outbox_history(), "files": FILES[:1], "event": EVENT,
     "notification": NOTIFICATION, "processing": PROCESSING, "publish": "false"},
    {"name": "插件事件抛错", "history": outbox_history(), "files": [], "event": EVENT, "notification": None,
     "processing": {"中文": "值"}, "publish": "raise"},
    {"name": "意图键冲突整体回滚", "history": outbox_history(), "files": FILES, "event": EVENT,
     "notification": NOTIFICATION, "processing": PROCESSING, "publish": "ok", "seed_outbox": True},
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> None:
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()


def _fixed_clock() -> Any:
    import datetime as dt  # noqa: PLC0415
    import time as real_time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(FIXED_NOW)
    stamp = fixed.timestamp()

    def localtime(seconds: float | None = None) -> Any:
        return real_time.localtime(stamp if seconds is None else seconds)

    fake_time = SimpleNamespace(time=lambda: stamp, localtime=localtime, strftime=real_time.strftime,
                                struct_time=real_time.struct_time, mktime=real_time.mktime)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return fixed.astimezone(tz) if tz is not None else fixed.astimezone().replace(tzinfo=None)

    from app.application import outbox as outbox_module  # noqa: PLC0415
    from app.chain.download import failure as failure_module  # noqa: PLC0415
    from app.chain.download import pending as pending_module  # noqa: PLC0415
    from app.db.models import downloadhistory as download_model  # noqa: PLC0415

    for module in (failure_module, pending_module, download_model):
        module.time = fake_time  # type: ignore[attr-defined]
    outbox_module.datetime = FixedDatetime  # type: ignore[attr-defined]
    return fixed


def _session_factory() -> Any:
    from app.db.session import get_session_factory  # noqa: PLC0415

    return get_session_factory()


def _sql(factory: Any, statement: str, **params: Any) -> Any:
    from sqlalchemy import text  # noqa: PLC0415

    with factory() as session:
        result = session.execute(text(statement), params)
        rows = result.fetchall() if result.returns_rows else None
        session.commit()
        return rows


def _columns(factory: Any, table: str) -> list[tuple[str, str]]:
    rows = _sql(factory, "SELECT column_name, data_type FROM information_schema.columns "
                         "WHERE table_schema = 'public' AND table_name = :t ORDER BY column_name", t=table)
    return [(row[0], row[1]) for row in rows]


def _seed_text(value: Any) -> str | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (dict, list)):
        return json.dumps(value)
    return str(value)


def _reset(factory: Any, tables: tuple[str, ...], seed: dict[str, list[dict[str, Any]]]) -> None:
    for table in tables:
        _sql(factory, f"DELETE FROM {table}")
        _sql(factory, f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), 1, false)")
    for table in tables:
        rows = seed.get(table, [])
        if not rows:
            continue
        types = dict(_columns(factory, table))
        for row in rows:
            names = list(row)
            values = ", ".join(f"CAST(:p{i} AS {types[name]})" for i, name in enumerate(names))
            params = {f"p{i}": _seed_text(row[name]) for i, name in enumerate(names)}
            _sql(factory, f"INSERT INTO {table} ({', '.join(names)}) VALUES ({values})", **params)
        _sql(factory, f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))")


def _snapshot(factory: Any, tables: tuple[str, ...]) -> dict[str, list[dict[str, Any]]]:
    out: dict[str, list[dict[str, Any]]] = {}
    for table in tables:
        names = [name for name, _ in _columns(factory, table)]
        select = ", ".join(f'"{name}"::text' for name in names)
        rows = _sql(factory, f"SELECT {select} FROM {table} ORDER BY id")
        out[table] = [dict(zip(names, row, strict=True)) for row in rows]
    return out


def _plain(value: Any) -> Any:
    """快照里的枚举、只读映射与元组转为 JSON 原生值。"""
    from collections.abc import Mapping  # noqa: PLC0415
    from enum import Enum  # noqa: PLC0415

    if isinstance(value, Enum):
        return value.value
    if isinstance(value, Mapping):
        return {str(key): _plain(item) for key, item in value.items()}
    if isinstance(value, (list, tuple, frozenset, set)):
        return [_plain(item) for item in value]
    return value


def _dataclass_dict(value: Any) -> Any:
    from dataclasses import fields  # noqa: PLC0415

    if value is None:
        return None
    return {field.name: _plain(getattr(value, field.name)) for field in fields(value)}


# ---------------------------------------------------------------------------
# 仓储子进程
# ---------------------------------------------------------------------------
def child_repository(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    _fixed_clock()
    from app.application.download.failures import DownloadFailureWrite  # noqa: PLC0415
    from app.application.download.pending import DownloadPendingWrite  # noqa: PLC0415
    from app.db.adapters.download import (  # noqa: PLC0415
        TransactionalDownloadFailureRepository,
        TransactionalDownloadPendingRepository,
    )
    from app.db.oper.downloadfailure import DownloadFailureOper  # noqa: PLC0415
    from app.schemas.media import normalize_media_source  # noqa: PLC0415

    factory = _session_factory()
    pending = TransactionalDownloadPendingRepository(factory)
    failures = TransactionalDownloadFailureRepository(factory)

    def pending_write(raw: dict[str, Any]) -> Any:
        cols = dict(raw)
        cols["media_source"] = normalize_media_source(cols["media_source"])
        cols["episodes"] = tuple(cols["episodes"]) if cols["episodes"] is not None else None
        cols["hashes"] = tuple(cols["hashes"])
        return DownloadPendingWrite(**cols)

    def failure_write(raw: dict[str, Any]) -> Any:
        cols = dict(raw)
        cols["media_source"] = normalize_media_source(cols["media_source"])
        return DownloadFailureWrite(**cols)

    def oper(callback: Any) -> Any:
        with factory() as session:
            result = callback(DownloadFailureOper(db=session))
            session.commit()
            return result

    def run(step: dict[str, Any]) -> Any:  # noqa: PLR0911
        name = step["op"]
        if name == "list_all":
            return [_dataclass_dict(item) for item in pending.list_all()]
        if name == "list_by_target_keys":
            return [_dataclass_dict(item) for item in pending.list_by_target_keys(step["target_keys"])]
        if name == "list_by_subscription_id":
            return [_dataclass_dict(item) for item in pending.list_by_subscription_id(step["subscription_id"])]
        if name == "get_by_key":
            return _dataclass_dict(pending.get_by_key(step["pending_key"]))
        if name == "upsert":
            return pending.upsert(pending_write(step["record"]))
        if name == "touch_checked":
            return pending.touch_checked(step["pending_key"], step["checked_at"])
        if name == "delete_by_key":
            return pending.delete_by_key(step["pending_key"])
        if name == "delete_by_target_key":
            return pending.delete_by_target_key(step["target_key"])
        if name == "get_active":
            found = failures.get_active_by_fingerprints(step["fingerprints"], step["now_time"])
            return {key: _dataclass_dict(found[key]) for key in sorted(found)}
        if name == "record_failure":
            return failures.record_failure(failure_write(step["failure"]))
        if name == "delete_by_fingerprints":
            return oper(lambda item: item.delete_by_fingerprints(step["fingerprints"]))
        if name == "delete_expired":
            return oper(lambda item: item.delete_expired(step["before_time"], step["limit"]))
        raise ValueError(name)

    scenarios = []
    for scenario in REPOSITORY_SCENARIOS:
        _reset(factory, TABLES, scenario["seed"])
        steps = [{**step, "result": run(step)} for step in scenario["steps"]]
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "steps": steps,
                          "tables": _snapshot(factory, TABLES)})
    return {"scenarios": scenarios}


# ---------------------------------------------------------------------------
# 规则子进程
# ---------------------------------------------------------------------------
def child_rules(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    _fixed_clock()
    from pathlib import Path as PyPath  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from app.application.download import pending as app_pending  # noqa: PLC0415
    from app.chain.download import pending as chain_pending  # noqa: PLC0415
    from app.chain.download.facade import DownloadChain  # noqa: PLC0415
    from app.domain import torrent as torrent_rules  # noqa: PLC0415
    from app.schemas.download import ExistingTaskRejection  # noqa: PLC0415
    from app.schemas.media import normalize_media_source  # noqa: PLC0415
    from app.schemas.types import MediaType, NotificationChannel  # noqa: PLC0415

    selection_holder: dict[str, Any] = {"value": None}
    hashes_holder: dict[str, Any] = {"value": frozenset()}
    torrent_rules.episode_selection_for_context = lambda _context: selection_holder["value"]
    torrent_rules.download_hashes = lambda _content: hashes_holder["value"]

    class Probe(DownloadChain):
        download_failure_repository = None

        def __init__(self, media_extensions: list[str]) -> None:
            self._runtime_config_provider = None
            self._runtime_config = SimpleNamespace(media_extensions=media_extensions)
            self.calls: list[Any] = []
            outer = self

            class Capture:
                def record_failure(self, failure: Any) -> None:
                    outer.calls.append(failure)

                def upsert(self, write: Any) -> None:
                    outer.calls.append(write)

            self.download_failure_repository = Capture()  # type: ignore[assignment]
            self._capture = Capture()

        def _pending_repository(self) -> Any:
            return self._capture

        def post_message(self, *_args: Any, **_kwargs: Any) -> None:
            return None

    def mk_media(raw: Any) -> Any:
        if raw is None:
            return None
        kind = MediaType(raw["type"]) if raw["type"] else None
        return SimpleNamespace(
            type=kind, title=raw["title"], year=raw["year"], media_source=raw["media_source"],
            media_id=raw["media_id"], season=raw["season"], category=raw["category"],
            episode_group=raw["episode_group"], title_year=f"{raw['title']} ({raw['year']})",
            get_backdrop_image=lambda: raw["backdrop_path"], get_poster_image=lambda: raw["poster_path"])

    def mk_meta(raw: Any) -> Any:
        if raw is None:
            return None
        return SimpleNamespace(org_string=raw["org_string"], season=raw["season"], episode=raw["episode"],
                               season_list=list(raw["season_list"]), episode_list=list(raw["episode_list"]),
                               season_episode=f"{raw['season']} {raw['episode']}")

    def mk_torrent(raw: Any) -> Any:
        return None if raw is None else SimpleNamespace(**raw)

    def mk_selection(raw: Any) -> Any:
        if raw is None:
            return None
        return torrent_rules.EpisodeSelection(season=raw["season"], source_season=raw["source_season"],
                                              episode_map=tuple(tuple(pair) for pair in raw["episode_map"]))

    def mk_context(raw: dict[str, Any]) -> Any:
        return SimpleNamespace(
            media_info=mk_media(raw["media"]), meta_info=mk_meta(raw["meta"]), torrent_info=mk_torrent(raw["torrent"]),
            subscription_download=raw.get("subscription_download"), origin_media=raw.get("origin_media"),
            confirmed_full_coverage=raw.get("confirmed_full_coverage", False),
            selected_episodes=raw.get("selected_episodes", []))

    def mk_snapshot(raw: dict[str, Any]) -> Any:
        cols = dict(raw)
        cols["media_source"] = normalize_media_source(cols["media_source"])
        cols["episodes"] = tuple(cols["episodes"]) if cols["episodes"] is not None else None
        cols["hashes"] = tuple(cols["hashes"])
        return app_pending.DownloadPendingSnapshot(**cols)

    def mk_missing(raw: list[Any]) -> dict[int, Any]:
        return {season: SimpleNamespace(**info) for season, info in raw}

    def set_of(raw: Any) -> Any:
        return set(raw) if raw is not None else None

    def project_meta(item: Any) -> dict[str, Any]:
        return {"type": item.type.value if item.type else None, "org_string": item.org_string,
                "begin_season": item.begin_season, "end_season": item.end_season, "season": item.season,
                "episode": item.episode, "season_list": list(item.season_list),
                "episode_list": list(item.episode_list)}

    def evaluate(fn: str, data: dict[str, Any]) -> Any:  # noqa: C901, PLR0911, PLR0912
        if fn == "parse_subscription_id":
            return chain_pending._parse_subscription_id(data["source"])
        if fn == "pending_target_key":
            return chain_pending._build_pending_target_key(mk_media(data["media"]))
        if fn == "pending_key":
            return chain_pending._build_pending_key(
                target_key=data["target_key"], season=data["season"], episodes=set_of(data["episodes"]),
                hashes=frozenset(data["hashes"]), resource_key=data["resource"])
        if fn == "selection":
            restored = chain_pending._deserialize_episode_selection(data["raw"])
            return chain_pending._serialize_episode_selection(restored)
        records = [mk_snapshot(item) for item in data.get("records", [])]
        if fn == "pending_scope":
            whole, episodes = app_pending.pending_blocked_tv_scope(records, data["target_key"], data["season"])
            return {"whole": whole, "episodes": sorted(episodes)}
        if fn == "pending_blocks":
            hit = app_pending.pending_blocks_movie(records, data["target_key"])
            return {"movie": hit.pending_key if hit else None,
                    "tv": app_pending.pending_blocks_tv_seasons(records, data["target_key"], data["seasons"])}
        if fn == "pending_scan":
            kind = MediaType(data["media_type"]) if data["media_type"] else None
            return sorted(app_pending.pending_targets_for_scan(records, data["target_key"], kind,
                                                               mk_missing(data["missing"])))
        if fn == "rate_limit_cooldown":
            return torrent_rules.rate_limit_cooldown(data["message"])
        if fn == "resource_key":
            try:
                return {"key": DownloadChain._torrent_resource_key(mk_torrent(data["torrent"]))}
            except ValueError as error:
                return {"error": str(error)}
        if fn == "rejection":
            found = ExistingTaskRejection.from_message(data["message"])
            if found is None:
                return None
            return {"value": found.value, "resource_level": found.is_resource_level,
                    "target_specific": found.is_target_specific}
        if fn == "failure_ttl":
            return DownloadChain._download_failure_ttl(data["message"], episode_probe=data["episode_probe"])
        if fn == "failure_fingerprint":
            return DownloadChain._build_download_failure_fingerprint(
                mk_context(data["context"]), resource_backoff=data["resource_backoff"], source=data["source"],
                downloader_scope=data["downloader_scope"])
        if fn == "existing_fingerprint":
            selection_holder["value"] = mk_selection(data["selection"])
            return DownloadChain._build_existing_task_fingerprint(
                mk_context(data["context"]), downloader_scope=data["downloader_scope"],
                episodes=set_of(data["episodes"]), target_specific=data["target_specific"])
        if fn in ("record_failure", "duplicate_backoff"):
            probe = Probe([])
            selection_holder["value"] = mk_selection(data.get("selection"))
            if fn == "record_failure":
                fingerprint = probe._record_download_failure(
                    mk_context(data["context"]), data["error_msg"], downloader=data["downloader"],
                    source=data["source"], episodes=set_of(data["episodes"]), ttl_seconds=data["ttl_seconds"],
                    resource_backoff=data["resource_backoff"], downloader_scope=data["downloader_scope"])
            else:
                fingerprint = probe._record_duplicate_download_backoff(
                    mk_context(data["context"]), downloader=data["downloader"], source=data["source"],
                    episodes=set_of(data["episodes"]), downloader_scope=data["downloader_scope"])
            writes = [_dataclass_dict(item) for item in probe.calls]
            return {"fingerprint": fingerprint, "write": writes[0] if writes else None}
        if fn == "unconfirmed":
            probe = Probe(data["media_extensions"])
            selection_holder["value"] = mk_selection(data["selection"])
            hashes_holder["value"] = frozenset(data["hashes"])
            ctx = mk_context(data["context"])
            raw = data["prepared"]
            prepared = SimpleNamespace(
                media=ctx.media_info, meta=ctx.meta_info, torrent=ctx.torrent_info, torrent_content=b"",
                site_downloader=raw["site_downloader"], download_dir=PyPath(raw["download_dir"]),
                folder_name=raw["folder_name"], file_list=list(raw["file_list"]),
                download_episodes=raw["download_episodes"])
            channel = NotificationChannel(data["channel"]) if data["channel"] else None
            probe._record_unconfirmed_download(
                prepared=prepared, context=ctx, episodes=set_of(data["episodes"]), channel=channel,
                source=data["source"], downloader=data["downloader"], userid=data["userid"],
                username=data["username"], custom_words=data["custom_words"],
                actual_downloader=data["actual_downloader"], error_msg="未确认",
                user_specified=data["user_specified"])
            writes = [_dataclass_dict(item) for item in probe.calls]
            return writes[0] if writes else None
        if fn == "restore":
            record = mk_snapshot(data["record"])
            body = record.payload or {}
            restored = chain_pending._restore_media_from_record(record, body)
            meta_info = chain_pending._restore_meta_from_record(record, body, restored)
            torrent_info = chain_pending._restore_torrent_from_record(record, body)
            return {
                "media": {"type": restored.type.value, "title": restored.title, "year": restored.year,
                          "media_source": _plain(restored.media_source), "media_id": restored.media_id,
                          "category": restored.category, "episode_group": restored.episode_group,
                          "poster_path": restored.poster_path, "backdrop_path": restored.backdrop_path},
                "meta": project_meta(meta_info),
                "torrent": {"site": torrent_info.site, "site_name": torrent_info.site_name,
                            "title": torrent_info.title, "description": torrent_info.description,
                            "size": torrent_info.size, "pri_order": torrent_info.pri_order},
            }
        raise ValueError(fn)

    cases = []
    for case in rules_cases():
        cases.append({**case, "output": _plain(evaluate(case["fn"], case["input"]))})
    return {"now": FIXED_NOW, "timezone": TIMEZONE, "cases": cases}


# ---------------------------------------------------------------------------
# Outbox 子进程
# ---------------------------------------------------------------------------
def child_outbox(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    _fixed_clock()
    import uuid  # noqa: PLC0415

    from app.application.chain import events as events_module  # noqa: PLC0415
    from app.application.history import DownloadFileWrite, DownloadHistoryWrite  # noqa: PLC0415
    from app.application.outbox import PostCommitEffectError  # noqa: PLC0415
    from app.db.adapters.chain import TransactionalChainDurableEventWriter  # noqa: PLC0415
    from app.schemas.media import normalize_media_source  # noqa: PLC0415

    events_module.uuid4 = lambda: uuid.UUID(OCCURRENCE)  # type: ignore[attr-defined]
    factory = _session_factory()
    writer = TransactionalChainDurableEventWriter(factory)
    tables = ("downloadhistory", "downloadfiles", "outboxmessage")
    seed_outbox = {"outboxmessage": [{
        "id": 1, "event_key": f"download.added.module:1:{OCCURRENCE}:v1", "topic": "download.added.module",
        "payload_version": 1, "payload": {"旧": True}, "status": "completed", "attempt": 1,
        "next_retry_at": "2026-12-09T08:00:00+00:00", "created_at": "2026-12-09T08:00:00+00:00",
        "completed_at": "2026-12-09T08:00:01+00:00"}]}

    scenarios = []
    for scenario in OUTBOX_SCENARIOS:
        _reset(factory, tables, seed_outbox if scenario.get("seed_outbox") else {})
        history = dict(scenario["history"])
        history["media_source"] = normalize_media_source(history["media_source"])
        published: list[Any] = []
        mode = scenario["publish"]

        def publish(event: dict[str, Any], mode: str = mode, published: list[Any] = published) -> Any:
            published.append(_plain(dict(event)))
            if mode == "raise":
                raise RuntimeError("插件处理失败")
            return False if mode == "false" else None

        try:
            writer.download_added(
                history=DownloadHistoryWrite(**history),
                files=tuple(DownloadFileWrite(**item) for item in scenario["files"]),
                event_payload=dict(scenario["event"]), notification_payload=scenario["notification"],
                processing_payload=scenario["processing"], publish=publish)
            result: Any = {"ok": True}
        except PostCommitEffectError as error:
            result = {"post_commit": {"completed": list(error.result.completed_effects),
                                      "pending": list(error.result.pending_effects),
                                      "errors": [str(item) for item in error.errors]}}
        except Exception as error:  # noqa: BLE001
            result = {"error": type(error).__name__}
        scenarios.append({**scenario, "result": result, "published": published,
                          "tables": _snapshot(factory, tables)})
    return {"now": FIXED_NOW, "occurrence": OCCURRENCE, "scenarios": scenarios}


CHILDREN = {"repository": child_repository, "rules": child_rules, "outbox": child_outbox}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def _pg_env(pg_url: str, database: str) -> dict[str, str]:
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": database}


def _execute(url: str, statement: str) -> None:
    """自动提交执行一条语句（优先 ``psycopg``，Python 仓只装了 ``psycopg2`` 时用它）。"""
    try:
        import psycopg  # noqa: PLC0415
    except ImportError:
        import psycopg2  # noqa: PLC0415

        conn = psycopg2.connect(url)
        try:
            conn.autocommit = True
            with conn.cursor() as cursor:
                cursor.execute(statement)
        finally:
            conn.close()
        return
    with psycopg.connect(url, autocommit=True) as conn:
        conn.execute(statement)


def _with_database(pg_url: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除。"""
    name = f"mp_download_export_{secrets.token_hex(4)}"
    _execute(pg_url, f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
        _execute(target, baseline)
        return func(name)
    finally:
        _execute(pg_url, f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


def _run_child(mode: str, python_repo: str, extra_env: dict[str, str]) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpdx-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **extra_env}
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
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 连接串")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    repository = _with_database(args.pg_url, lambda db: _run_child("repository", python_repo,
                                                                    _pg_env(args.pg_url, db)))
    rules = _with_database(args.pg_url, lambda db: _run_child("rules", python_repo, _pg_env(args.pg_url, db)))
    outbox = _with_database(args.pg_url, lambda db: _run_child("outbox", python_repo, _pg_env(args.pg_url, db)))

    steps = sum(len(sc["steps"]) for sc in repository["scenarios"])
    _write(output / "repository.json", {"meta": _meta(python_repo, ("sqlalchemy", "psycopg2-binary"), {
        "scenarios": len(repository["scenarios"]), "steps": steps}), **repository})
    counts: dict[str, int] = {}
    for case in rules["cases"]:
        counts[case["fn"]] = counts.get(case["fn"], 0) + 1
    _write(output / "rules.json", {"meta": _meta(python_repo, (), {"counts": counts}), **rules})
    _write(output / "outbox.json", {"meta": _meta(python_repo, ("sqlalchemy", "psycopg2-binary"), {
        "scenarios": len(outbox["scenarios"])}), **outbox})
    print(f"仓储 {len(repository['scenarios'])} 个场景（{steps} 步），规则 {len(rules['cases'])} 例，"
          f"结算 {len(outbox['scenarios'])} 个场景，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
