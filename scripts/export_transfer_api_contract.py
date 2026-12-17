#!/usr/bin/env python3
"""
从 Python 版导出整理剩余接口契约（工单 #51：手动整理、目的路径、集数定位推荐与完整整理队列）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_api_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer_api \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t51

输出：

- ``anitopy.json``：集数定位推荐使用的 ``anitopy.parse`` 对真实文件名与按固定种子拼接的文件名的解析结果
  （抛出异常记为 ``<error>``，超过一秒不返回记为 ``<hang>``：anitopy 在部分输入上死循环）。
- ``recommend.json``：``EpisodeFormatRuleHelper.recommend`` 对规则表与样本文件（文件名、大小）的推荐结果，
  规则表先经 ``TransferChain._get_episode_format_rules`` 校验与排序；结果按 ``EpisodeFormatRecommendData`` 转储。
- ``api.json``：用 ``TestClient`` 在临时目录树与一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上
  调用 ``app/api/endpoints/transfer.py`` 的 ``POST /transfer/manual``（后台与预览）、
  ``POST /transfer/manual/target-path``、``POST /transfer/episode-format/recommend`` 与 ``GET /transfer/queue``，
  记录请求与响应、每组场景执行后的整理记录表与目录树（每组场景重建目录树、重置整理记录）。``put_to_queue``
  替换为记录器（记录送入整理队列的任务的规划输入投影与请求参数并接收）；按来源与编号的识别返回固定结果并
  记录参数，按元数据识别返回空，TMDB 辅助信息原样返回、分集为空，图片补全为空操作；预览在进程内规划，模块
  分发只到文件管理模块（无插件、链式事件无处理器）；磁盘拓扑与接口、链路配置快照按生产组合根登记。前台
  非预览整理（实际转移文件）不在契约内，由 Rust 侧端到端测试覆盖。

临时根目录写为 ``<root>``，文件项中随文件系统变化的字段（ctime、inode、目录大小）写为占位符，源文件修改时间
固定。每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），一次性库名随机、用完即删。
"""

from __future__ import annotations

import argparse
import json
import os
import random
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit, urlunsplit

GENERATOR = "scripts/export_transfer_api_contract.py"
SCRIPTS = Path(__file__).resolve().parent
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
HOSTNAME = "contract-host"
R = "<root>"
TREE_MTIME = 1767225600
MB = 1024 * 1024
STORAGES = [{"type": "local", "name": "本地存储"}]
ANITOPY_SEED = 51
ANITOPY_FUZZ = 1200
RECOMMEND_SEED = 5151
RECOMMEND_SYNTHETIC = 160

# ---------------------------------------------------------------------------
# anitopy
# ---------------------------------------------------------------------------
ANITOPY_NAMES = [
    "[HorribleSubs] Boku no Hero Academia - 73 [1080p].mkv",
    "[Grp] Anime - 05 [1080p].mkv",
    "[Grp] Anime - SP [1080p].mkv",
    "[Sakurato] Spy x Family [01][AVC-8bit 1080p AAC][CHS].mp4",
    "[LoliHouse] Kimetsu no Yaiba - 01 [WebRip 1080p HEVC-10bit AAC].mkv",
    "Show.S01E01.1080p.WEB-DL.x264.mkv",
    "Show.S01E01-E02.1080p.mkv",
    "Show.2024.S02E10.2160p.mkv",
    "[ANi] 葬送的芙莉蓮 - 05 [1080P][Baha][WEB-DL][AAC AVC][CHT].mp4",
    "[Nekomoe kissaten][Sousou no Frieren][05][1080p][JPSC].mp4",
    "[VCB-Studio] Fate Zero [01][Ma10p_1080p][x265_flac].mkv",
    "[VCB-Studio] Fate Zero [01][Ma10p_1080p][x265_flac].sc.ass",
    "[DMG&VCB-Studio] Toradora! [12][Hi10p_1080p][x264_flac].mkv",
    "Toradora! EP01 [BD 1080p].mkv",
    "Toradora! #03 [BD].mkv",
    "[SubGroup] Title 2nd Season - 01v2 [720p].mkv",
    "[SubGroup] Title S2 - 03 [720p].mkv",
    "Title.第01集.1080p.mp4",
    "某剧 第12话 1080p.mkv",
    "[Erai-raws] One Piece - 1050 [1080p][Multiple Subtitle].mkv",
    "[Moozzi2] Gintama - 001 (BD 1920x1080 x.264 Flac).mkv",
    "Gintama.Ep.100.mkv",
    "The.Office.US.S05E14-15.720p.mkv",
    "[Lilith-Raws] Overlord IV - 13 [Baha][WEB-DL][1080p][AVC AAC][CHT][MP4].mp4",
    "[Grp] Title - 01-02 [BD].mkv",
    "[Grp] Title Vol.2 - 05.mkv",
    "[Grp] Title (2019) - 07 [ABCD1234].mkv",
    "[Grp] Title - NCOP [1080p].mkv",
    "[Grp] Title - OVA2 [1080p].mkv",
    "[Grp] Title Movie 2 [1080p].mkv",
    "[Grp] Title - 5.5 [720p].mkv",
    "[Grp] Title - 1x05 [720p].mkv",
    "[Grp] Title - 12a.mkv",
    "[Grp] 第5話 [1080p].mkv",
    "Title - Episode 7 - Subtitle.mkv",
    "[Grp] Title - 01 (Dual Audio) [BD 1080p].mkv",
    "[Grp] Title S01E05 [1080p].mkv",
    "[Grp] Title_-_08_[720p].mkv",
    "[Grp].Title.-.09.[720p].mkv",
    "[Grp] Title - 13 END [1080p].mkv",
    "[Grp] Title - 13 Final [1080p].mkv",
    "Title 1080p.mkv",
    "[Grp] 2050 - 01.mkv",
    "[Grp] 1999 - 01.mkv",
    "[Grp] Title - 99999999999999999999.mkv",
    "[Grp] Title - ０１.mkv",
    "",
    "[]",
    "....mkv",
    "[G] Title 01 -.mkv",
]
ANITOPY_ATOMS = [
    "[", "]", "(", ")", "{", "}", "【", "】", "「", "」", "（", "）", " ", "_", ".", "&", "+", ",", "|", "-", "–", "~",
    "#", "01", "02", "12", "13", "1", "2", "05", "073", "1080p", "720p", "480", "1080", "2019", "1999", "2050",
    "1899", "1900", "S01", "S2", "E01", "E05", "EP", "Ep", "ep01", "S01E01", "S01E01-E02", "1x05", "01-02", "01v2",
    "3v1", "5.5", "12a", "#3", "第", "話", "第5話", "集", "Season", "2nd", "Second", "OVA", "OVA2", "ED", "NCOP", "SP",
    "SP1", "Movie", "Part", "of", "v2", "V3", "Vol", "Vol.1", "Vol 2", "Volume", "mkv", "mp4", "ass", "ABCD1234",
    "deadbeef", "Dual Audio", "H.264", "h264", "x264", "BDRip", "Blu-Ray", "HEVC", "10bit", "AAC", "FLAC", "CHS",
    "Anime", "Title", "Show", "The", "Grp", "字幕组", "动画", "café", "ﬁ", "Ⅻ", "²", "①", "١٢", "é", "ß", "TV",
    "Movie 2", "END", "Final", "Batch", "ita", "eng", "1st", " - ", " x ", "S01-S02E01", "S1-2", "e1", "s1e1",
    "99999999999999999999", "０１", "Specials", "BD", "raw",
]
ANITOPY_SUFFIXES = [".mkv", ".mp4", ".ass", ".srt", ".avi", "", ".txt", ".MKV", ".zip"]


def anitopy_names() -> list[str]:
    """真实文件名与按固定种子拼接的文件名（去重后按码点排序）。"""
    rng = random.Random(ANITOPY_SEED)
    names = set(ANITOPY_NAMES)
    while len(names) < len(ANITOPY_NAMES) + ANITOPY_FUZZ:
        text = "".join(rng.choice(ANITOPY_ATOMS) for _ in range(rng.randint(1, 12)))
        if rng.random() < 0.5:
            text += rng.choice(ANITOPY_SUFFIXES)
        names.add(text)
    return sorted(names)


# ---------------------------------------------------------------------------
# 集数定位推荐（单元）
# ---------------------------------------------------------------------------
def _files(names: list[str], size: int = 200 * MB) -> list[dict[str, Any]]:
    return [{"name": name, "size": size} for name in names]


RULE_ANIME = {"name": "字幕组", "enabled": True, "order": 1,
              "pattern": r"^\[(?P<group>[^\]]+)\] (?P<title>.+?) - (?P<ep>\d{2}) \[", "min_file_size_mb": 0}
RULE_BRACKET = {"name": "方括号", "enabled": True, "order": 0,
                "pattern": r"\[(?P<ep>\d{2})\]", "min_file_size_mb": 150}
RULE_DISABLED = {"name": "停用", "enabled": False, "order": -1, "pattern": r"(?P<ep>\d+)"}
RULE_BROKEN = {"name": "无效", "enabled": True, "order": 2, "pattern": r"(?P<ep>\d+"}
RULE_NO_GROUP = {"name": "无集数组", "enabled": True, "order": 3, "pattern": r"\d+"}

RECOMMEND_CASES: list[dict[str, Any]] = [
    {"name": "empty", "rules": [], "files": []},
    {"name": "fansub_dash", "rules": [], "files": _files([
        "[Grp] Anime - 01 [1080p].mkv", "[Grp] Anime - 02 [1080p].mkv", "[Grp] Anime - 03 [1080p].mkv"])},
    {"name": "fansub_brackets", "rules": [], "files": _files([
        "[Sakurato] Spy x Family [01][AVC-8bit 1080p AAC][CHS].mp4",
        "[Sakurato] Spy x Family [02][AVC-8bit 1080p AAC][CHS].mp4",
        "[Sakurato] Spy x Family [03][AVC-8bit 1080p AAC][CHS].mp4"])},
    {"name": "season_episode", "rules": [], "files": _files([
        "Show.S01E01.1080p.WEB-DL.x264.mkv", "Show.S01E02.1080p.WEB-DL.x264.mkv", "Show.S01E03.1080p.WEB-DL.x264.mkv"])},
    {"name": "cjk_episode", "rules": [], "files": _files(["某剧 第01集 1080p.mp4", "某剧 第02集 1080p.mp4"])},
    {"name": "cjk_hua", "rules": [], "files": _files(["某番 第1话.mkv", "某番 第2话.mkv", "某番 第10话.mkv"])},
    {"name": "hash_episode", "rules": [], "files": _files(["Toradora! #01 [BD].mkv", "Toradora! #02 [BD].mkv"])},
    {"name": "ep_prefix", "rules": [], "files": _files(["Toradora! EP01 [BD 1080p].mkv", "Toradora! EP02 [BD 1080p].mkv"])},
    {"name": "with_specials", "rules": [], "files": _files([
        "[VCB-Studio] Fate Zero [01][Ma10p_1080p][x265_flac].mkv",
        "[VCB-Studio] Fate Zero [02][Ma10p_1080p][x265_flac].mkv",
        "[VCB-Studio] Fate Zero [NCOP][Ma10p_1080p][x265_flac].mkv",
        "[VCB-Studio] Fate Zero [SP01][Ma10p_1080p][x265_flac].mkv",
        "[VCB-Studio] Fate Zero [01][Ma10p_1080p][x265_flac].sc.ass",
        "[VCB-Studio] Fate Zero [02][Ma10p_1080p][x265_flac].mka"])},
    {"name": "small_files_relaxed", "rules": [], "files": _files([
        "[Grp] Anime - 01 [1080p].mkv", "[Grp] Anime - 02 [1080p].mkv"], size=10 * MB)},
    {"name": "variable_suffix", "rules": [], "files": _files([
        "[Grp] Title - 01 [ABCD1234].mkv", "[Grp] Title - 02 [DEADBEEF].mkv", "[Grp] Title - 03 [0123ABCD].mkv"])},
    {"name": "single_file", "rules": [], "files": _files(["[Grp] Title - 07 [1080p].mkv"])},
    {"name": "no_episode", "rules": [], "files": _files(["Movie.2026.1080p.mkv", "Movie.2026.1080p.chs.srt"])},
    {"name": "subtitles_only", "rules": [], "files": _files(["Show - 01.ass", "Show - 02.ass"], size=1000)},
    {"name": "mixed_titles", "rules": [], "files": _files([
        "[Grp] Anime - 01 [1080p].mkv", "[Other] Show - 05 [720p].mkv", "Something.S01E09.mkv"])},
    {"name": "versions", "rules": [], "files": _files([
        "[SubGroup] Title - 01v2 [720p].mkv", "[SubGroup] Title - 02 [720p].mkv", "[SubGroup] Title - 03v3 [720p].mkv"])},
    {"name": "episode_range", "rules": [], "files": _files(["Show.S01E01-E02.1080p.mkv", "Show.S01E03-E04.1080p.mkv"])},
    {"name": "rule_anime", "rules": [RULE_ANIME, RULE_DISABLED], "files": _files([
        "[Grp] Anime - 05 [1080p].mkv", "[Grp] Anime - 06 [1080p].mkv", "[Grp] Anime - SP [1080p].mkv"])},
    {"name": "rule_order_and_size", "rules": [RULE_ANIME, RULE_BRACKET], "files": _files([
        "[Grp] Anime - 05 [1080p][07].mkv", "[Grp] Anime - 06 [1080p][08].mkv"], size=100 * MB)},
    {"name": "rule_bracket_size_ok", "rules": [RULE_BRACKET], "files": _files([
        "Title [01][1080p].mkv", "Title [02][1080p].mkv"], size=200 * MB)},
    {"name": "rule_no_match_falls_back", "rules": [RULE_ANIME], "files": _files([
        "Show.S01E01.1080p.mkv", "Show.S01E02.1080p.mkv"])},
    {"name": "rule_invalid", "rules": [RULE_BROKEN, RULE_NO_GROUP, "x", {"name": "缺模式"}],
     "files": _files(["[Grp] Anime - 05 [1080p].mkv"])},
    {"name": "rule_only_empty", "rules": [RULE_ANIME], "files": []},
]

SYNTH_TEMPLATES = [
    "[{grp}] {title} - {ep:02d} [{res}].mkv",
    "[{grp}] {title} - {ep:02d}v2 [{res}].mkv",
    "[{grp}][{title}][{ep:02d}][{res}][CHS].mp4",
    "[{grp}] {title} [{ep:02d}][{res}].mkv",
    "{title}.S{season:02d}E{ep:02d}.{res}.WEB-DL.x264.mkv",
    "{title} S{season:02d}E{ep:02d} {res}.mkv",
    "{title} 第{ep:02d}集 {res}.mp4",
    "{title} 第{ep}话.mkv",
    "{title} EP{ep:02d} [{res}].mkv",
    "{title} #{ep:02d} [{res}].mkv",
    "{title} - {ep:03d} ({res}).mkv",
    "{title}.Ep.{ep}.mkv",
    "[{grp}] {title} - {ep:02d} [{res}][{crc}].mkv",
    "{title}.{year}.E{ep:02d}.{res}.mkv",
    "【{grp}】{title}【{ep:02d}】【{res}】.mp4",
]
SYNTH_TITLES = ["Anime", "Spy x Family", "Kimetsu no Yaiba", "葬送的芙莉莲", "Title 2nd Season", "One Piece", "Show",
                "Overlord IV", "86", "Re Zero", "某剧"]
SYNTH_GROUPS = ["Grp", "LoliHouse", "ANi", "Sakurato", "VCB-Studio", "字幕组"]
SYNTH_RES = ["1080p", "720p", "2160p", "1080P"]
SYNTH_EXTRAS = ["{title} - NCOP [{res}].mkv", "[{grp}] {title} - SP [{res}].mkv", "{title} - {ep:02d}.ass",
                "{title} - {ep:02d}.chs.srt", "{title} - {ep:02d}.mka", "[{grp}] {title} [OVA][{res}].mkv",
                "readme.txt", "{title} - PV.mkv"]


def recommend_cases() -> list[dict[str, Any]]:
    """手写样例与按固定种子生成的样本集。"""
    rng = random.Random(RECOMMEND_SEED)
    cases = list(RECOMMEND_CASES)
    for index in range(RECOMMEND_SYNTHETIC):
        template = rng.choice(SYNTH_TEMPLATES)
        values = {"grp": rng.choice(SYNTH_GROUPS), "title": rng.choice(SYNTH_TITLES), "res": rng.choice(SYNTH_RES),
                  "season": rng.randint(1, 3), "year": rng.choice([2019, 2024])}
        start = rng.randint(1, 30)
        count = rng.randint(1, 6)
        files = []
        for ep in range(start, start + count):
            crc = "".join(rng.choice("0123456789ABCDEF") for _ in range(8))
            size = rng.choice([50 * MB, 200 * MB, 800 * MB])
            files.append({"name": template.format(ep=ep, crc=crc, **values), "size": size})
        for _ in range(rng.randint(0, 2)):
            extra = rng.choice(SYNTH_EXTRAS)
            files.append({"name": extra.format(ep=start, **values), "size": rng.choice([1000, 200 * MB])})
        rng.shuffle(files)
        rules: list[Any] = []
        if rng.random() < 0.15:
            rules = [rng.choice([RULE_ANIME, RULE_BRACKET])]
        cases.append({"name": f"synthetic_{index:03d}", "rules": rules, "files": files})
    return cases


# ---------------------------------------------------------------------------
# 接口场景（路径相对临时根目录；大小单位字节）
# ---------------------------------------------------------------------------
TREE: list[dict[str, Any]] = [
    {"path": "downloads/Movie.2026.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Movie.2026.1080p.chs.srt", "size": 100},
    {"path": "downloads/Movie.2026.1080p.jpg", "size": 100},
    {"path": "downloads/Show.S01/Show.S01E01.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Show.S01/Show.S01E02.1080p.mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 01 [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 02 [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 03 [1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Anime/[Grp] Anime - 01 [1080p].chs.ass", "size": 100},
    {"path": "downloads/Anime/.hidden.mkv", "size": 2 * MB},
    {"path": "downloads/Rule/Rule Show [01][1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Rule/Rule Show [02][1080p].mkv", "size": 2 * MB},
    {"path": "downloads/Empty/readme.txt", "size": 10},
    {"path": "other/Other.2020.1080p.mkv", "size": 2 * MB},
    {"path": "unsorted/Loose.2021.mkv", "size": 2 * MB},
    {"path": "library/.keep", "size": 0},
    {"path": "library2/Other (2020)/Other.mkv", "size": 1},
]


def _directories(root: str) -> list[dict[str, Any]]:
    base = {"media_type": "", "media_category": "", "download_type_folder": False,
            "download_category_folder": False, "overwrite_mode": "never", "renaming": True, "notify": False}
    return [
        {**base, "name": "默认", "storage": "local", "download_path": f"{root}/downloads", "priority": 0,
         "monitor_type": "downloader", "transfer_type": "copy", "library_path": f"{root}/library",
         "library_storage": "local", "scraping": True, "library_type_folder": True,
         "library_category_folder": False},
        {**base, "name": "备用", "storage": "local", "download_path": f"{root}/other", "priority": 1,
         "monitor_type": "monitor", "transfer_type": "move", "library_path": f"{root}/library2/",
         "library_storage": "local", "scraping": False, "library_type_folder": False,
         "library_category_folder": True},
        {**base, "name": "未整理", "storage": "local", "download_path": f"{root}/unsorted", "priority": 2,
         "monitor_type": None, "transfer_type": "link", "library_path": f"{root}/library3",
         "library_storage": "local", "scraping": False, "library_type_folder": False,
         "library_category_folder": False},
    ]


RULE_TABLE = [{"name": "规则目录", "enabled": True, "order": 0,
               "pattern": r"^Rule Show \[(?P<ep>\d{2})\]", "min_file_size_mb": 0}]

# 显式媒体身份识别（``MediaChain.recognize_media``）的固定结果：键为规范媒体标识。
RECOGNIZED: dict[str, dict[str, Any]] = {
    "550": {"type": "电影", "title": "Movie", "year": "2026", "tmdb_id": 550, "media_source": "themoviedb",
            "media_id": "550", "original_title": "Movie", "category": "外语电影"},
    "100": {"type": "电视剧", "title": "Show", "year": "2025", "tmdb_id": 100, "media_source": "themoviedb",
            "media_id": "100", "original_title": "Show"},
}

# 作业视图中直接登记的任务（完整整理队列）。
QUEUE_MEDIA = {
    "type": "电影", "title": "Queue Movie", "year": "2024", "tmdb_id": 700, "imdb_id": "tt0700",
    "media_source": "themoviedb", "media_id": "700", "original_title": "Queue Movie", "vote_average": 7,
    "popularity": 12.5, "vote_count": "88", "poster_path": "/poster.jpg", "overview": "简介",
    "genre_ids": [18, "28"], "names": ["别名"], "seasons": {"1": [1, 2]}, "season_years": {"1": "2024"},
    "episode_run_time": [42], "origin_country": ["US"], "languages": ["en"], "adult": False,
    "created_by": [{"id": 9, "name": "Creator", "gender": 1, "profile_path": "/c.jpg"}],
    "release_dates": [{"date": "2024-01-01", "iso_code": "US", "note": "", "type": 3}],
    "next_episode_to_air": {"episode_number": 3}, "number_of_episodes": 10, "number_of_seasons": 1,
    "library_category": "", "category": "欧美电影", "metadata_category": "剧情",
}
QUEUE_TASKS = [
    {"path": "queue/Queue.Movie.2024.1080p.mkv", "media": True, "downloader": "qb", "download_hash": "h1"},
    {"path": "queue/Some.Show.S02E03.720p.mkv", "media": False},
    {"path": "queue/Some.Show.S02E04.720p.mkv", "media": False, "state": "running"},
    {"path": "queue/raw/", "meta": False, "type": "dir"},
]


def _item(path: str, *, kind: str = "file", size: int | None = None) -> dict[str, Any]:
    """请求中的文件项（``<root>`` 由导出与回放各自替换）。"""
    name = Path(path.rstrip("/")).name
    item: dict[str, Any] = {"storage": "local", "type": kind, "path": f"{R}/{path}", "name": name}
    if kind == "file":
        item.update({"basename": Path(name).stem, "extension": Path(name).suffix[1:], "size": size,
                     "modify_time": float(TREE_MTIME)})
    return item


def _size(path: str) -> int:
    return next(entry["size"] for entry in TREE if entry["path"] == path)


MOVIE = _item("downloads/Movie.2026.1080p.mkv", size=2 * MB)
MOVIE_SRT = _item("downloads/Movie.2026.1080p.chs.srt", size=100)
MOVIE_JPG = _item("downloads/Movie.2026.1080p.jpg", size=100)
E01 = _item("downloads/Show.S01/Show.S01E01.1080p.mkv", size=2 * MB)
E02 = _item("downloads/Show.S01/Show.S01E02.1080p.mkv", size=2 * MB)
OTHER = _item("other/Other.2020.1080p.mkv", size=2 * MB)
LOOSE = _item("unsorted/Loose.2021.mkv", size=2 * MB)
ANIME01 = _item("downloads/Anime/[Grp] Anime - 01 [1080p].mkv", size=2 * MB)
ANIME02 = _item("downloads/Anime/[Grp] Anime - 02 [1080p].mkv", size=2 * MB)
MISSING = _item("downloads/Missing.2026.mkv", size=2 * MB)
LIB_MOVIE = _item("library/电影/Movie (2026)/Movie (2026) - 1080p.mkv", size=2 * MB)


def req(method: str, path: str, body: Any = None, *, user: str = "manager", raw: str | None = None,
        query: dict[str, str] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": method, "path": path, "user": user}
    if raw is not None:
        out["raw"] = raw
    elif body is not None:
        out["body"] = body
    if query is not None:
        out["query"] = query
    return out


MANUAL = "/transfer/manual"
TARGET = "/transfer/manual/target-path"
RECOMMEND = "/transfer/episode-format/recommend"
QUEUE = "/transfer/queue"
BG = {"background": "true"}

HISTORY_ROWS: list[dict[str, Any]] = [
    # 1：成功复制的电影，带下载上下文。
    {"src": f"{R}/downloads/Movie.2026.1080p.mkv", "src_fileitem": MOVIE, "dest": LIB_MOVIE["path"],
     "dest_fileitem": LIB_MOVIE, "mode": "copy", "type": "电影", "title": "Movie", "year": "2026",
     "media_source": "themoviedb", "media_id": "550", "seasons": None, "episodes": None, "status": True,
     "downloader": "qb", "download_hash": "hash-1", "episode_group": None},
    # 2：成功移动的剧集，源为目标文件；季集与剧集组可还原。
    {"src": f"{R}/old/Show.S01E01.mkv", "src_fileitem": _item("old/Show.S01E01.mkv", size=1), "dest": E01["path"],
     "dest_fileitem": E01, "mode": "move", "type": "电视剧", "title": "Show", "year": "2025",
     "media_source": "themoviedb", "media_id": "100", "seasons": "S01", "episodes": "E01-E03", "status": True,
     "downloader": "qb", "download_hash": "hash-2", "episode_group": "grp-1"},
    # 3：失败的剧集。
    {"src": E02["path"], "src_fileitem": E02, "dest": None, "dest_fileitem": None, "mode": "copy", "type": "电视剧",
     "title": "Show", "year": "2025", "media_source": "themoviedb", "media_id": "100", "seasons": "S01",
     "episodes": "E02", "status": False, "downloader": "qb", "download_hash": "hash-1", "episode_group": None},
    # 4：缺少文件信息。
    {"src": f"{R}/downloads/Gone.mkv", "src_fileitem": None, "dest": None, "dest_fileitem": None, "mode": "copy",
     "type": "电影", "title": "Gone", "year": "2020", "media_source": None, "media_id": None, "seasons": None,
     "episodes": None, "status": True, "downloader": None, "download_hash": None, "episode_group": None},
    # 5：失败的电影，带旧目标（重新整理时需清理）。
    {"src": OTHER["path"], "src_fileitem": OTHER, "dest": f"{R}/library2/Other (2020)/Other.mkv",
     "dest_fileitem": _item("library2/Other (2020)/Other.mkv", size=1), "mode": "move", "type": "电影",
     "title": "Other", "year": "2020", "media_source": "themoviedb", "media_id": "550", "seasons": None,
     "episodes": None, "status": False, "downloader": None, "download_hash": None, "episode_group": None},
]

API_SCENARIOS: list[dict[str, Any]] = [
    {"name": "target_path", "requests": [
        req("POST", TARGET, {"fileitem": MOVIE}),
        req("POST", TARGET, {"fileitems": [MOVIE, E01, MOVIE]}),
        req("POST", TARGET, {"fileitems": [MOVIE, OTHER]}),
        req("POST", TARGET, {"fileitem": OTHER}),
        req("POST", TARGET, {"fileitem": LOOSE}),
        req("POST", TARGET, {"fileitem": MOVIE, "target_storage": "rclone"}),
        req("POST", TARGET, {"fileitem": MOVIE, "target_storage": ""}),
        req("POST", TARGET, {}),
        req("POST", TARGET, {"fileitem": {"path": ""}}),
        req("POST", TARGET, {"logid": 999}),
        req("POST", TARGET, {"logid": 4}),
        req("POST", TARGET, {"logid": 2}),
        req("POST", TARGET, {"logids": [1, 3]}),
        req("POST", TARGET, {"logids": [1, 999], "fileitem": MOVIE}),
        req("POST", TARGET, {"logid": 0, "fileitem": OTHER}),
        req("POST", TARGET, {"fileitem": "x"}),
        req("POST", TARGET, {"fileitems": [None]}),
        req("POST", TARGET, {"media_source": "themoviedb"}),
        req("POST", TARGET, {"fileitem": MOVIE}, user="viewer"),
        req("POST", TARGET, raw="{\"fileitem\": }"),
    ]},
    {"name": "manual_errors", "requests": [
        req("POST", MANUAL, {}, query=BG),
        req("POST", MANUAL, {"fileitems": []}, query=BG),
        req("POST", MANUAL, {"fileitem": {"path": ""}}, query=BG),
        req("POST", MANUAL, {"logid": 999}, query=BG),
        req("POST", MANUAL, {"logids": [1, 999]}, query=BG),
        req("POST", MANUAL, {"logids": [1, 4]}, query=BG),
        req("POST", MANUAL, {"fileitem": MOVIE, "type_name": " 动漫 "}, query=BG),
        req("POST", MANUAL, {"fileitem": MOVIE, "media_source": "themoviedb", "media_id": "999"}, query=BG),
        req("POST", MANUAL, {"fileitems": [MOVIE, OTHER], "media_source": "themoviedb", "media_id": "999"},
            query=BG),
        req("POST", MANUAL, {"logids": [1, 3], "from_history": True}, query=BG),
        req("POST", MANUAL, {"fileitem": "x"}),
        req("POST", MANUAL, {"logids": ["x", 1]}),
        req("POST", MANUAL, {"media_id": "1"}),
        req("POST", MANUAL, {"media_source": "themoviedb", "media_id": " 0 "}),
        req("POST", MANUAL, {"skip_success": None, "season": "a", "preview": "maybe"}),
        req("POST", MANUAL, {"fileitem": MOVIE}, query={"background": "x"}),
        req("POST", MANUAL, {"fileitem": MOVIE}, user="viewer"),
    ]},
    {"name": "manual_background", "requests": [
        req("POST", MANUAL, {"logid": 3, "skip_success": True}, query=BG),
        req("POST", MANUAL, {"logids": [2, 3], "from_history": True}, query=BG),
        req("POST", MANUAL, {"logid": 5}, query=BG),
        req("POST", MANUAL, {"logids": [1, 2], "from_history": True, "scrape": False}, query=BG),
        req("POST", MANUAL, {"fileitem": MOVIE}, query=BG),
        req("POST", MANUAL, {"fileitem": MOVIE, "type_name": "movie", "media_source": "tmdb", "media_id": " 550 ",
                             "target_path": f"{R}/custom//", "transfer_type": "move", "scrape": True,
                             "min_filesize": 1, "season": 1, "episode_offset": "EP+1"}, query=BG),
        req("POST", MANUAL, {"fileitems": [E01, E02]}, query=BG),
        req("POST", MANUAL, {"fileitems": [E01, E02], "type_name": "电视剧", "media_source": "themoviedb",
                             "media_id": "100"}, query=BG),
        req("POST", MANUAL, {"fileitems": [MOVIE, MOVIE_SRT, MOVIE_JPG], "type_name": "电影"}, query=BG),
        req("POST", MANUAL, {"fileitem": {**MOVIE, "path": f"{R}/downloads/"}, "type_name": "自动"}, query=BG),
        req("POST", MANUAL, {"logid": 2, "from_history": True}, query=BG),
        req("POST", MANUAL, {"fileitem": MISSING}, query=BG),
    ]},
    {"name": "manual_preview", "requests": [
        req("POST", MANUAL, {"fileitem": MOVIE, "preview": True, "media_source": "themoviedb",
                             "media_id": "550"}),
        req("POST", MANUAL, {"fileitem": MOVIE, "preview": True, "media_source": "themoviedb",
                             "media_id": "550", "target_path": f"{R}/custom", "library_type_folder": False}),
        req("POST", MANUAL, {"fileitem": MOVIE, "preview": True, "media_source": "themoviedb",
                             "media_id": "550", "target_path": f"{R}/custom", "transfer_type": "link",
                             "library_category_folder": True}),
        req("POST", MANUAL, {"fileitems": [E01, E02], "preview": True, "media_source": "themoviedb",
                             "media_id": "100", "type_name": "电视剧", "episode_format": "Show.S01E{ep}.1080p.mkv",
                             "episode_offset": "EP+1"}),
        req("POST", MANUAL, {"fileitems": [MOVIE, OTHER, MOVIE], "preview": True, "media_source": "themoviedb",
                             "media_id": "550"}),
        req("POST", MANUAL, {"fileitems": [MOVIE, OTHER], "preview": True, "media_source": "themoviedb",
                             "media_id": "999"}),
        req("POST", MANUAL, {"fileitem": MOVIE, "preview": True, "media_source": "themoviedb", "media_id": "999",
                             "target_path": f"{R}/custom"}),
        req("POST", MANUAL, {"fileitem": MISSING, "preview": True, "media_source": "themoviedb",
                             "media_id": "550"}),
        req("POST", MANUAL, {"fileitems": [MOVIE, MOVIE_SRT], "type_name": "电影", "preview": True,
                             "media_source": "themoviedb", "media_id": "550"}),
    ]},
    {"name": "recommend", "rule_table": RULE_TABLE, "requests": [
        req("POST", RECOMMEND, {}),
        req("POST", RECOMMEND, {"fileitem": _item("downloads/Anime/", kind="dir")}),
        req("POST", RECOMMEND, {"fileitem": _item("downloads/Anime", kind="dir")}),
        req("POST", RECOMMEND, {"fileitem": ANIME01}),
        req("POST", RECOMMEND, {"fileitems": [ANIME01, ANIME02, ANIME01]}),
        req("POST", RECOMMEND, {"fileitems": [ANIME01, MOVIE]}),
        req("POST", RECOMMEND, {"fileitems": [ANIME01, _item("downloads/Anime/", kind="dir")]}),
        req("POST", RECOMMEND, {"fileitems": [_item("downloads/Empty/readme.txt", size=10)]}),
        req("POST", RECOMMEND, {"fileitems": [], "fileitem": _item("downloads/Rule/", kind="dir")}),
        req("POST", RECOMMEND, {"fileitem": _item("downloads/Empty/", kind="dir")}),
        req("POST", RECOMMEND, {"fileitem": _item("downloads/Nope/", kind="dir")}),
        req("POST", RECOMMEND, {"fileitem": {"path": ""}}),
        req("POST", RECOMMEND, {"fileitems": "x"}),
        req("POST", RECOMMEND, {"fileitem": ANIME01}, user="viewer"),
    ]},
    {"name": "queue_empty", "requests": [req("GET", QUEUE, user="viewer")]},
    {"name": "queue", "jobs": QUEUE_TASKS, "requests": [
        req("GET", QUEUE, user="viewer"),
        req("GET", QUEUE, query={"page": "1", "count": "2"}),
        req("GET", QUEUE, query={"page": "2", "count": "2"}),
        req("GET", QUEUE, query={"count": "0"}),
    ]},
]

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "manager": {"id": 2, "name": "manager", "is_superuser": False, "permissions": {"manage": True}},
    "viewer": {"id": 3, "name": "viewer", "is_superuser": False, "permissions": {"discovery": True}},
}


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
class MemoryRepository:
    """系统配置的内存实现（等同 SystemConfigOper 的读写语义）。"""

    def __init__(self, values: dict[str, Any]) -> None:
        import copy  # noqa: PLC0415

        self.copy = copy
        self.values = values

    @staticmethod
    def _key(key: Any) -> str:
        return getattr(key, "value", key)

    def get(self, key: Any = None) -> Any:
        return self.copy.deepcopy(self.values.get(self._key(key)))

    def set(self, key: Any, value: Any) -> Any:
        self.values[self._key(key)] = self.copy.deepcopy(value)
        return True

    def update_atomically(self, key: Any, mutation: Any) -> Any:
        key = self._key(key)
        result, value = mutation(None, self.copy.deepcopy(self.values.get(key)))
        self.values[key] = self.copy.deepcopy(value)
        return result

    def delete(self, key: Any) -> bool:
        self.values.pop(self._key(key), None)
        return True


class SyncExecutor:
    async def run(self, func: Any) -> Any:
        return func()


def _bootstrap(python_repo: str, system_config: dict[str, Any]) -> None:
    """导入 Python 版运行时：站点资源占位、文件系统代理关闭、固定主机名与识别装配（同 #50 工作流契约），
    另按生产组合根登记接口与链路配置快照。"""
    import socket  # noqa: PLC0415

    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values: dict[str, Any] = {"FS_PROXY_ENABLED": False}
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    socket.gethostname = lambda: HOSTNAME  # type: ignore[assignment]
    from app.adapters.system import rust as rust_accelerator  # noqa: PLC0415
    from app.application import configuration  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415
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
    from app.startup.composition.configuration import (  # noqa: PLC0415
        build_api_runtime_config,
        build_chain_runtime_config,
        build_scheduler_runtime_config,
    )

    # 同生产组合根：本地磁盘拓扑按设备号判断（与 Rust ``DeviceTopology`` 一致）。
    from app.adapters.system.host import SystemUtils  # noqa: PLC0415
    from app.application.directory import configure_disk_topology  # noqa: PLC0415

    configure_disk_topology(SystemUtils)
    # 接口与链路读取组合根登记的配置快照（视频与字幕扩展名、整理任务超时等），取值来自 settings。
    configuration.configure_runtime_configuration(configuration.RuntimeConfiguration(
        api=lambda: build_api_runtime_config(settings),
        scheduler=lambda: build_scheduler_runtime_config(settings),
        chain=lambda: build_chain_runtime_config(settings),
    ))
    configuration.configure_system_config(StorageAwareSystemConfigService(
        repository=MemoryRepository(system_config), async_executor=SyncExecutor()))


MASKED_CTIME = "<change_time_ns>"
MASKED_FILEID = "<fileid>"
MASKED_DIR_SIZE = "<dir_size>"


def _normalize(value: Any, root: str) -> Any:
    """临时根目录写成 ``<root>``，并遮盖文件项中随文件系统变化的字段（同 #50 工作流契约）。"""
    if isinstance(value, dict):
        out = {key: _normalize(item, root) for key, item in value.items()}
        if out.get("change_time_ns") is not None:
            out["change_time_ns"] = MASKED_CTIME
        if "storage" in out and "path" in out and out.get("fileid") is not None:
            out["fileid"] = MASKED_FILEID
        if out.get("type") == "dir" and "path" in out and isinstance(out.get("size"), int):
            out["size"] = MASKED_DIR_SIZE
        return out
    if isinstance(value, (list, tuple)):
        return [_normalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(root, R)
    return value


def _denormalize(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {key: _denormalize(item, root) for key, item in value.items()}
    if isinstance(value, list):
        return [_denormalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(R, root)
    return value


def _build_tree(root: Path) -> None:
    for entry in TREE:
        path = root / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as handle:
            handle.truncate(entry["size"])
        os.utime(path, (TREE_MTIME, TREE_MTIME))
    for directory in sorted({p for e in TREE for p in Path(e["path"]).parents if str(p) != "."},
                            key=lambda p: len(p.parts), reverse=True):
        os.utime(root / directory, (TREE_MTIME, TREE_MTIME))
    os.utime(root, (TREE_MTIME, TREE_MTIME))


def _tree(root: Path) -> list[dict[str, Any]]:
    """目录树（相对路径与大小，按路径字节序）。"""
    out = []
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames + filenames:
            path = Path(dirpath) / name
            rel = path.relative_to(root).as_posix()
            out.append({"path": rel, "dir": path.is_dir(), "size": None if path.is_dir() else path.stat().st_size})
    return sorted(out, key=lambda e: os.fsencode(e["path"]))


def _media(spec: dict[str, Any]) -> Any:
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    kwargs = dict(spec)
    kwargs["type"] = MediaType(kwargs["type"])
    kwargs["media_source"] = MediaSource(kwargs["media_source"])
    if isinstance(kwargs.get("seasons"), dict):
        kwargs["seasons"] = {int(k): v for k, v in kwargs["seasons"].items()}
    if isinstance(kwargs.get("season_years"), dict):
        kwargs["season_years"] = {int(k): v for k, v in kwargs["season_years"].items()}
    return MediaInfo(**kwargs)


class FakeMediaChain:
    """识别替身：按来源与编号返回固定结果，按元数据识别为空（识别本身由识别契约覆盖）。"""

    calls: list[dict[str, Any]] = []

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        pass

    def recognize_media(self, **kwargs: Any) -> Any:  # noqa: D102
        FakeMediaChain.calls.append({key: getattr(value, "value", value) for key, value in kwargs.items()})
        spec = RECOGNIZED.get(str(kwargs.get("media_id")))
        return _media(spec) if spec else None

    def recognize_by_meta(self, *args: Any, **kwargs: Any) -> Any:  # noqa: D102, ARG002
        return None

    def supplement_tmdb_info(self, mediainfo: Any, meta: Any) -> Any:  # noqa: D102, ARG002
        return mediainfo


class FakeTmdbChain:
    """剧集信息替身：不查询 TMDB 分集（预览只用文件名中的季集）。"""

    def tmdb_episodes(self, *args: Any, **kwargs: Any) -> list[Any]:  # noqa: D102, ARG002
        return []


def _install_local_storage_chain() -> Any:
    """``StorageChain`` 经模块分发调用文件管理模块；这里直接分发到 ``FileManagerModule``（本地存储）。

    非递归列举结果固定为目录在前、同类按路径字节序（Rust 侧的有意差异），不依赖文件系统枚举顺序。
    """
    import importlib  # noqa: PLC0415

    from app.chain.storage import StorageChain  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415

    module = FileManagerModule()
    module.init_module()

    class LocalStorageChain(StorageChain):
        def __new__(cls, *args: Any, **kwargs: Any) -> Any:  # noqa: ARG004
            return object.__new__(cls)

        def __init__(self, *args: Any, **kwargs: Any) -> None:
            pass

        def run_module(self, method: str, *args: Any, **kwargs: Any) -> Any:  # noqa: D102
            result = getattr(module, method)(*args, **kwargs)
            if method == "list_files" and not kwargs.get("recursion") and result:
                result = sorted(result, key=lambda item: (item.type != "dir", os.fsencode(item.path)))
            return result

        def run_module_strict(self, method: str, *args: Any, **kwargs: Any) -> Any:  # noqa: D102
            return getattr(module, method)(*args, **kwargs)

    for name in ("workflow", "filter", "records", "request", "history", "format"):
        target = importlib.import_module(f"app.chain.transfer.{name}")
        if hasattr(target, "StorageChain"):
            target.StorageChain = LocalStorageChain
    return module


class LocalModuleDispatcher:
    """预览在进程内规划：模块分发只到文件管理模块，无插件提供方。"""

    def __init__(self, module: Any) -> None:
        self.module = module

    def dispatch(self, method: str, *args: Any, **kwargs: Any) -> Any:  # noqa: D102
        kwargs.pop("raise_exception", None)
        handler = getattr(self.module, method, None)
        return handler(*args, **kwargs) if handler else None

    dispatch_strict = dispatch

    def freeze_plugin_providers(self, method: str) -> tuple[Any, ...]:  # noqa: D102, ARG002
        return ()


class SilentEventManager:
    """无插件：链式事件没有处理器。"""

    def send_event(self, *args: Any, **kwargs: Any) -> Any:  # noqa: D102, ARG002
        return None

    def async_send_event(self, *args: Any, **kwargs: Any) -> Any:  # noqa: D102, ARG002
        return None


# ---------------------------------------------------------------------------
# 子进程：anitopy
# ---------------------------------------------------------------------------
def child_anitopy(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: ARG001
    import signal  # noqa: PLC0415

    import anitopy  # noqa: PLC0415

    class Hang(Exception):  # noqa: N818
        pass

    def alarm(*_: Any) -> None:
        raise Hang

    signal.signal(signal.SIGALRM, alarm)
    cases = []
    for name in anitopy_names():
        signal.setitimer(signal.ITIMER_REAL, 1.0)
        try:
            result: Any = anitopy.parse(name)
        except Hang:
            result = "<hang>"
        except Exception:  # noqa: BLE001
            result = "<error>"
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
        cases.append({"name": name, "result": result})
    from importlib import metadata  # noqa: PLC0415

    return {"anitopy": metadata.version("anitopy"), "cases": cases}


# ---------------------------------------------------------------------------
# 子进程：集数定位推荐
# ---------------------------------------------------------------------------
def child_recommend(payload: dict[str, Any]) -> dict[str, Any]:
    config: dict[str, Any] = {"Storages": STORAGES}
    _bootstrap(payload["python_repo"], config)
    from app.application.formatting import EpisodeFormatRuleHelper  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.transfer import EpisodeFormatRecommendData  # noqa: PLC0415

    cases = []
    for case in recommend_cases():
        config["EpisodeFormatRuleTable"] = case["rules"]
        rules = TransferChain._get_episode_format_rules()
        files = [FileItem(storage="local", type="file", path=f"/media/{f['name']}", name=f["name"],
                          basename=Path(f["name"]).stem, extension=Path(f["name"]).suffix[1:], size=f["size"])
                 for f in case["files"]]
        try:
            state, message, data = EpisodeFormatRuleHelper().recommend(rules=rules, sample_files=files)
            result: dict[str, Any] = {
                "state": state, "message": message,
                "data": EpisodeFormatRecommendData.model_validate(data).model_dump(mode="json") if data else None}
        except Exception as err:  # noqa: BLE001
            result = {"error": type(err).__name__, "message": str(err)}
        cases.append({**case, "enabled_rules": [rule.name for rule in rules], "result": result})
    return {"cases": cases, "media_extensions": list(settings.RMT_MEDIAEXT),
            "subtitle_extensions": list(settings.RMT_SUBEXT), "audio_extensions": list(settings.RMT_AUDIOEXT)}


# ---------------------------------------------------------------------------
# 子进程：接口
# ---------------------------------------------------------------------------
TABLES = ("transferhistory", "transferpending")


def _tables(engine: Any, root: str) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with engine.connect() as conn:
        for table in TABLES:
            raw = conn.execute(text(
                f"SELECT coalesce(json_agg(t ORDER BY t.id), '[]')::text FROM {table} t")).scalar_one()
            out[table] = _normalize(json.loads(raw), root)
    return out


def _seed(engine: Any, root: str) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in TABLES:
            conn.execute(text(f"DELETE FROM {table}"))
            conn.execute(text(f"ALTER SEQUENCE {table}_id_seq RESTART WITH 1"))
        for row in _denormalize(HISTORY_ROWS, root):
            conn.execute(text(
                "INSERT INTO transferhistory (src, src_storage, src_fileitem, dest, dest_storage, dest_fileitem, "
                "mode, type, category, title, year, media_source, media_id, seasons, episodes, image, downloader, "
                "download_hash, status, errmsg, date, files, episode_group) VALUES (:src, 'local', "
                "CAST(:src_fileitem AS json), :dest, 'local', CAST(:dest_fileitem AS json), :mode, :type, NULL, "
                ":title, :year, :media_source, :media_id, :seasons, :episodes, NULL, :downloader, :download_hash, "
                ":status, NULL, '2026-08-27 09:00:00', '[]', :episode_group)"),
                {**row, "src_fileitem": json.dumps(row["src_fileitem"]) if row["src_fileitem"] else None,
                 "dest_fileitem": json.dumps(row["dest_fileitem"]) if row["dest_fileitem"] else None})


def _task_record(chain: Any, task: Any, root: str) -> dict[str, Any]:
    planning_input = chain._TransferChain__build_planning_input(task)
    return _normalize({
        "planning_input": planning_input.to_payload(),
        "manual": task.manual, "background": task.background, "preview": task.preview,
        "downloader": task.downloader, "download_hash": task.download_hash, "username": task.username,
        "admission_task_id": task.admission_task_id,
    }, root)


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    root = tempfile.mkdtemp(prefix="mp51a-")
    try:
        system_config: dict[str, Any] = {"Storages": STORAGES, "Directories": _directories(root)}
        _bootstrap(payload["python_repo"], system_config)
        from types import SimpleNamespace  # noqa: PLC0415

        from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
        from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
        from fastapi.testclient import TestClient  # noqa: PLC0415
        from sqlalchemy import create_engine  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app import factory as app_factory  # noqa: PLC0415
        from app.adapters.web.security import access  # noqa: PLC0415
        from app.api import context as api_context  # noqa: PLC0415
        from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
        from app.api.endpoints import transfer as endpoint  # noqa: PLC0415
        from app.api.response import ResponseAPIRoute  # noqa: PLC0415
        from app.application.transfer.models import TransferTask  # noqa: PLC0415
        from app.application.transfer.workflow import JobManager  # noqa: PLC0415
        from app.chain.transfer import execution as execution_module  # noqa: PLC0415
        from app.chain.transfer import history as history_module  # noqa: PLC0415
        from app.chain.transfer import workflow as workflow_module  # noqa: PLC0415
        from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
        from app.db.adapters.transfer.admission import TransactionalTransferAdmissionRepository  # noqa: PLC0415
        from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
        from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415
        from app.schemas.file import FileItem  # noqa: PLC0415
        from app.schemas.token import TokenPayload  # noqa: PLC0415

        engine = create_engine(payload["db_url"].replace("postgresql://", "postgresql+psycopg://", 1))
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        filemanager = _install_local_storage_chain()
        workflow_module.MediaChain = FakeMediaChain
        history_module.MediaChain = FakeMediaChain
        execution_module.MediaChain = FakeMediaChain
        execution_module.TmdbChain = FakeTmdbChain
        workflow_module.uuid = type("U", (), {"uuid4": staticmethod(lambda: "batch-0")})

        transfer_repository = TransactionalTransferHistoryRepository(sync_session=factory, async_session=None)
        host = SimpleNamespace(history=SimpleNamespace(transfer_repository=transfer_repository))
        state: dict[str, Any] = {}

        def new_chain() -> Any:
            chain = object.__new__(TransferChain)
            chain.transfer_history_repository = transfer_repository
            chain.download_history_repository = TransactionalDownloadHistoryRepository(sync_session=factory,
                                                                                       async_session=None)
            chain.transfer_admission_repository = TransactionalTransferAdmissionRepository(factory)
            # 种子记录均无持久任务标识，重新整理失败记录时持久重试返回空并走兼容清理流程。
            chain.transfer_execution_repository = TransactionalTransferExecutionRepository(factory)
            chain.jobview = JobManager()
            chain._media_exts = settings.RMT_MEDIAEXT
            chain._subtitle_exts = settings.RMT_SUBEXT
            chain._audio_exts = settings.RMT_AUDIOEXT
            chain._allowed_exts = [*chain._media_exts, *chain._audio_exts, *chain._subtitle_exts,
                                   ".jpg", ".jpeg", ".png", ".webp"]
            chain._scrape_batches = {}
            chain._success_target_files = {}
            chain.obtain_images = lambda mediainfo: None
            chain._module_dispatcher = LocalModuleDispatcher(filemanager)
            chain.eventmanager = SilentEventManager()

            def put_to_queue(task: Any) -> bool:
                state["queued"].append(_task_record(chain, task, root))
                return True

            chain.put_to_queue = put_to_queue
            return chain

        endpoint.TransferChain = lambda: state["chain"]  # type: ignore[attr-defined]

        def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
            data = PRINCIPALS[request.headers["x-contract-user"]]
            return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

        principal.__annotations__ = {"request": Request}

        def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
            data = PRINCIPALS[request.headers["x-contract-user"]]
            return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                                purpose="authentication")

        token.__annotations__ = {"request": Request}

        app = FastAPI()
        app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
        app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
        app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
        app.router.route_class = ResponseAPIRoute
        app.include_router(endpoint.router, prefix="/api/v1/transfer")
        app.dependency_overrides[auth_deps.get_current_active_user] = principal
        app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
        app.dependency_overrides[access.verify_token] = token
        app.dependency_overrides[endpoint.verify_token] = token
        app.dependency_overrides[api_context.get_host_runtime] = lambda: host
        client = TestClient(app, raise_server_exceptions=False)

        def add_jobs(chain: Any, jobs: list[dict[str, Any]]) -> None:
            for spec in jobs:
                kind = spec.get("type", "file")
                path = f"{root}/{spec['path']}"
                name = Path(path.rstrip("/")).name
                fileitem = FileItem(storage="local", type=kind, path=path, name=name,
                                    **({"basename": Path(name).stem, "extension": Path(name).suffix[1:],
                                        "size": 1024} if kind == "file" else {}))
                task = TransferTask(
                    fileitem=fileitem,
                    meta=MetaInfoPath(Path(path)) if spec.get("meta", True) else None,
                    mediainfo=_media(QUEUE_MEDIA) if spec.get("media") else None,
                    downloader=spec.get("downloader"), download_hash=spec.get("download_hash"))
                chain.jobview.add_task(task, state=spec.get("state", "waiting"))

        scenarios = []
        for scenario in API_SCENARIOS:
            # 每组场景重建目录树并重置整理记录，场景之间互不影响。
            for child in Path(root).iterdir():
                shutil.rmtree(child)
            _build_tree(Path(root))
            _seed(engine, root)
            system_config["EpisodeFormatRuleTable"] = scenario.get("rule_table", [])
            seed = _tables(engine, root)
            exchanges = []
            for spec in scenario["requests"]:
                chain = new_chain()
                state["chain"] = chain
                state["queued"] = []
                FakeMediaChain.calls = []
                if scenario.get("jobs"):
                    add_jobs(chain, scenario["jobs"])
                request = _denormalize(spec, root)
                kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
                if "raw" in request:
                    kwargs["content"] = request["raw"].encode()
                    kwargs["headers"]["content-type"] = "application/json"
                elif "body" in request:
                    kwargs["content"] = json.dumps(request["body"], ensure_ascii=False).encode()
                    kwargs["headers"]["content-type"] = "application/json"
                if "query" in request:
                    kwargs["params"] = request["query"]
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                exchanges.append({"request": spec, "response": _normalize(
                    {"status": response.status_code, "json": response.json()}, root),
                    "queued": state["queued"], "recognize_calls": FakeMediaChain.calls})
            scenarios.append({"name": scenario["name"], "rule_table": scenario.get("rule_table", []),
                              "jobs": scenario.get("jobs", []), "seed": seed, "exchanges": exchanges,
                              "tables": _tables(engine, root), "tree": _tree(Path(root))})
        engine.dispose()
        return {"principals": PRINCIPALS, "tree": TREE, "tree_mtime": TREE_MTIME,
                "system_config": _normalize({k: v for k, v in system_config.items()
                                             if k != "EpisodeFormatRuleTable"}, root),
                "recognized": RECOGNIZED, "queue_media": QUEUE_MEDIA, "scenarios": scenarios,
                "transfer_task_timeout": settings.TRANSFER_TASK_TIMEOUT}
    finally:
        shutil.rmtree(root)


CHILDREN = {"anitopy": child_anitopy, "recommend": child_recommend, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def _pg_env(pg_url: str, database: str) -> dict[str, str]:
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": database}


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除。"""
    import psycopg  # noqa: PLC0415

    name = f"{prefix}_{os.getpid()}_{secrets.token_hex(4)}"
    with psycopg.connect(pg_url, autocommit=True) as conn:
        conn.execute(f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
        with psycopg.connect(target, autocommit=True) as conn:
            conn.execute(baseline)
        return func(target, _pg_env(pg_url, name))
    finally:
        with psycopg.connect(pg_url, autocommit=True) as conn:
            conn.execute(f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


def _run_child(mode: str, python_repo: str, extra: dict[str, Any] | None = None,
               extra_env: dict[str, str] | None = None) -> Any:
    tmp = tempfile.mkdtemp(prefix="mp51c-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **(extra_env or {})}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo, **(extra or {})}), env=env, cwd=tmp,
            capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-8000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {"sha": _git(python_repo, "rev-parse", "HEAD"),
                "dirty": bool(_git(python_repo, "status", "--porcelain"))},
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in ("pydantic", "fastapi", "sqlalchemy")},
        "hostname": HOSTNAME,
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1, sort_keys=True) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t51")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    anitopy = _run_child("anitopy", python_repo)
    recommend = _run_child("recommend", python_repo)
    api = _with_database(args.pg_url, args.pg_prefix,
                         lambda url, env: _run_child("api", python_repo, {"db_url": url}, env))
    special = sum(1 for case in anitopy["cases"] if isinstance(case["result"], str))
    _write(output / "anitopy.json", {"meta": _meta(python_repo, {
        "cases": len(anitopy["cases"]), "seed": ANITOPY_SEED, "anitopy": anitopy["anitopy"],
        "errors_or_hangs": special}), "cases": anitopy["cases"]})
    recommended = sum(1 for case in recommend["cases"] if case["result"].get("state"))
    _write(output / "recommend.json", {"meta": _meta(python_repo, {
        "cases": len(recommend["cases"]), "recommended": recommended, "seed": RECOMMEND_SEED}), **recommend})
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    queued = sum(len(e["queued"]) for s in api["scenarios"] for e in s["exchanges"])
    _write(output / "api.json", {"meta": _meta(python_repo, {
        "scenarios": len(api["scenarios"]), "exchanges": exchanges, "queued": queued}), **api})
    print(f"anitopy {len(anitopy['cases'])} 个文件名（{special} 个异常或死循环），推荐 {len(recommend['cases'])} 组样本"
          f"（{recommended} 组成功），接口 {len(api['scenarios'])} 组 {exchanges} 次请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
