#!/usr/bin/env python3
"""
从 Python 版导出资源排序与种子纯规则契约（工单 #33）。

在隔离的 Python 环境中运行，只读 Python 仓，不连数据库、不碰真实实例：

    /path/to/venv/bin/python scripts/export_sort_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/sort

输出：
- ``cases.json``：覆盖 ``TorrentHelper.sort_torrents``、``TorrentHelper.sort_group_torrents``、
  ``TorrentInfo.get_free_string``、``TorrentInfo.pub_minutes``（固定本地时钟）与
  ``TorrentHelper.match_season_episodes`` 的完整输入与真实 Python 输出。
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_sort_contract.py"
FIXED_NOW = "2026-12-07 12:00:00"


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        text=True,
    ).strip()
    dirty = bool(
        subprocess.check_output(
            ["git", "-C", str(repo), "status", "--porcelain"],
            text=True,
        ).strip()
    )
    return {"sha": sha, "dirty": dirty}


def _export_in_isolated_worker(python_repo: Path) -> dict[str, Any]:
    worker_code = r'''
import datetime
import json
import sys
from types import SimpleNamespace

python_repo = sys.argv[1]
fixed_now_str = sys.argv[2]
sys.path.insert(0, python_repo)

import app.application.torrent.download as dl_mod
import app.domain.context as ctx_mod
from app.domain.context import Context, MediaInfo, TorrentInfo
from app.domain.meta.metabase import MetaBase
from app.schemas.types import MediaType, SystemConfigKey

FIXED_NOW = datetime.datetime.strptime(fixed_now_str, "%Y-%m-%d %H:%M:%S")


class _FrozenDateTime(datetime.datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED_NOW if tz is None else FIXED_NOW.replace(tzinfo=tz)


ctx_mod.datetime = _FrozenDateTime


def _make_meta(spec):
    if spec is None:
        return None
    meta = MetaBase("")
    meta.type = MediaType(spec.get("type", "未知"))
    meta.cn_name = spec.get("cn_name")
    meta.en_name = spec.get("en_name")
    meta.begin_season = spec.get("begin_season")
    meta.end_season = spec.get("end_season")
    meta.begin_episode = spec.get("begin_episode")
    meta.end_episode = spec.get("end_episode")
    if spec.get("explicit_episodes") is not None:
        meta.set_episode_list(spec["explicit_episodes"])
    return meta


def _make_media(spec):
    if spec is None:
        return None
    media = MediaInfo()
    media.title = spec.get("title")
    media.year = spec.get("year")
    if spec.get("type") is not None:
        media.type = MediaType(spec["type"])
    return media


def _make_torrent(spec):
    if spec is None:
        return None
    return TorrentInfo(
        site_name=spec.get("site_name"),
        site_order=spec.get("site_order", 0),
        title=spec.get("title"),
        description=spec.get("description"),
        seeders=spec.get("seeders", 0),
        pri_order=spec.get("pri_order", 0),
        uploadvolumefactor=spec.get("uploadvolumefactor"),
        downloadvolumefactor=spec.get("downloadvolumefactor"),
        pubdate=spec.get("pubdate"),
    )


def _run_sort_cases(cases):
    results = []
    for case in cases:
        priority_rule = case["priority_rule"]
        site_uploads = case["site_uploads"]

        class _FakeConfig:
            def get(self, key):
                if key == SystemConfigKey.TorrentsPriority:
                    return priority_rule
                return None

        class _FakeSiteService:
            def userdata_latest_sync(self):
                return [
                    SimpleNamespace(name=name, upload=upload)
                    for name, upload in site_uploads.items()
                ]

        dl_mod.get_configured_system_config = lambda: _FakeConfig()
        dl_mod.get_configured_site_query_service = lambda: _FakeSiteService()

        contexts = []
        id_map = {}
        for item in case["items"]:
            ctx = Context(
                meta_info=_make_meta(item.get("meta")),
                media_info=_make_media(item.get("media")),
                torrent_info=_make_torrent(item.get("torrent")),
            )
            contexts.append(ctx)
            id_map[id(ctx)] = item["id"]

        sorted_list = dl_mod.TorrentHelper.sort_torrents(contexts)
        grouped_list = dl_mod.TorrentHelper().sort_group_torrents(contexts)
        results.append({
            "name": case["name"],
            "priority_rule": priority_rule,
            "site_uploads": site_uploads,
            "items": case["items"],
            "sorted_ids": [id_map[id(ctx)] for ctx in sorted_list],
            "grouped_ids": [id_map[id(ctx)] for ctx in grouped_list],
        })
    return results


sort_cases = [
    {
        "name": "empty-list",
        "priority_rule": None,
        "site_uploads": {},
        "items": [],
    },
    {
        "name": "default-priority-torrent-upload-seeder",
        "priority_rule": None,
        "site_uploads": {"SiteA": 1000, "SiteB": 5000, "SiteC": 5000},
        "items": [
            {
                "id": "a",
                "media": {"title": "Dune", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Dune"},
                "torrent": {"site_name": "SiteA", "pri_order": 99, "seeders": 200, "site_order": 1},
            },
            {
                "id": "b",
                "media": {"title": "Dune", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Dune"},
                "torrent": {"site_name": "SiteB", "pri_order": 100, "seeders": 10, "site_order": 5},
            },
            {
                "id": "c",
                "media": {"title": "Dune", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Dune"},
                "torrent": {"site_name": "SiteC", "pri_order": 100, "seeders": 50, "site_order": 9},
            },
            {
                "id": "d",
                "media": {"title": "Dune", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Dune"},
                "torrent": {"site_name": "SiteA", "pri_order": 100, "seeders": 999, "site_order": 1},
            },
        ],
    },
    {
        "name": "site-order-priority-and-missing-upload",
        "priority_rule": ["site", "torrent", "seeder", "upload"],
        "site_uploads": {"HighUpload": 99999999999999},
        "items": [
            {
                "id": "site10",
                "media": {"title": "Show", "year": "2025", "type": "电视剧"},
                "meta": {"type": "电视剧", "en_name": "Show", "begin_season": 1, "begin_episode": 1},
                "torrent": {"site_name": "HighUpload", "site_order": 10, "pri_order": 100, "seeders": 50},
            },
            {
                "id": "site1",
                "media": {"title": "Show", "year": "2025", "type": "电视剧"},
                "meta": {"type": "电视剧", "en_name": "Show", "begin_season": 1, "begin_episode": 1},
                "torrent": {"site_name": "UnknownSite", "site_order": 1, "pri_order": 90, "seeders": 1},
            },
            {
                "id": "site0",
                "media": {"title": "Show", "year": "2025", "type": "电视剧"},
                "meta": {"type": "电视剧", "en_name": "Show", "begin_season": 1, "begin_episode": 1},
                "torrent": {"site_name": "ZeroSite", "site_order": 0, "pri_order": 80, "seeders": 1},
            },
        ],
    },
    {
        "name": "season-episode-pack-vs-multi-vs-single",
        "priority_rule": ["torrent"],
        "site_uploads": {},
        "items": [
            {
                "id": "s01-e01",
                "media": {"title": "三体", "year": "2023", "type": "电视剧"},
                "meta": {"type": "电视剧", "cn_name": "三体", "begin_season": 1, "begin_episode": 1},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "s01-e01-e12",
                "media": {"title": "三体", "year": "2023", "type": "电视剧"},
                "meta": {"type": "电视剧", "cn_name": "三体", "begin_season": 1, "begin_episode": 1, "end_episode": 12},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "s01-pack",
                "media": {"title": "三体", "year": "2023", "type": "电视剧"},
                "meta": {"type": "电视剧", "cn_name": "三体", "begin_season": 1},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "s01-s02-pack",
                "media": {"title": "三体", "year": "2023", "type": "电视剧"},
                "meta": {"type": "电视剧", "cn_name": "三体", "begin_season": 1, "end_season": 2},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "s01-explicit-3eps",
                "media": {"title": "三体", "year": "2023", "type": "电视剧"},
                "meta": {"type": "电视剧", "cn_name": "三体", "begin_season": 1, "explicit_episodes": [1, 3, 5]},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
        ],
    },
    {
        "name": "stability-on-identical-keys",
        "priority_rule": ["torrent", "seeder"],
        "site_uploads": {},
        "items": [
            {
                "id": "first",
                "media": {"title": "Same", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Same"},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "second",
                "media": {"title": "Same", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Same"},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
            {
                "id": "third",
                "media": {"title": "Same", "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Same"},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 10},
            },
        ],
    },
    {
        "name": "multibyte-and-long-title-ljust-200-chars",
        "priority_rule": ["seeder"],
        "site_uploads": {},
        "items": [
            {
                "id": "cn-short",
                "media": {"title": "流浪地球", "year": "2023", "type": "电影"},
                "meta": {"type": "电影", "cn_name": "流浪地球"},
                "torrent": {"site_name": "S", "seeders": 10},
            },
            {
                "id": "cn-same-high-seed",
                "media": {"title": "流浪地球", "year": "2023", "type": "电影"},
                "meta": {"type": "电影", "cn_name": "流浪地球"},
                "torrent": {"site_name": "S", "seeders": 99},
            },
            {
                "id": "en-title",
                "media": {"title": "Avatar", "year": "2022", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Avatar"},
                "torrent": {"site_name": "S", "seeders": 500},
            },
            {
                "id": "long-over-200",
                "media": {"title": "A" * 205, "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "A" * 205},
                "torrent": {"site_name": "S", "seeders": 5},
            },
        ],
    },
    {
        "name": "missing-media-meta-and-group-dedup",
        "priority_rule": ["unknown_rule", "torrent", "seeder"],
        "site_uploads": {},
        "items": [
            {
                "id": "no-media-fallback-meta",
                "media": None,
                "meta": {"type": "电影", "en_name": "Beta"},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 5},
            },
            {
                "id": "media-none-title",
                "media": {"title": None, "year": "2024", "type": "电影"},
                "meta": {"type": "电影", "en_name": "Gamma"},
                "torrent": {"site_name": "S", "pri_order": 99, "seeders": 50},
            },
            {
                "id": "no-meta-skip-in-group",
                "media": {"title": "Alpha", "year": "2024", "type": "电影"},
                "meta": None,
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 100},
            },
            {
                "id": "movie-no-year-1",
                "media": {"title": "Solo", "year": None, "type": "电影"},
                "meta": {"type": "电影", "en_name": "Solo"},
                "torrent": {"site_name": "S", "pri_order": 98, "seeders": 10},
            },
            {
                "id": "movie-no-year-2",
                "media": {"title": "Solo", "year": None, "type": "电影"},
                "meta": {"type": "电影", "en_name": "Solo"},
                "torrent": {"site_name": "S", "pri_order": 100, "seeders": 20},
            },
            {
                "id": "tv-same-name-s01e01",
                "media": {"title": "Solo", "year": None, "type": "电视剧"},
                "meta": {"type": "电视剧", "en_name": "Solo", "begin_season": 1, "begin_episode": 1},
                "torrent": {"site_name": "S", "pri_order": 95, "seeders": 30},
            },
            {
                "id": "tv-same-name-s01e02",
                "media": {"title": "Solo", "year": None, "type": "电视剧"},
                "meta": {"type": "电视剧", "en_name": "Solo", "begin_season": 1, "begin_episode": 2},
                "torrent": {"site_name": "S", "pri_order": 95, "seeders": 10},
            },
        ],
    },
]

free_string_inputs = [
    [None, None],
    [1.0, None],
    [None, 0.0],
    [1.0, 1.0],
    [1.0, 0.0],
    [2.0, 1.0],
    [4.0, 1.0],
    [2.0, 0.0],
    [4.0, 0.0],
    [1.0, 0.5],
    [2.0, 0.5],
    [1.0, 0.7],
    [1.0, 0.3],
    [1.0, 0.75],
    [1.0, 0.25],
    [1.0, 0.499],
    [2.004, 0.0],
    [3.0, 0.0],
    [0.0, 0.0],
]
free_string_cases = [
    {
        "upload": up,
        "download": down,
        "result": TorrentInfo.get_free_string(up, down),
    }
    for up, down in free_string_inputs
]

pub_minutes_inputs = [
    None,
    "",
    "invalid-date",
    "2026-12-07 12:00:00",
    "2026-12-07 11:59:01",
    "2026-12-07 11:59:00",
    "2026-12-07 11:29:15",
    "2026-12-06 12:00:00",
    "2026-12-07 12:00:30",
    "2026-12-07 12:01:00",
    "2026-12-07 12:01:01",
]
pub_minutes_cases = [
    {
        "pubdate": pubdate,
        "now": fixed_now_str,
        "result": float(TorrentInfo(pubdate=pubdate).pub_minutes()),
    }
    for pubdate in pub_minutes_inputs
]

match_se_inputs = [
    {
        "name": "no-season-defaults-s01-whole-season-match",
        "meta": {"type": "电影"},
        "season_episodes": {"1": [1, 2, 3]},
    },
    {
        "name": "no-season-defaults-s01-not-needed",
        "meta": {"type": "电影"},
        "season_episodes": {"2": [1, 2]},
    },
    {
        "name": "single-season-pack-matches-needed-season",
        "meta": {"type": "电视剧", "begin_season": 2},
        "season_episodes": {"2": [5, 6]},
    },
    {
        "name": "single-season-single-episode-hit",
        "meta": {"type": "电视剧", "begin_season": 2, "begin_episode": 5},
        "season_episodes": {"2": [5, 6]},
    },
    {
        "name": "single-season-single-episode-miss",
        "meta": {"type": "电视剧", "begin_season": 2, "begin_episode": 4},
        "season_episodes": {"2": [5, 6]},
    },
    {
        "name": "single-season-multi-episode-partial-overlap",
        "meta": {"type": "电视剧", "begin_season": 1, "begin_episode": 1, "end_episode": 5},
        "season_episodes": {"1": [5, 6, 7]},
    },
    {
        "name": "single-season-multi-episode-disjoint",
        "meta": {"type": "电视剧", "begin_season": 1, "begin_episode": 1, "end_episode": 4},
        "season_episodes": {"1": [5, 6, 7]},
    },
    {
        "name": "single-season-empty-needed-episodes-allows-any",
        "meta": {"type": "电视剧", "begin_season": 1, "begin_episode": 9},
        "season_episodes": {"1": []},
    },
    {
        "name": "multi-season-subset-passes-without-episode-filter",
        "meta": {"type": "电视剧", "begin_season": 1, "end_season": 2, "begin_episode": 99},
        "season_episodes": {"1": [1], "2": [1]},
    },
    {
        "name": "multi-season-superset-fails",
        "meta": {"type": "电视剧", "begin_season": 1, "end_season": 3},
        "season_episodes": {"1": [1], "2": [1]},
    },
    {
        "name": "discrete-episodes-overlap-gap",
        "meta": {"type": "电视剧", "begin_season": 1, "explicit_episodes": [1, 3, 5]},
        "season_episodes": {"1": [2, 4]},
    },
    {
        "name": "discrete-episodes-hit",
        "meta": {"type": "电视剧", "begin_season": 1, "explicit_episodes": [1, 3, 5]},
        "season_episodes": {"1": [3]},
    },
    {
        "name": "empty-season-episodes-map-rejects",
        "meta": {"type": "电视剧", "begin_season": 1},
        "season_episodes": {},
    },
]
match_se_cases = []
for case in match_se_inputs:
    meta = _make_meta(case["meta"])
    se_map = {int(k): v for k, v in case["season_episodes"].items()}
    matched = dl_mod.TorrentHelper.match_season_episodes(
        TorrentInfo(site_name="TestSite", title="TestTitle"),
        meta,
        se_map,
    )
    match_se_cases.append({
        "name": case["name"],
        "meta": case["meta"],
        "season_episodes": case["season_episodes"],
        "matched": matched,
    })

output = {
    "sort_cases": _run_sort_cases(sort_cases),
    "free_string_cases": free_string_cases,
    "pub_minutes_cases": pub_minutes_cases,
    "match_season_episodes_cases": match_se_cases,
    "python_version": ".".join(str(x) for x in sys.version_info[:3]),
}
print(json.dumps(output, ensure_ascii=False, sort_keys=True))
'''
    with tempfile.TemporaryDirectory(prefix="mp-sort-export-") as cfg_dir:
        env = {
            "PATH": "/usr/bin:/bin",
            "CONFIG_DIR": cfg_dir,
            "TZ": "Asia/Shanghai",
            "PYTHONUTF8": "1",
        }
        proc = subprocess.run(
            [sys.executable, "-I", "-c", worker_code, str(python_repo), FIXED_NOW],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"隔离导出失败 (code={proc.returncode}):\nstdout={proc.stdout}\nstderr={proc.stderr}"
            )
        # 跳过可能由 Python 侧 print 输出的非 JSON 日志行，取最后一行 JSON。
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        return json.loads(lines[-1])


def main() -> int:
    parser = argparse.ArgumentParser(description="导出资源排序与种子纯规则契约")
    parser.add_argument("--python-repo", required=True, type=Path, help="只读 Python 仓路径")
    parser.add_argument("--output-dir", required=True, type=Path, help="输出目录（如 contracts/sort）")
    args = parser.parse_args()

    python_repo = args.python_repo.resolve()
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    exported = _export_in_isolated_worker(python_repo)
    document = {
        "meta": {
            "corpus": "sort",
            "generator": GENERATOR,
            "schema_version": 1,
            "git": _git_provenance(python_repo),
            "python": exported["python_version"],
            "fixed_now": FIXED_NOW,
            "counts": {
                "sort_cases": len(exported["sort_cases"]),
                "free_string_cases": len(exported["free_string_cases"]),
                "pub_minutes_cases": len(exported["pub_minutes_cases"]),
                "match_season_episodes_cases": len(exported["match_season_episodes_cases"]),
            },
        },
        "sort_cases": exported["sort_cases"],
        "free_string_cases": exported["free_string_cases"],
        "pub_minutes_cases": exported["pub_minutes_cases"],
        "match_season_episodes_cases": exported["match_season_episodes_cases"],
    }

    target = output_dir / "cases.json"
    target.write_text(
        json.dumps(document, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(f"已导出 {target}：{document['meta']['counts']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
