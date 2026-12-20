#!/usr/bin/env python3
"""
从 Python 版导出批量下载与缺集计算契约（工单 #58）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连数据库、下载器与媒体服务器：

    /path/to/MoviePilot/.venv/bin/python scripts/export_download_batch_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/download_batch

输出两个文件：

- ``batch.json``：调用真实 ``DownloadChain.batch_download``（四个阶段、候选准备、失败冷却指纹、待确认防重、
  缺集记账与种子文件集数解析都是真实实现）。替换的边界：``ResourceSelection`` 事件（按场景的 ``selection``
  重排或替换候选）、排序（按场景的 ``sort`` 重排，缺省保持原序）、失败冷却台账（``ledger`` 为 Python 算出的
  指纹到记录的映射）、``reconcile_pending_downloads``（按场景的 ``pending`` 返回仍待确认与已确认记录）、
  ``download_single``（按场景的 ``responses`` 依次应答，缺省受理）、``download_torrent``（按场景的
  ``torrents`` 返回种子文件清单、磁力链接或失败原因）、``_record_download_failure``、订阅治理的 ``report`` 与
  系统停止状态（``stop_after`` 次提交后停止）。视频后缀为 ``RMT_MEDIAEXT`` 的默认值。
- ``existence.json``：调用真实 ``DownloadChain.get_no_exists_info``。替换的边界：已启用的媒体服务器名称、
  媒体服务器条目缓存（按查询返回 ``items`` 中服务器对应的条目编号）、``media_exists``（按服务器返回已入库
  季集、``None`` 或查询失败）与 ``MediaChain().recognize_media``。

每个场景记录边界调用的事件序列与结果：批量场景为已下载候选的种子标题、剩余缺集（列表形式保留顺序，集号
升序）与每个候选最终的识别集数、完整覆盖标记和允许集；缺集场景为是否已存在与缺集字典，或查询失败的错误文本。
Rust 的回放见 ``crates/mp-download/tests/download_batch.rs``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_download_batch_contract.py"
BASE_PATH = "/usr/bin:/bin"
SUBSCRIBE = 'Subscribe|{"id": 7, "name": "Show"}'


def _tv(title: str, media_id: str = "1", **extra: Any) -> dict[str, Any]:
    media = {"title": title, "type": "电视剧", "media_source": "tmdb", "media_id": media_id}
    media.update(extra)
    return media


def _movie(title: str, media_id: str = "100", year: str = "2020") -> dict[str, Any]:
    return {"title": title, "type": "电影", "media_source": "tmdb", "media_id": media_id, "year": year}


def _ctx(torrent: str, meta: str | None = None, media: dict[str, Any] | None = None,
         episodes: list[int] | None = None, **extra: Any) -> dict[str, Any]:
    """候选：``meta`` 为识别用标题（缺省同种子标题），``episodes`` 为 ``set_episode_list`` 的集号。"""
    spec: dict[str, Any] = {
        "meta": meta or torrent,
        "media": media if media is not None else _tv("Show"),
        "torrent": {"title": torrent, "site": 1, "site_name": "test", "enclosure": f"https://pt.test/{torrent}"},
    }
    if episodes is not None:
        spec["episodes"] = episodes
    spec.update(extra)
    return spec


def _missing(season: int = 1, episodes: list[int] | None = None, total: int = 4, start: int = 1,
             complete: bool = False) -> dict[str, Any]:
    return {"season": season, "episodes": episodes or [], "total_episode": total,
            "start_episode": start, "require_complete_coverage": complete}


def _files(prefix: str, season: int, episodes: range | list[int], ext: str = "mkv") -> list[str]:
    return [f"{prefix}/{prefix}.S{season:02d}E{episode:02d}.{ext}" for episode in episodes]


def _batch_scenarios(rejection: Any) -> list[dict[str, Any]]:
    """批量下载场景（``rejection`` 为 Python 的 ``ExistingTaskRejection``，用于生成拒绝原因）。"""
    target_specific = rejection.EPISODES_NOT_FOUND.describe("abcdef", "E03")
    resource_level = rejection.TASK_ERROR.describe("abcdef", "任务出错")
    unconfirmed = "下载任务添加成功，但获取任务信息超时"
    return [
        {
            "name": "phase_order_and_options",
            "contexts": [
                _ctx("partial S01", media=_tv("partial", "3")),
                _ctx("labelled S01E02", media=_tv("labelled", "2")),
                _ctx("whole S01", media=_tv("whole", "1")),
                _ctx("movie 2020", media=_movie("movie")),
            ],
            "no_exists": {"tmdb:3": {"1": _missing(episodes=[3])},
                          "tmdb:2": {"1": _missing(episodes=[2])},
                          "tmdb:1": {"1": _missing()}},
            "options": {"save_path": "smb:/server/media", "channel": "Telegram", "source": SUBSCRIBE,
                        "userid": "user-id", "username": "plugin-name", "downloader": "qb",
                        "custom_words": "first\nsecond"},
            "torrents": {"whole S01": {"files": _files("whole", 1, range(1, 5))},
                         "partial S01": {"files": _files("partial", 1, range(1, 5))}},
            "governance": True,
        },
        {
            "name": "partial_maps_cumulative_episodes",
            "contexts": [_ctx("Show.S01E13-E24", meta="Show S02", episodes=list(range(1, 13)))],
            "no_exists": {"tmdb:1": {"2": _missing(season=2, episodes=[5], total=12)}},
            "torrents": {"Show.S01E13-E24": {"files": [f"Show.S01E{e:02}.mkv" for e in range(13, 25)]}},
        },
        {
            "name": "incomplete_season_becomes_labelled",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 4))}},
        },
        {
            "name": "whole_season_keeps_other_seasons",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing(), "2": _missing(season=2, episodes=[3])}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 5))}},
        },
        {
            "name": "failed_season_stays_in_cooldown",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 5))}},
            "responses": {"Show S01": ["reject:下载器拒绝"]},
        },
        {
            "name": "empty_torrent_recorded_once",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2])}},
            "options": {"source": SUBSCRIBE, "downloader": "qb"},
            "torrents": {"Show S01": {"failure": "种子数据有误"}},
            "governance": True,
        },
        {
            "name": "empty_content_without_reason",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Show S01": {"empty": True}},
        },
        {
            "name": "magnet_not_cooled_down",
            "contexts": [_ctx("Show S01"), _ctx("Show S01E01-E02", episodes=[1, 2])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2], total=2)}},
            "torrents": {"Show S01": {"magnet": True}},
        },
        {
            "name": "partial_packs_settle_allowed_selection",
            "contexts": [_ctx("Pack A S01", allowed_episodes=[2, 3]), _ctx("Pack B S01")],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2, 3, 4])}},
            "torrents": {"Pack A S01": {"files": _files("A", 1, range(1, 5))},
                         "Pack B S01": {"files": _files("B", 1, range(1, 5))}},
            "responses": {"Pack B S01": ["reject:下载器拒绝"]},
        },
        {
            "name": "target_specific_rejection_only_blocks_those_episodes",
            "contexts": [_ctx("Pack S01"), _ctx("Spare S01E03", episodes=[3])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[3, 4])}},
            "torrents": {"Pack S01": {"files": _files("Pack", 1, range(1, 5))}},
            "responses": {"Pack S01": [f"reject:{target_specific}"]},
        },
        {
            "name": "resource_level_rejection_blocks_candidate",
            "contexts": [_ctx("Pack S01"), _ctx("Spare S01E03", episodes=[3])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[3, 4])}},
            "torrents": {"Pack S01": {"files": _files("Pack", 1, range(1, 5))}},
            "responses": {"Pack S01": [f"reject:{resource_level}"]},
        },
        {
            "name": "stop_during_movie_submission",
            "contexts": [_ctx("movie 2020", media=_movie("movie")), _ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "stop_after": 1,
        },
        {
            "name": "multiseason_pack_submits_without_reading",
            "contexts": [_ctx("Show S01-S02")],
            "no_exists": {"tmdb:1": {"1": _missing(), "2": _missing(season=2)}},
        },
        {
            "name": "complete_coverage_selects_subscribed_range",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing(total=6, start=3, complete=True)}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 9))}},
        },
        {
            "name": "complete_coverage_missing_range_falls_through",
            "contexts": [_ctx("Show S01"), _ctx("Show S01E03-E06", episodes=[3, 4, 5, 6])],
            "no_exists": {"tmdb:1": {"1": _missing(total=6, start=3, complete=True)}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 5))}},
        },
        {
            "name": "failed_complete_coverage_does_not_confirm",
            "contexts": [_ctx("Show S01E03-E06", episodes=[3, 4, 5, 6])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[3, 4, 5, 6], total=6, start=3, complete=True)}},
            "responses": {"Show S01E03-E06": ["reject:下载器拒绝"]},
        },
        {
            "name": "labelled_full_pack_wins_whole_season",
            "contexts": [_ctx("Labelled S01E01-E04", episodes=[1, 2, 3, 4]), _ctx("Whole S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Labelled S01E01-E04": {"files": _files("L", 1, range(1, 5))},
                         "Whole S01": {"files": _files("W", 1, range(1, 5))}},
        },
        {
            "name": "labelled_partial_pack_stays_out_of_whole_season",
            "contexts": [_ctx("Labelled S01E01-E02", episodes=[1, 2]), _ctx("Whole S01")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Whole S01": {"files": _files("W", 1, range(1, 5))}},
        },
        {
            "name": "labelled_full_pack_respects_allowed",
            "contexts": [_ctx("Labelled S01E01-E04", episodes=[1, 2, 3, 4], allowed_episodes=[1, 2])],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Labelled S01E01-E04": {"files": _files("L", 1, range(1, 5))}},
        },
        {
            "name": "labelled_full_pack_magnet_falls_back",
            "contexts": [_ctx("Labelled S01E01-E04", episodes=[1, 2, 3, 4])],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Labelled S01E01-E04": {"magnet": True}},
        },
        {
            "name": "gapped_season_pack_keeps_middle",
            "contexts": [_ctx("Show S01"), _ctx("Show S01E03", episodes=[3])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2, 3, 4])}},
            "torrents": {"Show S01": {"files": _files("Show", 1, [1, 2, 4])}},
        },
        {
            "name": "pending_confirmation_candidates_excluded",
            "contexts": [_ctx("Pending S01", match_status="pending"), _ctx("Exact S01", match_status="exact")],
            "no_exists": {"tmdb:1": {"1": _missing()}},
            "torrents": {"Exact S01": {"files": _files("E", 1, range(1, 5))}},
        },
        {
            "name": "batch_allowed_after_selection",
            "contexts": [_ctx("A S01E01-E04", episodes=[1, 2, 3, 4]), _ctx("B S01", allowed_episodes=[3, 4])],
            "selection": ["B S01", "A S01E01-E04"],
            "allowed": [2, 3],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2, 3, 4])}},
            "torrents": {"B S01": {"files": _files("B", 1, range(1, 5))},
                         "A S01E01-E04": {"files": _files("A", 1, range(1, 5))}},
        },
        {
            "name": "sort_reorders_candidates",
            "contexts": [_ctx("Low S01E01", episodes=[1]), _ctx("High S01E01", episodes=[1])],
            "sort": ["High S01E01", "Low S01E01"],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1])}},
        },
        {
            "name": "no_missing_returns_none",
            "contexts": [_ctx("movie 2020", media=_movie("movie")), _ctx("movie 2020 Remux", media=_movie("movie"))],
            "no_exists": None,
        },
        {
            "name": "movie_failure_tries_next",
            "contexts": [_ctx("movie 2020", media=_movie("movie")), _ctx("movie 2020 Remux", media=_movie("movie"))],
            "no_exists": {},
            "responses": {"movie 2020": ["reject:下载器拒绝"]},
        },
        {
            "name": "unconfirmed_blocks_other_versions",
            "contexts": [
                _ctx("movie 2020", media=_movie("movie")), _ctx("movie 2020 Remux", media=_movie("movie")),
                _ctx("Show S01"), _ctx("Show S01 Alt"),
                _ctx("Other S01E01-E02", media=_tv("Other", "2"), episodes=[1, 2]),
                _ctx("Other S01E01-E02 Alt", media=_tv("Other", "2"), episodes=[1, 2]),
                _ctx("Other S01 Pack", media=_tv("Other", "2")),
            ],
            "no_exists": {"tmdb:1": {"1": _missing()}, "tmdb:2": {"1": _missing(episodes=[1, 2, 3])}},
            "torrents": {"Show S01": {"files": _files("Show", 1, range(1, 5))},
                         "Show S01 Alt": {"files": _files("Alt", 1, range(1, 5))},
                         "Other S01 Pack": {"files": _files("Other", 1, range(1, 4))}},
            "responses": {"movie 2020": [unconfirmed], "Show S01": [unconfirmed],
                          "Other S01E01-E02": [unconfirmed]},
        },
        {
            "name": "subscribe_ledger_cooldown",
            "contexts": [_ctx("Cold S01E01", episodes=[1]), _ctx("Backoff S01E01", episodes=[1]),
                         _ctx("Warm S01E01", episodes=[1])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1])}},
            "options": {"source": SUBSCRIBE, "downloader": "qb"},
            "ledger": [{"title": "Cold S01E01", "kind": "normal", "error_message": "站点限流",
                        "next_retry_at": "2026-12-20 10:00:00"},
                       {"title": "Backoff S01E01", "kind": "backoff", "error_message": None,
                        "next_retry_at": None}],
        },
        {
            "name": "manual_source_ignores_ledger",
            "contexts": [_ctx("Cold S01E01", episodes=[1])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1])}},
            "options": {"source": "Manual"},
            "ledger": [{"title": "Cold S01E01", "kind": "normal", "error_message": "站点限流",
                        "next_retry_at": "2026-12-20 10:00:00"}],
        },
        {
            "name": "pending_guards_and_confirmed",
            "contexts": [
                _ctx("movie 2020", media=_movie("movie")), _ctx("Other 2021", media=_movie("Other", "101", "2021")),
                _ctx("Show S01"), _ctx("Show S01E02", episodes=[2]), _ctx("Show S01E03", episodes=[3]),
                _ctx("Show S02E01-E02", meta="Show S02E01-E02", episodes=[1, 2]),
                _ctx("Third S01", media=_tv("Third", "3")),
            ],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[2, 3]), "2": _missing(season=2, total=2)},
                          "tmdb:3": {"1": _missing()}, "tmdb:4": {"1": _missing(episodes=[1, 2])}},
            "options": {"source": SUBSCRIBE},
            "governance": True,
            "torrents": {"Third S01": {"files": _files("Third", 1, range(1, 5))}},
            "pending": {
                "still": [
                    {"pending_key": "p1", "target_key": "电影:tmdb:101", "media_type": "电影",
                     "torrent_name": "Other.2021.Pending", "source": SUBSCRIBE},
                    {"pending_key": "p2", "target_key": "电视剧:tmdb:1", "media_type": "电视剧", "season": 1,
                     "episodes": [3], "torrent_name": "Show.S01E03", "source": SUBSCRIBE},
                    {"pending_key": "p3", "target_key": "电视剧:tmdb:1", "media_type": "电视剧", "season": 2,
                     "torrent_name": "Show.S02", "source": "Manual"},
                ],
                "confirmed": [
                    {"record": {"pending_key": "c1", "target_key": "电影:tmdb:100", "media_type": "电影",
                                "torrent_name": "movie.2020.Confirmed", "source": "Manual"},
                     "torrent": "movie.2020.Confirmed", "media": _movie("movie")},
                    {"record": {"pending_key": "c2", "target_key": "电视剧:tmdb:3", "media_type": "电视剧",
                                "season": 1, "torrent_name": "Third.S01.Confirmed", "source": "Manual"},
                     "torrent": "Third.S01.Confirmed", "media": _tv("Third", "3")},
                    {"record": {"pending_key": "c3", "target_key": "电视剧:tmdb:4", "media_type": "电视剧",
                                "season": 1, "episodes": [1], "torrent_name": "Four.S01E01",
                                "source": SUBSCRIBE},
                     "torrent": "Four.S01E01", "media": _tv("Four", "4")},
                ],
            },
        },
        {
            "name": "confirmed_same_source_whole_season",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing(), "2": _missing(season=2, episodes=[1])}},
            "options": {"source": SUBSCRIBE},
            "pending": {
                "still": [],
                "confirmed": [
                    {"record": {"pending_key": "c1", "target_key": "电视剧:tmdb:1", "media_type": "电视剧",
                                "payload": {"seasons": [1]}, "torrent_name": "Show.S01", "source": SUBSCRIBE},
                     "torrent": "Show.S01.Confirmed", "media": _tv("Show")},
                ],
            },
        },
        {
            "name": "custom_words_apply_to_files",
            "contexts": [_ctx("Show S01")],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1, 2])}},
            "options": {"custom_words": "Show.Special => Show.S01"},
            "torrents": {"Show S01": {"files": ["Show.Special.E01.mkv", "Show.Special.E02.mkv",
                                                 "Show.Special.E02.srt"]}},
        },
        {
            "name": "identity_mismatch_skipped",
            "contexts": [_ctx("Other S01E01", media=_tv("Other", "9"), episodes=[1]),
                         _ctx("NoMedia S01E01", media={}, episodes=[1])],
            "no_exists": {"tmdb:1": {"1": _missing(episodes=[1])}},
        },
    ]


def _existence_scenarios() -> list[dict[str, Any]]:
    seasons = {"1": [1, 2, 3, 4], "2": [1, 2, 3, 4, 5, 6]}
    return [
        {"name": "movie_exists_without_servers", "meta": "movie 2020", "media": _movie("movie"),
         "servers": [], "items": {"": "m1"}, "exists": {"": {"seasons": {}}}},
        {"name": "movie_missing_with_servers", "meta": "movie 2020", "media": _movie("movie"),
         "servers": ["emby", "jelly"], "items": {"emby": "m1"}, "exists": {"emby": None, "jelly": None}},
        {"name": "movie_found_on_second_server", "meta": "movie 2020", "media": _movie("movie"),
         "servers": ["emby", "jelly"], "exists": {"emby": None, "jelly": {"seasons": {}}}},
        {"name": "tv_merge_servers", "meta": "Show", "media": _tv("Show", seasons=seasons, year="2020"),
         "servers": ["emby", "jelly"], "items": {"emby": "s1", "jelly": "s2"},
         "exists": {"emby": {"seasons": {"1": [1, 2]}}, "jelly": {"seasons": {"1": [2, 3], "2": [6]}}}},
        {"name": "tv_whole_library_missing", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": ["emby"], "exists": {"emby": None}},
        {"name": "tv_all_present", "meta": "Show", "media": _tv("Show", seasons={"1": [1, 2]}),
         "servers": [], "exists": {"": {"seasons": {"1": [1, 2]}}}},
        {"name": "tv_totals_override", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": [], "exists": {"": {"seasons": {"1": [1, 2]}}}, "totals": {"1": 8, "2": 3}},
        {"name": "tv_totals_episode_numbers", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": [], "exists": {"": {"seasons": {"2": [1]}}}, "totals": {"1": 3, "2": 4},
         "totals_are_episode_numbers": True},
        {"name": "tv_totals_episode_numbers_before_first", "meta": "Show",
         "media": _tv("Show", seasons={"2": [13, 14, 15]}), "servers": [], "exists": {"": None},
         "totals": {"2": 2}, "totals_are_episode_numbers": True},
        {"name": "tv_cumulative_whole_season", "meta": "Show",
         "media": _tv("Show", seasons={"2": [13, 14, 15]}), "servers": [], "exists": {"": None},
         "totals": {"2": 15}, "totals_are_episode_numbers": True},
        {"name": "tv_meta_season_restricts", "meta": "Show S02", "media": _tv("Show", seasons=seasons),
         "servers": [], "exists": {"": None}},
        {"name": "tv_query_failure_strict", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": ["emby", "jelly"], "exists": {"emby": "fail", "jelly": {"seasons": {"1": [1]}}},
         "raise_on_query_failure": True},
        {"name": "tv_query_failure_lenient", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": ["emby", "jelly"], "exists": {"emby": "fail", "jelly": {"seasons": {"1": [1]}}}},
        {"name": "tv_query_failure_without_servers", "meta": "Show", "media": _tv("Show", seasons=seasons),
         "servers": [], "exists": {"": "fail"}, "raise_on_query_failure": True},
        {"name": "tv_episode_group_recognized", "meta": "Show",
         "media": _tv("Show", seasons=seasons, episode_group="g1", season=1),
         "servers": [], "items": {"": "s1"}, "exists": {"": {"seasons": {"1": [1]}}},
         "recognized": _tv("Show Group", seasons={"1": [1, 2, 3]}, season=1)},
        {"name": "tv_no_seasons_recognized", "meta": "Show", "media": _tv("Show"),
         "servers": [], "exists": {"": None}, "recognized": _tv("Show", seasons={"1": [1, 2]})},
        {"name": "tv_recognize_failed", "meta": "Show", "media": _tv("Show"), "servers": [],
         "recognized": None},
        {"name": "tv_recognized_without_seasons", "meta": "Show", "media": _tv("Show"), "servers": [],
         "recognized": _tv("Show")},
        {"name": "tv_invalid_identity", "meta": "Show",
         "media": {"title": "Show", "type": "电视剧", "seasons": seasons},
         "no_exists": {"tmdb:9": {"1": _missing()}}, "servers": []},
        {"name": "tv_merges_existing_no_exists", "meta": "Show", "media": _tv("Show", seasons={"1": [1, 2]}),
         "no_exists": {"tmdb:9": {"1": _missing()}, "tmdb:1": {"1": _missing(episodes=[2])}},
         "servers": [], "exists": {"": None}},
    ]


# ---------------------------------------------------------------------------------------------- 子进程


def _child_batch(_input: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    from types import SimpleNamespace  # noqa: PLC0415

    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    import app.application.torrent.download as torrent_download  # noqa: PLC0415
    import app.chain.download.batch as download_batch  # noqa: PLC0415
    import app.chain.download.selection as download_selection  # noqa: PLC0415
    from app.application.download.pending import (  # noqa: PLC0415
        ConfirmedPendingDownload,
        DownloadPendingSnapshot,
        PendingReconciliationResult,
    )
    from app.application.download.failures import DownloadFailureSnapshot  # noqa: PLC0415
    from app.chain.download import DownloadChain  # noqa: PLC0415
    from app.domain.context import Context, MediaInfo, TorrentInfo  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.download import ExistingTaskRejection  # noqa: PLC0415
    from app.schemas.mediaserver import NotExistMediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaType, NotificationChannel  # noqa: PLC0415

    video_exts = tuple(settings.RMT_MEDIAEXT)
    torrent_download.get_chain_runtime_config_snapshot = lambda: SimpleNamespace(video_extensions=video_exts)

    def media_info(spec: dict[str, Any]) -> MediaInfo | None:
        if not spec:
            return None
        data = dict(spec)
        if "type" in data:
            data["type"] = MediaType(data["type"])
        if "seasons" in data:
            data["seasons"] = {int(k): v for k, v in data["seasons"].items()}
        return MediaInfo(**data)

    def context(spec: dict[str, Any]) -> Context:
        meta = MetaInfo(spec["meta"])
        if spec.get("episodes"):
            meta.set_episode_list(spec["episodes"])
        ctx = Context(meta_info=meta, media_info=media_info(spec["media"]),
                      torrent_info=TorrentInfo(**spec["torrent"]))
        if "match_status" in spec:
            ctx.match_status = spec["match_status"]
        if "allowed_episodes" in spec:
            ctx.allowed_episodes = set(spec["allowed_episodes"])
        return ctx

    def missing(spec: dict[str, Any] | None) -> dict[str, dict[int, NotExistMediaInfo]] | None:
        if spec is None:
            return None
        return {key: {int(s): NotExistMediaInfo(**info) for s, info in seasons.items()}
                for key, seasons in spec.items()}

    def dump_missing(value: dict[str, dict[int, NotExistMediaInfo]] | None) -> Any:
        if value is None:
            return None
        return [[key, [[season, {"season": info.season, "episodes": sorted(info.episodes or []),
                                 "total_episode": info.total_episode, "start_episode": info.start_episode,
                                 "require_complete_coverage": bool(info.require_complete_coverage)}]
                       for season, info in seasons.items()]]
                for key, seasons in value.items()]

    def snapshot(spec: dict[str, Any]) -> DownloadPendingSnapshot:
        data = dict(spec)
        data.setdefault("submitted_at", "2026-12-19 10:00:00")
        data.setdefault("expires_at", "2026-12-19 12:00:00")
        if data.get("episodes") is not None:
            data["episodes"] = tuple(data["episodes"])
        return DownloadPendingSnapshot(**data)

    def title_of(ctx: Context) -> str:
        return ctx.torrent_info.title if ctx.torrent_info else ""

    results = []
    for scenario in _batch_scenarios(ExistingTaskRejection):
        events: list[Any] = []
        contexts = [context(spec) for spec in scenario["contexts"]]
        by_title = {title_of(ctx): ctx for ctx in contexts}
        stop = SimpleNamespace(is_system_stopped=False)
        download_batch.runtime_stop_state = stop
        download_selection.runtime_stop_state = stop

        order = scenario.get("sort")
        download_selection.TorrentHelper = lambda order=order: SimpleNamespace(  # type: ignore[misc]
            sort_torrents=lambda items, order=order: (
                sorted(items, key=lambda c: order.index(title_of(c))) if order else list(items)))

        chain = object.__new__(DownloadChain)
        selection = scenario.get("selection")

        def send_event(_type: Any, data: Any, selection=selection, by_title=by_title) -> Any:
            if selection is None:
                return None
            data.updated = True
            data.updated_contexts = [by_title[title] for title in selection]
            data.source = "contract"
            return SimpleNamespace(event_data=data)

        chain.eventmanager = SimpleNamespace(send_event=send_event)

        # 失败冷却台账：Python 算出场景中声明的指纹。
        ledger: dict[str, Any] = {}
        options = scenario.get("options", {})
        for entry in scenario.get("ledger", []):
            ctx = by_title[entry["title"]]
            if entry["kind"] == "normal":
                fingerprint = chain._build_download_failure_fingerprint(ctx)  # noqa: SLF001
            else:
                scope = chain._download_scope(options.get("downloader"), ctx.torrent_info)  # noqa: SLF001
                fingerprint = chain._build_download_failure_fingerprint(  # noqa: SLF001
                    ctx, resource_backoff=True, source=options.get("source"), downloader_scope=scope)
            ledger[fingerprint] = {"error_message": entry["error_message"],
                                   "next_retry_at": entry["next_retry_at"]}

        def get_active(fingerprints: list[str], now_time: str, ledger=ledger, events=events) -> Any:
            events.append(["failures", list(fingerprints)])
            return {fp: DownloadFailureSnapshot(fingerprint=fp, error_message=ledger[fp]["error_message"],
                                                next_retry_at=ledger[fp]["next_retry_at"])
                    for fp in fingerprints if fp in ledger}

        chain.download_failure_repository = SimpleNamespace(get_active_by_fingerprints=get_active)

        pending = scenario.get("pending")
        confirmed_contexts: list[Context] = []
        if pending is not None:
            for item in pending["confirmed"]:
                confirmed_contexts.append(Context(
                    meta_info=MetaInfo(item["torrent"]), media_info=media_info(item["media"]),
                    torrent_info=TorrentInfo(title=item["torrent"])))

        def reconcile(target_keys: list[str] | None = None, pending=pending, events=events,
                      confirmed_contexts=confirmed_contexts, **_kwargs: Any) -> PendingReconciliationResult:
            events.append(["reconcile", list(target_keys or [])])
            if pending is None:
                return PendingReconciliationResult()
            return PendingReconciliationResult(
                still_pending=tuple(snapshot(spec) for spec in pending["still"]),
                confirmed=tuple(
                    ConfirmedPendingDownload(record=snapshot(item["record"]), context=ctx,
                                             downloader="qb", download_hash=f"hash-{item['record']['pending_key']}")
                    for item, ctx in zip(pending["confirmed"], confirmed_contexts, strict=True)),
            )

        chain.reconcile_pending_downloads = reconcile

        torrents = scenario.get("torrents", {})

        def download_torrent(torrent: Any, on_failure: Any = None, retry: bool = True, notify: bool = True,
                             torrents=torrents, events=events) -> Any:
            events.append(["fetch", torrent.title])
            spec = torrents.get(torrent.title, {"files": []})
            if "failure" in spec:
                if on_failure:
                    on_failure(spec["failure"])
                return None, "", []
            if spec.get("empty"):
                return None, "", []
            if spec.get("magnet"):
                return "magnet:?xt=urn:btih:abcdef", "", []
            return b"torrent", "", list(spec["files"])

        chain.download_torrent = download_torrent

        def record_failure(context: Any, error_msg: Any, downloader: Any = None, source: Any = None,
                           episodes: Any = None, ttl_seconds: Any = None, events=events, **_kw: Any) -> None:
            events.append(["record_failure", title_of(context), error_msg, downloader, source, ttl_seconds])

        chain._record_download_failure = record_failure  # noqa: SLF001

        responses = {title: list(items) for title, items in scenario.get("responses", {}).items()}
        counter = {"submits": 0}
        stop_after = scenario.get("stop_after")

        def download_single(*args: Any, responses=responses, counter=counter, stop=stop,
                            stop_after=stop_after, events=events, **kwargs: Any) -> Any:
            ctx = args[0] if args else kwargs["context"]
            content = kwargs.get("torrent_content")
            episodes = kwargs.get("episodes")
            channel = kwargs.get("channel")
            events.append(["submit", title_of(ctx), sorted(episodes) if episodes is not None else None,
                           None if content is None else ("magnet" if isinstance(content, str) else "bytes"),
                           {"save_path": kwargs.get("save_path"),
                            "channel": channel.value if channel is not None else None,
                            "source": kwargs.get("source"), "userid": kwargs.get("userid"),
                            "username": kwargs.get("username"), "downloader": kwargs.get("downloader"),
                            "custom_words": kwargs.get("custom_words")}])
            counter["submits"] += 1
            if stop_after is not None and counter["submits"] >= stop_after:
                stop.is_system_stopped = True
            queue = responses.get(title_of(ctx)) or []
            answer = queue.pop(0) if queue else "accept"
            if answer == "accept":
                return f"hash-{counter['submits']}", None
            if answer.startswith("reject:"):
                return None, answer[len("reject:"):]
            return None, answer

        chain.download_single = download_single

        governance = None
        if scenario.get("governance"):
            governance = SimpleNamespace(
                report=lambda ctx, decision, reason=None, events=events: events.append(
                    ["report", title_of(ctx), decision, reason]))

        call_options = dict(options)
        if call_options.get("channel"):
            call_options["channel"] = NotificationChannel(call_options["channel"])
        allowed = scenario.get("allowed")
        downloaded, remaining = chain.batch_download(
            contexts, missing(scenario["no_exists"]), governance=governance,
            allowed_episodes=set(allowed) if allowed is not None else None, **call_options)
        final_contexts = [by_title[title] for title in (selection or [title_of(c) for c in contexts])]
        results.append({
            **scenario,
            "ledger": ledger,
            "events": events,
            "downloaded": [title_of(ctx) for ctx in downloaded],
            "remaining": dump_missing(remaining),
            "contexts_after": [
                [title_of(ctx), list(ctx.meta_info.episode_list), bool(ctx.confirmed_full_coverage),
                 sorted(ctx.allowed_episodes) if ctx.allowed_episodes is not None else None]
                for ctx in final_contexts],
        })
    return {"video_extensions": list(video_exts), "scenarios": results}


def _child_existence(_input: dict[str, Any]) -> dict[str, Any]:
    from types import SimpleNamespace  # noqa: PLC0415

    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    import app.chain.download.existence as existence  # noqa: PLC0415
    from app.application.mediaserver import MediaServerQueryError  # noqa: PLC0415
    from app.chain.download import DownloadChain  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.schemas.mediaserver import ExistMediaInfo, NotExistMediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    def media_info(spec: dict[str, Any] | None) -> MediaInfo | None:
        if spec is None:
            return None
        data = dict(spec)
        data["type"] = MediaType(data["type"])
        if "seasons" in data:
            data["seasons"] = {int(k): v for k, v in data["seasons"].items()}
        return MediaInfo(**data)

    def dump_missing(value: dict[str, dict[int, NotExistMediaInfo]]) -> Any:
        return [[key, [[season, {"season": info.season, "episodes": sorted(info.episodes or []),
                                 "total_episode": info.total_episode, "start_episode": info.start_episode,
                                 "require_complete_coverage": bool(info.require_complete_coverage)}]
                       for season, info in seasons.items()]]
                for key, seasons in value.items()]

    results = []
    for scenario in _existence_scenarios():
        events: list[Any] = []
        servers = scenario.get("servers", [])
        existence.get_mediaserver_configs = lambda servers=servers: [SimpleNamespace(name=s) for s in servers]

        recognized = scenario.get("recognized")

        class FakeMediaChain:
            def recognize_media(self, mtype: Any = None, media_source: Any = None, media_id: Any = None,
                                episode_group: Any = None, events=events, recognized=recognized, **_: Any) -> Any:
                events.append(["recognize", mtype.value if mtype else None,
                               str(media_source) if media_source else None, media_id, episode_group])
                return media_info(recognized)

        existence.MediaChain = FakeMediaChain
        chain = object.__new__(DownloadChain)
        items = scenario.get("items", {})

        def get_item_id(items=items, events=events, **query: Any) -> Any:
            server = query.get("server")
            events.append(["item", server, query.get("mtype"), query.get("title"), query.get("year"),
                           str(query["media_source"]) if query.get("media_source") else None,
                           query.get("media_id"), query.get("season")])
            return items.get(server or "")

        chain.media_server_repository = SimpleNamespace(get_item_id=get_item_id)
        exists = scenario.get("exists", {})

        def media_exists(mediainfo: Any, itemid: Any = None, server: Any = None, *, query: Any = None,
                         raise_on_query_failure: bool = False, exists=exists, events=events) -> Any:
            events.append(["exists", server, itemid, raise_on_query_failure, mediainfo.title])
            answer = exists.get(server or "")
            if answer == "fail":
                if raise_on_query_failure:
                    raise MediaServerQueryError(f"{server} 查询失败")
                return None
            if answer is None:
                return None
            return ExistMediaInfo(type=mediainfo.type,
                                  seasons={int(k): v for k, v in answer["seasons"].items()})

        chain.media_exists = media_exists
        initial = scenario.get("no_exists")
        no_exists = ({key: {int(s): NotExistMediaInfo(**info) for s, info in seasons.items()}
                      for key, seasons in initial.items()} if initial else None)
        totals = {int(k): v for k, v in scenario.get("totals", {}).items()}
        try:
            exists_flag, missing = chain.get_no_exists_info(
                MetaInfo(scenario["meta"]), media_info(scenario["media"]), no_exists, totals,
                totals_are_episode_numbers=scenario.get("totals_are_episode_numbers", False),
                raise_on_query_failure=scenario.get("raise_on_query_failure", False))
            result: dict[str, Any] = {"exists": exists_flag, "no_exists": dump_missing(missing)}
        except MediaServerQueryError as error:
            result = {"error": str(error)}
        results.append({**scenario, "events": events, "result": result})
    return {"scenarios": results}


CHILDREN = {"batch": _child_batch, "existence": _child_existence}


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpbatch-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": "UTC", "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input="{}", env=env, cwd=tmp, capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    return {
        "generator": GENERATOR,
        "git": {"sha": _git(python_repo, "rev-parse", "HEAD"),
                "dirty": bool(_git(python_repo, "status", "--porcelain"))},
        "python": ".".join(map(str, sys.version_info[:3])),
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
        sys.path.insert(0, python_repo)
        sys.stdin.read()
        result = CHILDREN[args.child]({})
        # 日志会写到标准输出；最后一行只放 ASCII JSON。
        sys.stdout = sys.__stdout__
        print(json.dumps(result))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    batch = _run_child("batch", python_repo)
    existence = _run_child("existence", python_repo)
    _write(output / "batch.json", {
        "meta": _meta(python_repo, {"count": len(batch["scenarios"]),
                                    "submits": sum(1 for s in batch["scenarios"] for e in s["events"]
                                                   if e[0] == "submit")}),
        **batch})
    _write(output / "existence.json", {
        "meta": _meta(python_repo, {"count": len(existence["scenarios"])}), **existence})
    print(f"批量 {len(batch['scenarios'])} 个场景、缺集 {len(existence['scenarios'])} 个场景已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
