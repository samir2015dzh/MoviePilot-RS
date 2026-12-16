#!/usr/bin/env python3
"""
从 Python 版导出命名模板与目录规则契约（工单 #42）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_naming_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/naming

输出：

- ``context.json``：``TemplateContextBuilder.build`` 与 ``TransHandler.get_naming_dict`` 对代表性
  ``MetaInfo``/``MediaInfo``/TMDB 集信息的结果（电影、剧集、动漫、特别季、多集、分段、原盘、缺字段、
  非法字符、自定义变量），以及这些上下文按默认与自定义模板（含 ``__meta__``/``__mediainfo__`` 原始对象
  属性）渲染出的路径。元数据以快照给出，Rust 侧直接还原而不重新解析标题。
- ``render.json``：jinja2 ``Template(...).render`` 对一组模板（条件、过滤器、切片、格式化、空白控制、
  未定义变量、语法错误）与上下文的结果；``get_rename_path`` 在模拟插件（``TransferRenameBuild``
  补字段或替换字典、``TransferRename`` 改写结果）下的输出与事件载荷；``ensure_path_within_root``。
- ``directory.json``：分类引用解析（稳定 ID、兼容路径、降级与非法路径）、``category_path_below_media_type``、
  ``get_media_root_path``、``build_media_library_path``/``get_dest_dir``、``build_media_download_path``、
  ``get_dest_path``、``DirectoryHelper`` 的目录匹配（下载/媒体库目录、优先级、源目录与同盘、目标存储与
  目标路径、按保存路径与任务路径）。
- ``target.json``：``TransHandler.plan_transfer``（预览）冻结的目标路径：媒体、字幕（语言与默认字幕
  标记）、外置音轨、图片、特典跳过、缺集号拒绝、电视剧与电影原盘目录；``__rename_subtitles`` 单元样例。
- ``api.json``：``GET /api/v1/transfer/name``、``/transfer/name/preview`` 与 ``POST /api/v1/storage/rename``
  （递归改名目录内媒体文件）的请求与响应。识别链换成按名称查表的替身（记录调用参数），TMDB 集信息同样
  查表，其余（解析元数据、命名、目录与分类）都是真实实现。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项）；主机名固定为 ``contract-host``，
磁盘拓扑换成“首段路径相同即同盘”的替身，临时目录写成 ``<root>``。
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

GENERATOR = "scripts/export_naming_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
R = "<root>"
HOSTNAME = "contract-host"

# ---------------------------------------------------------------------------
# 公共输入
# ---------------------------------------------------------------------------
# 分类策略（稳定 ID、兼容路径、禁用与非法路径），各子任务共用。
POLICY: dict[str, Any] = {
    "schema_version": 2,
    "revision": 7,
    "categories": [
        {"id": "movie-foreign", "media_type": "电影", "name": "外语电影", "path": ["外语电影"], "enabled": True},
        {"id": "movie-cn", "media_type": "电影", "name": "华语电影", "path": ["华语电影"], "enabled": True},
        {"id": "movie-typed", "media_type": "电影", "name": "合集", "path": ["电影", "合集"], "enabled": True},
        {"id": "anime-jp", "media_type": "电视剧", "name": "日番", "path": ["动漫", "日番"], "enabled": True},
        {"id": "tv-cn", "media_type": "电视剧", "name": "国产剧", "path": ["国产剧"], "enabled": True},
        {"id": "tv-off", "media_type": "电视剧", "name": "停用", "path": ["停用"], "enabled": False},
        {"id": "tv-bad", "media_type": "电视剧", "name": "坏路径", "path": ["..", "x"], "enabled": True},
    ],
    "rules": [],
    "fallbacks": {},
}

EPISODES_BB_S2 = [
    {"episode_number": 1, "name": "Seven Thirty-Seven", "air_date": "2009-03-08", "season_number": 2, "id": 62092},
    {"episode_number": 2, "name": "Grilled", "air_date": "2009-03-15", "season_number": 2, "id": 62093},
    {"episode_number": 3, "name": "Bit by a Dead Bee", "air_date": "2009-03-22", "season_number": 2, "id": 62094},
]

MOVIE_1900 = {
    "type": "电影", "title": "海上钢琴师", "en_title": "The Legend of 1900", "original_title": "La leggenda del pianista sull'oceano",
    "year": "1998", "tmdb_id": 10376, "imdb_id": "tt0120731", "douban_id": "1292001", "vote_average": 8.5,
    "poster_path": "https://image.tmdb.org/t/p/original/poster.jpg",
    "backdrop_path": "https://image.tmdb.org/t/p/original/backdrop.jpg",
    "overview": "一个钢琴天才的故事。", "original_language": "it", "media_source": "themoviedb", "media_id": "10376",
    "actors": [{"name": "Tim Roth"}, {"name": "Pruitt Taylor Vince"}, {"name": "Mélanie Thierry"},
               {"name": "Bill Nunn"}, {"name": "Peter Vaughan"}, {"name": "Niall O'Brien"}],
    "category": "外语电影",
}
TV_BB = {
    "type": "电视剧", "title": "绝命毒师", "en_title": "Breaking Bad", "original_title": "Breaking Bad", "year": "2008",
    "tmdb_id": 1396, "imdb_id": "tt0903747", "season": 2, "season_years": {"1": "2008", "2": "2009"},
    "vote_average": 8.9, "media_source": "themoviedb", "media_id": "1396", "category": "国产剧",
    "poster_path": None, "backdrop_path": "/original/bb.jpg",
}

# 元数据：title/subtitle 交给 MetaInfo，path 为真时交给 MetaInfoPath；set 覆盖解析后的字段。
CONTEXT_CASES: list[dict[str, Any]] = [
    {"name": "movie_full", "meta": {"title": "The.Legend.of.1900.1998.1080p.BluRay.x264-CHD.mkv"},
     "media": MOVIE_1900, "file_ext": ".mkv"},
    {"name": "movie_torrent_no_ext", "meta": {"title": "The.Legend.of.1900.1998.2160p.WEB-DL.H265.HDR.DDP5.1-GROUP"},
     "media": MOVIE_1900},
    {"name": "tv_episode_with_tmdb_episodes",
     "meta": {"title": "Breaking.Bad.S02E03.720p.WEB-DL.DDP5.1.H.264-NTb.mkv"},
     "media": TV_BB, "episodes": EPISODES_BB_S2, "file_ext": ".mkv"},
    {"name": "tv_episode_not_in_list", "meta": {"title": "Breaking.Bad.S02E09.1080p.BluRay.x265.10bit.mkv"},
     "media": TV_BB, "episodes": EPISODES_BB_S2, "file_ext": ".mkv"},
    {"name": "tv_empty_episodes_list", "meta": {"title": "Breaking.Bad.S01E01.mkv"}, "media": TV_BB, "episodes": [],
     "file_ext": ".mkv"},
    {"name": "tv_episode_name_none",
     "meta": {"title": "Demo S01E01"},
     "media": {"type": "电视剧", "title": "Demo", "year": "2025", "tmdb_id": 5},
     "episodes": [{"episode_number": 1, "name": None, "air_date": "2025-01-02"}]},
    {"name": "anime_bracket",
     "meta": {"title": "[ANi] 葬送的芙莉莲 - 05 [1080P][Baha][WEB-DL][AAC AVC][CHT].mp4"},
     "media": {"type": "电视剧", "title": "葬送的芙莉莲", "en_title": "Frieren: Beyond Journey's End", "year": "2023",
               "tmdb_id": 209867, "season": 1, "season_years": {"1": "2023"}, "category": "动漫/日番",
               "bangumi_id": 400602, "media_source": "themoviedb", "media_id": "209867"},
     "file_ext": ".mp4"},
    {"name": "special_season_zero", "meta": {"title": "Test Show S00E01"},
     "media": {"type": "电视剧", "title": "Test Show", "season": 1, "season_years": {"0": "2024", "1": "2025"}}},
    {"name": "season_from_media_when_meta_has_none", "meta": {"title": "The.Legend.of.1900.1998.mkv"},
     "media": {"type": "电视剧", "title": "Odd", "season": 3, "season_years": {"3": "2001"}}},
    {"name": "multi_episode_range", "meta": {"title": "Friends.S01E01-E03.1080p.BluRay.x264.mkv"},
     "media": {"type": "电视剧", "title": "老友记", "year": "1994", "tmdb_id": 1668}, "file_ext": ".mkv"},
    {"name": "multi_episode_concat", "meta": {"title": "Friends.S03E05E06.720p.HDTV.mkv"},
     "media": {"type": "电视剧", "title": "老友记", "year": "1994"}, "file_ext": ".mkv"},
    {"name": "movie_part", "meta": {"title": "Kill.Bill.2003.Part1.1080p.BluRay.mkv"},
     "media": {"type": "电影", "title": "杀死比尔", "year": "2003", "tmdb_id": 24}, "file_ext": ".mkv"},
    {"name": "movie_cd", "meta": {"title": "Old.Movie.1990.CD2.DVDRip.avi"},
     "media": {"type": "电影", "title": "老电影", "year": "1990"}, "file_ext": ".avi"},
    {"name": "bluray_remux", "meta": {"title": "Dune.2021.1080p.BluRay.REMUX.AVC.DTS-HD.MA.5.1-FGT"},
     "media": {"type": "电影", "title": "沙丘", "year": "2021", "tmdb_id": 438631, "vote_average": 7.8}},
    {"name": "missing_fields", "meta": {"title": "Something"}, "media": {"type": "电影", "title": "某片"}},
    {"name": "media_without_title", "meta": {"title": "Nameless.2001.mkv"}, "media": {"type": "电影"},
     "file_ext": ".mkv"},
    {"name": "illegal_characters",
     "meta": {"title": "Who.Am.I.2014.S01E02.mkv"},
     "media": {"type": "电视剧", "title": 'A/B: C*D?"E<F>G|H\\I', "en_title": "Who/Am:I?",
               "original_title": "Orig|<inal>", "year": "2014"},
     "episodes": [{"episode_number": 2, "name": "Part 1/2: \"Begin\"?", "air_date": None}], "file_ext": ".mkv"},
    {"name": "source_specific_ids",
     "meta": {"title": "Test.Show.S01E01"},
     "media": {"media_source": "anilist", "media_id": "170942", "type": "电视剧", "title": "测试动画",
               "tmdb_id": 24680, "imdb_id": "tt1234567", "douban_id": "35000000", "bangumi_id": 499390,
               "anilist_id": 170942}},
    {"name": "tmdb_id_without_identity", "meta": {"title": "Movie.2020.mkv"},
     "media": {"type": "电影", "title": "电影", "year": "2020", "tmdb_id": 99}},
    {"name": "meta_overrides",
     "meta": {"title": "Show.Name.2019.S01E04.1080p.NF.WEB-DL.mkv",
              "set": {"customization": "国配", "fps": 60, "content_variant": "Plus", "web_source": "Netflix",
                      "resource_effect": "HDR DV", "video_bit": "10bit"}},
     "media": {"type": "电视剧", "title": "某剧", "year": "2019"}, "file_ext": ".mkv"},
    {"name": "tv_meta_without_season", "meta": {"title": "Show.E05.1080p.mkv", "set": {"type": "电视剧"}},
     "media": {"type": "电视剧", "title": "某剧", "year": "2020", "season": 1}, "file_ext": ".mkv"},
    {"name": "path_meta", "meta": {"path": "/downloads/Severance (2022)/Season 2/Severance.S02E05.2160p.ATVP.WEB-DL.mkv"},
     "media": {"type": "电视剧", "title": "人生切割术", "year": "2022", "season": 2, "season_years": {"2": "2025"},
               "category": "欧美剧"}, "file_ext": ".mkv"},
    {"name": "invalid_category_path", "meta": {"title": "Movie.2020.mkv"},
     "media": {"type": "电影", "title": "电影", "category": "../escape"}},
    {"name": "reserved_category_segment", "meta": {"title": "Movie.2020.mkv"},
     "media": {"type": "电影", "title": "电影", "category": "外语/CON"}},
    {"name": "only_meta", "meta": {"title": "Only.Meta.2011.S02E01.720p.mkv"}, "media": None, "file_ext": ".mkv"},
    {"name": "only_media", "meta": None, "media": MOVIE_1900},
    {"name": "kwargs_override", "meta": {"title": "Movie.2020.mkv"}, "media": {"type": "电影", "title": "电影"},
     "file_ext": ".mkv", "kwargs": {"title": "改写", "marker": 7, "instance_name": "other", "fileExt": ".x"}},
    {"name": "year_from_meta", "meta": {"title": "Unknown.Film.1977.mkv"}, "media": {"type": "电影", "title": "旧片"}},
    {"name": "tv_season_range", "meta": {"title": "Show.S01-S03.Complete.1080p"},
     "media": {"type": "电视剧", "title": "某剧", "year": "2010", "season_years": {"1": "2010"}}},
]

# 渲染上下文中原始对象属性的模板（只用于带元数据/媒体信息的上下文）。
CONTEXT_TEMPLATES: dict[str, str] = {
    "movie_default": "<MOVIE_RENAME_FORMAT>",
    "tv_default": "<TV_RENAME_FORMAT>",
    "category_and_ids": "{{category}}/{{title}}{% if tmdbid %} [tmdbid={{tmdbid}}]{% endif %}{% if imdbid %} [imdbid={{imdbid}}]{% endif %}{{fileExt}}",
    "tv_episode_title": "{{title}} ({{year}})/Season {{season}}/{{title}} - {{season_episode}}{% if episode_title %} - {{episode_title}}{% endif %}{% if episode_date %} [{{episode_date}}]{% endif %}{{fileExt}}",
    "raw_objects": "{{__meta__.resource_pix}}|{{__meta__.part}}|{{__meta__.season_episode}}|{{__meta__.isfile}}|{{__mediainfo__.original_language}}|{{__mediainfo__.title_year}}|{{__mediainfo__.tmdb_id}}|{{__mediainfo__.nonexistent}}",
    "episodes_raw": "{% if __episodes_info__ %}{{__episodes_info__|length}}:{{__episodes_info__[0].name}}{% else %}none{% endif %}",
    "tech": "{{videoFormat}}|{{videoCodec}}|{{videoBit}}|{{audioCodec}}|{{releaseGroup}}|{{resourceType}}|{{effect}}|{{edition}}|{{resource_term}}|{{webSource}}|{{fps}}|{{customization}}|{{variant}}",
    "media_fields": "{{type}}|{{season_year}}|{{actors}}|{{vote_average}}|{{poster}}|{{backdrop}}|{{doubanid}}|{{bangumiid}}|{{anilistid}}|{{total_episodes}}|{{original_name}}|{{name}}|{{en_name}}|{{en_title}}|{{original_title}}",
}

# 渲染上下文（纯 JSON）。
RENDER_CONTEXTS: dict[str, dict[str, Any]] = {
    "movie": {"title": "海上钢琴师", "en_title": "The Legend of 1900", "year": "1998", "videoFormat": "1080p",
              "fileExt": ".mkv", "tmdbid": 10376, "vote_average": 8.5, "edition": "BluRay",
              "resource_term": "BluRay 1080p", "releaseGroup": "CHD", "type": "电影", "category": "外语电影",
              "actors": "Tim Roth、 Bill Nunn", "videoCodec": "x264", "original_name": "The.Legend.of.1900.mkv"},
    "tv": {"title": "绝命毒师", "en_title": "Breaking Bad", "year": "2008", "season": "2", "season_fmt": "S02",
           "episode": "3", "season_episode": "S02E03", "episode_title": "Bit by a Dead Bee", "fileExt": ".mkv",
           "season_year": "2009", "total_episodes": 13, "tmdbid": 1396, "part": "Part1", "videoFormat": "720p"},
    "tv_int_season": {"title": "某剧", "year": "2001", "season": 3, "season_episode": "S03", "episode": "",
                      "fileExt": ".mp4"},
    "empty": {},
    "odd": {"title": "Name: with/slash", "none_value": None, "vote": 8.0, "flag": True, "off": False,
            "items": ["a", "b"], "mapping": {"k": "v"}, "zero": 0, "empty": "", "big": 12345678901234,
            "small": 0.1, "neg": -3, "text_num": "007", "spaces": "  padded  "},
}

RENDER_TEMPLATES: list[tuple[str, str]] = [
    ("movie_default", "<MOVIE_RENAME_FORMAT>"),
    ("tv_default", "<TV_RENAME_FORMAT>"),
    ("if_year", "{{title}}{% if year %} ({{year}}){% endif %}"),
    ("if_elif_else", "{% if year and tmdbid %}{{title}} ({{year}}) [{{tmdbid}}]{% elif year %}{{title}} ({{year}}){% else %}{{title}}{% endif %}"),
    ("inline_if", "{{ title if year else 'no-year' }}"),
    ("not_and_or", "{% if not part and (year or tmdbid) %}ok{% else %}no{% endif %}"),
    ("in_operator", "{% if 'BluRay' in edition %}BD{% else %}other{% endif %}"),
    ("default_missing", "{{ missing | default('未知') }}"),
    ("default_present", "{{ title | default('未知') }}"),
    ("default_empty", "{{ empty | default('x') }}"),
    ("default_empty_boolean", "{{ empty | default('x', true) }}"),
    ("default_none", "{{ none_value | default('n') }}"),
    ("default_alias_d", "{{ missing | d('y') }}"),
    ("replace", "{{ en_title | replace(' ', '.') }}"),
    ("replace_chain_lower", "{{ en_title | replace(' ', '.') | lower }}"),
    ("replace_count", "{{ en_title | replace('e', 'E', 1) }}"),
    ("upper", "{{ en_title | upper }}"),
    ("title_filter", "{{ 'the legend of 1900' | title }}"),
    ("capitalize", "{{ 'hELLO world' | capitalize }}"),
    ("trim", "[{{ spaces | trim }}]"),
    ("length", "{{ title | length }}"),
    ("slice_head", "{{ title[:2] }}"),
    ("slice_range", "{{ en_title[0:3] }}"),
    ("slice_tail", "{{ en_title[-4:] }}"),
    ("slice_step", "{{ en_title[::2] }}"),
    ("index_char", "{{ title[1] }}"),
    ("string_filter_int", "{{ tmdbid | string }}"),
    ("string_filter_season", "S{{ season | string }}"),
    ("string_concat", "{{ (season | string) ~ 'x' }}"),
    ("int_filter", "{{ season | int }}"),
    ("int_arith", "{{ (season | int) + 1 }}"),
    ("int_bad", "{{ title | int }}"),
    ("format_pad", "S{{ '%02d' | format(season | int) }}E{{ '%02d' | format(episode | int) }}"),
    ("format_pad3", "{{ '%03d' | format(episode | int) }}"),
    ("format_str", "{{ '%s - %s' | format(title, year) }}"),
    ("format_float", "{{ '%.1f' | format(vote_average) }}"),
    ("pad_condition", "Season {% if season | int < 10 %}0{% endif %}{{ season }}"),
    ("zfill_method", "S{{ season.zfill(2) }}"),
    ("str_format_method", "S{{ '{:02d}'.format(season | int) }}"),
    ("percent_operator", "S{{ '%02d' % (season | int) }}"),
    ("tilde_concat", "{{ title ~ ' (' ~ year ~ ')' }}"),
    ("join_list", "{{ [title, year] | join(' - ') }}"),
    ("first_last", "{{ title | first }}{{ title | last }}"),
    ("split_method", "{{ actors.split('、 ')[0] }}"),
    ("startswith_method", "{{ title.startswith('海') }}"),
    ("upper_method", "{{ en_title.upper() }}"),
    ("replace_method", "{{ en_title.replace(' ', '_') }}"),
    ("strip_method", "[{{ spaces.strip() }}]"),
    ("set_block", "{% set full = title ~ '!' %}{{ full }}"),
    ("comment", "{{ title }}{# 注释 #}"),
    ("whitespace_control", "{{ title }}  {%- if year -%}  ({{ year }})  {%- endif %}"),
    ("trailing_newline", "{{ title }}\n"),
    ("two_trailing_newlines", "{{ title }}\n\n"),
    ("leading_newline_block", "{% if year %}\n{{ year }}{% endif %}"),
    ("raw_block", "{% raw %}{{ title }}{% endraw %}"),
    ("html_not_escaped", "{{ '<a&b>' }}"),
    ("missing_variable", "[{{ missing }}]"),
    ("missing_attribute", "{{ missing.attr }}"),
    ("missing_iteration", "{% for x in missing %}{{ x }}{% endfor %}done"),
    ("defined_test", "{% if tmdbid is defined %}d{% endif %}{% if missing is undefined %}u{% endif %}"),
    ("for_loop", "{% for x in items %}{{ loop.index }}={{ x }};{% endfor %}"),
    ("value_none", "{{ none_value }}"),
    ("value_bool", "{{ flag }}/{{ off }}"),
    ("value_float_int", "{{ vote }}"),
    ("value_float_small", "{{ small }}"),
    ("value_float_expr", "{{ 1 / 3 }}"),
    ("value_int_big", "{{ big }}"),
    ("value_list", "{{ items }}"),
    ("value_dict", "{{ mapping }}"),
    ("value_zero", "{{ zero }}"),
    ("arith_float", "{{ vote_average * 10 }}"),
    ("floordiv", "{{ tmdbid // 1000 }}"),
    ("compare_bool", "{{ (year | int) > 2000 }}"),
    ("text_number", "{{ text_num | int }}"),
    ("syntax_error_unclosed", "{{ title "),
    ("syntax_error_if", "{% if %}x{% endif %}"),
    ("unknown_filter", "{{ title | nosuchfilter }}"),
    ("unknown_method_call", "{{ title.nosuchmethod() }}"),
    ("path_with_slashes", "{{ category }}/{{ title }}/{{ title }}{{ fileExt }}"),
    ("non_ascii_slice", "{{ title[1:] }}"),
    ("truncate_filter", "{{ en_title | truncate(9) }}"),
    ("round_filter", "{{ vote_average | round }}"),
    ("abs_filter", "{{ neg | abs }}"),
    ("lower_none", "{{ none_value | lower }}"),
]

# get_rename_path：模拟插件（见 child_render 的 PLUGINS）。
RENAME_CASES: list[dict[str, Any]] = [
    {"name": "no_listener", "plugin": "none", "template": "{{title}}{% if effect %} {{effect}}{% endif %}",
     "rename_dict": {"title": "Foo"}, "source_path": "/downloads/foo.mkv"},
    {"name": "build_adds_field", "plugin": "build_add", "template": "{{title}}{% if effect %} {{effect}}{% endif %}",
     "rename_dict": {"title": "Foo"}, "source_path": "/downloads/foo.mkv",
     "source_item": {"storage": "local", "path": "/downloads/foo.mkv", "type": "file", "name": "foo.mkv",
                     "extension": "mkv"}},
    {"name": "build_replaces_dict", "plugin": "build_replace",
     "template": "{{title}}{% if codec %} {{codec}}{% endif %}", "rename_dict": {"title": "Foo"},
     "source_path": "/downloads/foo.mkv"},
    {"name": "build_without_source", "plugin": "build_add", "template": "{{title}}{% if effect %} {{effect}}{% endif %}",
     "rename_dict": {"title": "Foo"}},
    {"name": "rename_updates", "plugin": "rename_upper", "template": "{{title}}/{{title}}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library/电影"},
    {"name": "rename_not_flagged", "plugin": "rename_unflagged", "template": "{{title}}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library"},
    {"name": "rename_empty_string", "plugin": "rename_empty", "template": "{{title}}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library"},
    {"name": "rename_escapes_root", "plugin": "rename_escape", "template": "{{title}}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library"},
    {"name": "rename_absolute", "plugin": "rename_absolute", "template": "{{title}}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library"},
    {"name": "build_and_rename", "plugin": "both", "template": "{{title}}{% if effect %}.{{effect}}{% endif %}{{fileExt}}",
     "rename_dict": {"title": "Foo", "fileExt": ".mkv"}, "path": "/library", "source_path": "/d/foo.mkv"},
    {"name": "template_parent_escape", "plugin": "none", "template": "../{{title}}", "rename_dict": {"title": "Foo"},
     "path": "/library"},
    {"name": "template_absolute", "plugin": "none", "template": "/etc/{{title}}", "rename_dict": {"title": "Foo"},
     "path": "/library"},
    {"name": "template_dot_segments", "plugin": "none", "template": "./{{title}}//x/./{{title}}.mkv",
     "rename_dict": {"title": "Foo"}, "path": "/library/"},
    {"name": "template_without_root", "plugin": "none", "template": "../{{title}}/", "rename_dict": {"title": "Foo"}},
    {"name": "template_empty_render", "plugin": "none", "template": "{{ missing }}", "rename_dict": {},
     "path": "/library"},
    {"name": "template_syntax_error", "plugin": "none", "template": "{% if %}", "rename_dict": {}, "path": "/library"},
    {"name": "windows_root", "plugin": "none", "template": "{{title}}.mkv", "rename_dict": {"title": "Foo"},
     "path": "D:/Media"},
]

WITHIN_ROOT_CASES: list[tuple[str, str]] = [
    ("/library", "/library/a/b.mkv"),
    ("/library", "/library"),
    ("/library", "/library/../etc"),
    ("/library", "/other/x"),
    ("/library", "/library2/x"),
    ("/library/", "/library/x"),
    ("D:/Media", "D:/Media/x.mkv"),
    ("D:/Media", "d:/media/x.mkv"),
    ("D:/Media", "E:/x.mkv"),
    ("/", "/x"),
    ("/library", "library/x"),
]

# ---------------------------------------------------------------------------
# 目录规则输入
# ---------------------------------------------------------------------------
DIRECTORIES: list[dict[str, Any]] = [
    {"name": "电影-外语", "priority": 2, "storage": "local", "download_path": "/downloads/movies", "media_type": "电影",
     "media_category_id": "movie-foreign", "media_category": "外语电影", "monitor_type": "monitor",
     "transfer_type": "link", "library_path": "/library/movies", "library_storage": "local", "renaming": True,
     "library_type_folder": True, "library_category_folder": True},
    {"name": "电影", "priority": 3, "storage": "local", "download_path": "/downloads/movies", "media_type": "电影",
     "monitor_type": "downloader", "transfer_type": "copy", "library_path": "/media2/movies",
     "library_storage": "local", "library_category_folder": True},
    {"name": "剧集", "priority": 1, "storage": "local", "download_path": "/downloads/tv", "media_type": "电视剧",
     "monitor_type": "monitor", "library_path": "/library/tv", "library_storage": "local",
     "library_type_folder": True, "library_category_folder": True, "download_type_folder": True,
     "download_category_folder": True},
    {"name": "通用", "priority": None, "download_path": "/downloads", "library_path": "/library/all",
     "library_storage": "local", "download_type_folder": True, "download_category_folder": True,
     "library_type_folder": True},
    {"name": "网盘", "priority": 5, "storage": "alist", "download_path": "/cloud/dl", "monitor_type": "monitor",
     "library_path": "/cloud/lib", "library_storage": "alist", "library_category_folder": True},
    {"name": "动漫固定", "priority": 4, "storage": "local", "download_path": "/downloads/anime", "media_type": "电视剧",
     "media_category_id": "anime-jp", "monitor_type": "monitor", "library_path": "/library/anime",
     "library_category_folder": True, "download_category_folder": True},
    {"name": "旧路径分类", "priority": 6, "download_path": "/downloads/legacy", "media_type": "电影",
     "media_category": "华语电影", "monitor_type": "monitor", "library_path": "/library/legacy",
     "library_category_folder": True, "library_type_folder": True},
    {"name": "失效ID", "priority": 7, "download_path": "/downloads/stale", "media_type": "电视剧",
     "media_category_id": "tv-off", "media_category": "停用旧", "monitor_type": "monitor",
     "library_path": "/library/stale", "library_category_folder": True},
    {"name": "Windows", "priority": 8, "storage": "local", "download_path": "D:/Downloads", "library_path": "E:/Media",
     "monitor_type": "monitor"},
    {"name": "仅下载", "priority": 9, "download_path": "/downloads/only", "media_type": "movie"},
    {"name": "仅媒体库", "priority": -1, "library_path": "/library/only", "monitor_type": "monitor",
     "media_type": "电视剧", "library_type_folder": True},
]

STORAGES: list[dict[str, Any]] = [
    {"id": "local", "type": "local", "name": "本地", "config": {}},
    {"id": "nas-alist", "type": "alist", "name": "网盘", "config": {}},
]

DIR_MEDIA: dict[str, dict[str, Any] | None] = {
    "movie_foreign": {"type": "电影", "title": "海上钢琴师", "year": "1998", "category": "外语电影"},
    "movie_cn": {"type": "电影", "title": "霸王别姬", "year": "1993", "category": "华语电影"},
    "movie_nocat": {"type": "电影", "title": "无分类"},
    "movie_typed_cat": {"type": "电影", "title": "合集片", "category": "电影/合集"},
    "movie_type_only_cat": {"type": "电影", "title": "只有类型", "category": "电影"},
    "tv_anime": {"type": "电视剧", "title": "葬送的芙莉莲", "category": "动漫/日番"},
    "tv_cn": {"type": "电视剧", "title": "繁花", "category": "国产剧"},
    "tv_plain": {"type": "电视剧", "title": "某剧"},
    "tv_stale": {"type": "电视剧", "title": "旧分类", "category": "停用旧"},
    "tv_bad_cat": {"type": "电视剧", "title": "坏分类", "category": "../x"},
    "collection": {"type": "系列", "title": "合集"},
    "unknown_type": {"title": "无类型"},
    "none": None,
}

MEDIA_ROOT_CASES: list[tuple[str, str]] = [
    ("<MOVIE_RENAME_FORMAT>", "海上钢琴师 (1998)/海上钢琴师 (1998) - 1080p.mkv"),
    ("<TV_RENAME_FORMAT>", "绝命毒师 (2008)/Season 2/绝命毒师 - S02E03 - 第 3 集.mkv"),
    ("{{title}}/{{title}}{{fileExt}}", "a/b.mkv"),
    ("{{year}}/{{title}} ({{year}})/{{title}}{{fileExt}}", "1998/海上钢琴师 (1998)/海上钢琴师.mkv"),
    ("{{category}}/{{title}}/Season {{season}}/{{title}} {{season_episode}}{{fileExt}}", "动漫/日番/芙莉莲/Season 1/芙莉莲 S01E05.mp4"),
    ("{{title}} {{season_fmt}}/{{title}} {{season_episode}}{{fileExt}}", "X S01/X S01E01.mkv"),
    ("{{title}}{{fileExt}}", "x.mkv"),
    ("Movies/{{title}}{{fileExt}}", "Movies/x.mkv"),
    ("{{videoFormat}}/{{title}}/{{title}}{{fileExt}}", "1080p/x/x.mkv"),
    ("{{title}}/{{title}}/{{title}}{{fileExt}}", "a/b.mkv"),
    ("{{title}}/{{title}}{{fileExt}}", "x.mkv"),
    ("", "x.mkv"),
    ("{{ title }}/{{ season }}/{{ title }}{{fileExt}}", "t/1/t.mkv"),
    ("{{title}}{% if year %} ({{year}}){% endif %}/{{title_year}}/{{title}}{{fileExt}}", "a (1)/b/c.mkv"),
]

# get_dir：dirs 为空表示使用 DIRECTORIES 全集。
GET_DIR_CASES: list[dict[str, Any]] = [
    {"media": "movie_foreign"},
    {"media": "movie_foreign", "include_unsorted": True},
    {"media": "movie_cn"},
    {"media": "movie_nocat"},
    {"media": "movie_nocat", "src_path": "/downloads/movies/x.mkv"},
    {"media": "movie_nocat", "src_path": "/downloads/movies/x.mkv", "storage": "local"},
    {"media": "movie_nocat", "src_path": "/elsewhere/x.mkv"},
    {"media": "tv_anime"},
    {"media": "tv_anime", "src_path": "/downloads/tv/x.mkv"},
    {"media": "tv_plain"},
    {"media": "tv_plain", "target_storage": "alist"},
    {"media": "tv_plain", "storage": "alist"},
    {"media": "tv_stale"},
    {"media": "tv_bad_cat"},
    {"media": "unknown_type"},
    {"media": "none"},
    {"media": "none", "include_unsorted": True},
    {"media": "collection"},
    {"media": "movie_nocat", "dest_path": "/media2/movies"},
    {"media": "movie_foreign", "dest_path": "/nowhere"},
    {"media": "tv_cn", "storage": "local", "target_storage": "local", "src_path": "/downloads/tv/a/b.mkv"},
    {"media": "movie_nocat", "src_path": "D:/Downloads/x.mkv", "storage": "local"},
]

SAVE_PATH_CASES: list[tuple[str, str]] = [
    ("movie_foreign", "/downloads/movies"),
    ("movie_nocat", "/downloads/movies"),
    ("movie_nocat", "/downloads/movies/"),
    ("movie_nocat", "/downloads/movies/sub"),
    ("tv_plain", "/downloads/tv"),
    ("tv_anime", "/downloads/anime"),
    ("tv_plain", "alist:/cloud/dl"),
    ("tv_plain", "/cloud/dl"),
    ("movie_nocat", "D:/Downloads"),
    ("movie_nocat", "D:\\Downloads"),
    ("movie_nocat", "/downloads/../downloads/movies"),
    ("movie_nocat", "relative/path"),
    ("movie_nocat", ""),
    ("none", "/downloads"),
    ("tv_stale", "/downloads/stale"),
]

TASK_PATH_CASES: list[tuple[str, str]] = [
    ("movie_nocat", "/downloads/movies/Movie.2020"),
    ("movie_foreign", "/downloads/movies/Movie.2020"),
    ("tv_plain", "/downloads/tv/Show/Season 1"),
    ("tv_plain", "/downloads/other"),
    ("tv_anime", "/downloads/anime/x"),
    ("tv_plain", "alist:/cloud/dl/x"),
    ("movie_nocat", "D:/Downloads/x"),
    ("movie_nocat", "/nowhere"),
    ("none", "/downloads/only/x"),
]

RESOLVE_CASES: list[dict[str, Any]] = [
    {"path_snapshot": None},
    {"path_snapshot": ""},
    {"path_snapshot": "外语电影"},
    {"path_snapshot": " 动漫 / 日番 "},
    {"path_snapshot": ["动漫", " 日番"]},
    {"path_snapshot": "a//b"},
    {"path_snapshot": "../x"},
    {"path_snapshot": "a/CON.txt"},
    {"path_snapshot": "a/b./c"},
    {"path_snapshot": "a:b"},
    {"path_snapshot": "a/b/c/d/e"},
    {"path_snapshot": "x" * 65},
    {"path_snapshot": "/".join(["y" * 60] * 4) + "/z"},
    {"path_snapshot": ["ok", 3]},
    {"category_id": "movie-foreign"},
    {"category_id": " movie-foreign ", "media_type": "电影"},
    {"category_id": "movie-foreign", "media_type": "tv"},
    {"category_id": "movie-foreign", "media_type": "电视剧", "path_snapshot": "旧路径"},
    {"category_id": "missing-id", "path_snapshot": "兼容"},
    {"category_id": "missing-id"},
    {"category_id": "tv-off", "path_snapshot": "停用旧"},
    {"category_id": "tv-bad"},
    {"category_id": "tv-bad", "path_snapshot": "../bad"},
    {"category_id": "anime-jp", "media_type": "未知"},
    {"category_id": "anime-jp", "no_policy": True},
    {"category_id": "anime-jp", "path_snapshot": "旧", "no_policy": True},
]

BELOW_TYPE_CASES: list[dict[str, Any]] = [
    {"segments": ["电影", "合集"], "media_type": "电影", "type_folder_enabled": True},
    {"segments": ["电影", "合集"], "media_type": "电影", "type_folder_enabled": False},
    {"segments": ["电影"], "media_type": "movie", "type_folder_enabled": True},
    {"segments": ["电视剧", "国产"], "media_type": "电影", "type_folder_enabled": True},
    {"segments": ["外语电影"], "media_type": None, "type_folder_enabled": True},
    {"segments": [], "media_type": "电影", "type_folder_enabled": True},
    {"segments": [".."], "media_type": "电影", "type_folder_enabled": True},
]

MEDIA_TYPE_VALUES: list[Any] = ["电影", "电视剧", "movie", " TV ", "tv", "系列", "未知", "", None, "动漫", "Movie"]

# ---------------------------------------------------------------------------
# 整理目标（plan_transfer 预览）
# ---------------------------------------------------------------------------
def _file(path: str, kind: str = "file", storage: str = "local") -> dict[str, Any]:
    name = path.rstrip("/").rsplit("/", 1)[-1]
    item: dict[str, Any] = {"storage": storage, "path": path, "type": kind, "name": name}
    if kind == "file" and "." in name:
        item["extension"] = name.rsplit(".", 1)[-1]
        item["basename"] = name.rsplit(".", 1)[0]
    else:
        item["basename"] = name
    return item


TV_SIMPLE = {"type": "电视剧", "title": "绝命毒师", "year": "2008", "tmdb_id": 1396}
MOVIE_SIMPLE = {"type": "电影", "title": "测试电影", "year": "2026", "tmdb_id": 7}
TARGET_CASES: list[dict[str, Any]] = [
    {"name": "tv_media_file", "fileitem": _file("/dl/Breaking.Bad.S02E03.720p.WEB-DL.mkv"),
     "meta": {"title": "Breaking.Bad.S02E03.720p.WEB-DL.mkv"}, "media": TV_SIMPLE, "episodes": EPISODES_BB_S2},
    {"name": "tv_subtitle_chs_default", "fileitem": _file("/dl/Breaking.Bad.S02E03.chs.srt"),
     "meta": {"title": "Breaking.Bad.S02E03.chs.srt"}, "media": TV_SIMPLE},
    {"name": "tv_subtitle_chs_not_default", "fileitem": _file("/dl/Breaking.Bad.S02E03.chs.srt"),
     "meta": {"title": "Breaking.Bad.S02E03.chs.srt"}, "media": TV_SIMPLE, "settings": {"DEFAULT_SUB": "eng"}},
    {"name": "tv_subtitle_traditional", "fileitem": _file("/dl/24.Hours.S02E01.繁体中文.ass"),
     "meta": {"title": "24.Hours.S02E01.繁体中文.ass"}, "media": TV_SIMPLE, "settings": {"DEFAULT_SUB": "zh-tw"}},
    {"name": "tv_subtitle_eng", "fileitem": _file("/dl/Breaking.Bad.S02E03.eng.ass"),
     "meta": {"title": "Breaking.Bad.S02E03.eng.ass"}, "media": TV_SIMPLE, "settings": {"DEFAULT_SUB": "eng"}},
    {"name": "tv_subtitle_jpn", "fileitem": _file("/dl/Show [jpn].S01E01.srt"),
     "meta": {"title": "Show [jpn].S01E01.srt"}, "media": TV_SIMPLE},
    {"name": "tv_subtitle_unknown_lang", "fileitem": _file("/dl/Breaking.Bad.S02E03.srt"),
     "meta": {"title": "Breaking.Bad.S02E03.srt"}, "media": TV_SIMPLE},
    {"name": "movie_audio_track", "fileitem": _file("/dl/Test.Movie.2026.DTS.mka"),
     "meta": {"title": "Test.Movie.2026.DTS.mka"}, "media": MOVIE_SIMPLE},
    {"name": "movie_image_keeps_name", "fileitem": _file("/dl/poster.jpg"), "meta": {"title": "poster.jpg"},
     "media": MOVIE_SIMPLE},
    {"name": "tv_image_with_episode", "fileitem": _file("/dl/Breaking.Bad.S02E03-thumb.jpg"),
     "meta": {"title": "Breaking.Bad.S02E03-thumb.jpg"}, "media": TV_SIMPLE},
    {"name": "tv_special_extra_skipped", "fileitem": _file("/dl/[Group] Show - NCOP1 [1080p].mkv"),
     "meta": {"title": "[Group] Show - NCOP1 [1080p].mkv", "set": {"begin_episode": None, "end_episode": None}},
     "media": TV_SIMPLE},
    {"name": "tv_missing_episode_rejected", "fileitem": _file("/dl/Breaking.Bad.Behind.mkv"),
     "meta": {"title": "Breaking.Bad.Behind.mkv", "set": {"type": "电视剧"}}, "media": TV_SIMPLE},
    {"name": "tv_multi_episode_normalized", "fileitem": _file("/dl/Friends.S01E01-E03.mkv"),
     "meta": {"title": "Friends.S01E01-E03.mkv"}, "media": TV_SIMPLE},
    {"name": "tv_two_episodes_kept", "fileitem": _file("/dl/Friends.S01E01-E02.mkv"),
     "meta": {"title": "Friends.S01E01-E02.mkv"}, "media": TV_SIMPLE},
    {"name": "tv_season_zero", "fileitem": _file("/dl/Show.S00E02.mkv"), "meta": {"title": "Show.S00E02.mkv"},
     "media": TV_SIMPLE},
    {"name": "tv_bluray_disk_from_part", "fileitem": _file("/downloads/Breaking Bad Season 2 - Disk 1", "dir"),
     "meta": {"title": "Breaking Bad Season 2 - Disk 1", "set": {"type": "电视剧", "begin_season": 2,
              "begin_episode": None, "part": "Disk1"}}, "media": TV_SIMPLE},
    {"name": "tv_bluray_s01d01", "fileitem": _file("/downloads/BREAKING_BAD_S01D01", "dir"),
     "meta": {"title": "BREAKING_BAD_S01D01", "set": {"type": "电视剧", "begin_season": 1, "begin_episode": None,
              "part": None}}, "media": TV_SIMPLE},
    {"name": "tv_bluray_fallback_name", "fileitem": _file("/downloads/Breaking Bad Season 3 Bonus Disc", "dir"),
     "meta": {"title": "Breaking Bad Season 3 Bonus Disc", "set": {"type": "电视剧", "begin_season": 3,
              "begin_episode": None, "part": None}}, "media": TV_SIMPLE},
    {"name": "tv_bluray_dvd_name", "fileitem": _file("/downloads/Show DVD-02", "dir"),
     "meta": {"title": "Show DVD-02", "set": {"type": "电视剧", "begin_season": 1, "begin_episode": None,
              "part": None}}, "media": TV_SIMPLE},
    {"name": "movie_bluray_dir", "fileitem": _file("/downloads/Test Movie Disc 1", "dir"),
     "meta": {"title": "Test Movie Disc 1", "set": {"type": "电影", "part": "Disc1"}}, "media": MOVIE_SIMPLE},
    {"name": "movie_file_no_rename", "fileitem": _file("/dl/Some.Movie.mkv"), "meta": {"title": "Some.Movie.mkv"},
     "media": MOVIE_SIMPLE, "need_rename": False},
    {"name": "dir_no_rename", "fileitem": _file("/dl/Some Dir", "dir"), "meta": {"title": "Some Dir"},
     "media": MOVIE_SIMPLE, "need_rename": False},
    {"name": "single_level_format", "fileitem": _file("/dl/Test.Movie.2026.mkv"),
     "meta": {"title": "Test.Movie.2026.mkv"}, "media": MOVIE_SIMPLE,
     "settings": {"MOVIE_RENAME_FORMAT": "{{title}}{{fileExt}}"}},
    {"name": "format_escapes_root", "fileitem": _file("/dl/Test.Movie.2026.mkv"),
     "meta": {"title": "Test.Movie.2026.mkv"}, "media": MOVIE_SIMPLE,
     "settings": {"MOVIE_RENAME_FORMAT": "../{{title}}/{{title}}{{fileExt}}"}},
    {"name": "format_normalized_separators", "fileitem": _file("/dl/Test.Movie.2026.mkv"),
     "meta": {"title": "Test.Movie.2026.mkv"}, "media": MOVIE_SIMPLE,
     "settings": {"MOVIE_RENAME_FORMAT": "\\\\{{title}}\\{{year}}//{{title}}{{fileExt}}/"}},
    {"name": "format_trailing_slash_dir", "fileitem": _file("/dl/Test Movie Dir", "dir"),
     "meta": {"title": "Test Movie Dir"}, "media": MOVIE_SIMPLE,
     "settings": {"MOVIE_RENAME_FORMAT": "{{title}}/{{part}}/{{title}}{{fileExt}}"}},
    {"name": "tv_custom_category_format", "fileitem": _file("/dl/Breaking.Bad.S02E03.mkv"),
     "meta": {"title": "Breaking.Bad.S02E03.mkv"}, "media": {**TV_SIMPLE, "category": "欧美剧"},
     "settings": {"TV_RENAME_FORMAT": "{{category}}/{{title}}/Season {{season}}/{{title}} {{season_episode}}{{fileExt}}"}},
    {"name": "tv_subtitle_image_ass_default_ja", "fileitem": _file("/dl/Show.S01E01.日本語.ass"),
     "meta": {"title": "Show.S01E01.日本語.ass"}, "media": TV_SIMPLE, "settings": {"DEFAULT_SUB": "ja"}},
]

SUBTITLE_NAMES: list[str] = [
    "24.Hours.S02E01.繁体中文", "24.Hours.S02E01.简体中文", "Show.S01E01.chs", "Show.S01E01.cht", "Show.S01E01.zh-cn",
    "Show.S01E01.zh_tw", "Show.S01E01.sc", "Show.S01E01.tc", "Show.S01E01.chs&eng", "Show.S01E01.eng&chs",
    "Show.S01E01.jpn_chs", "Show.S01E01.ja", "Show.S01E01.jap&eng", "Show.S01E01.eng", "Show.S01E01.English",
    "Show.S01E01.中英双语", "Show.S01E01.双语字幕", "Show.S01E01.gb", "Show.S01E01.big5", "Show.S01E01.gb2312",
    "Show.S01E01.JPSC", "Show.S01E01.JPTC", "Show.S01E01.日本語", "Show.S01E01", "Show [chs] S01E01",
    "Show (CHT) S01E01", "Show.S01E01.zho", "Show.S01E01.简", "Show.S01E01.繁", "Show.S01E01.中文字幕",
    "Show.S01E01.繁体中字", "Show.S01E01.sc_jp", "Show.S01E01.tc_jp", "Show.S01E01.cn", "Show.S01E01.zh",
]

DISC_NAMES: list[Any] = ["Disc1", "disk 02", "DVD-3", "CD_004", "Disc", "BD1", None, "", "Season 2 - Disk 1",
                         "disc1000"]

# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------
# 识别替身：按 MetaInfo.name 查表（找不到时识别失败）。
API_MEDIA: dict[str, dict[str, Any]] = {
    "The Legend Of 1900": {**MOVIE_1900},
    "Breaking Bad": {**TV_BB, "season": None, "category": "欧美剧"},
    "葬送的芙莉莲": {"type": "电视剧", "title": "葬送的芙莉莲", "year": "2023", "tmdb_id": 209867, "category": "动漫/日番",
                "media_source": "themoviedb", "media_id": "209867", "episode_group": "64a3f1"},
    "Bad Category": {"type": "电影", "title": "坏分类", "year": "2001", "category": "../x"},
    "Severance": {"type": "电视剧", "title": "人生切割术", "year": "2022", "tmdb_id": 95396, "season": None},
}
# TMDB 集信息替身：键为 "tmdbid/季/剧集组"。
API_EPISODES: dict[str, list[dict[str, Any]]] = {
    "1396/2/": EPISODES_BB_S2,
    "209867/1/64a3f1": [{"episode_number": 5, "name": "死者的幻影", "air_date": "2023-10-06"}],
}

API_DIRECTORIES: list[dict[str, Any]] = [
    {"name": "电影库", "priority": 1, "storage": "local", "download_path": "<root>/downloads", "media_type": "电影",
     "monitor_type": "monitor", "transfer_type": "copy", "library_path": "<root>/library/movies",
     "library_storage": "local", "renaming": True, "library_type_folder": True, "library_category_folder": True},
    {"name": "动漫库", "priority": 2, "storage": "local", "download_path": "<root>/downloads", "media_type": "电视剧",
     "media_category_id": "anime-jp", "monitor_type": "monitor", "transfer_type": "copy",
     "library_path": "<root>/library/anime", "library_storage": "local", "library_category_folder": True},
]


def call(method: str, path: str, *, query: dict[str, Any] | None = None, body: Any = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": method, "path": path}
    if query is not None:
        out["query"] = query
    if body is not None:
        out["body"] = body
    return out


API_SCENARIOS: list[dict[str, Any]] = [
    {"name": "query_name", "settings": {}, "requests": [
        call("GET", "/transfer/name", query={"path": "/downloads/The.Legend.of.1900.1998.1080p.BluRay.x264.mkv",
                                            "filetype": "file"}),
        call("GET", "/transfer/name", query={"path": "/downloads/The.Legend.of.1900.1998.1080p.BluRay.x264.mkv",
                                            "filetype": "dir"}),
        call("GET", "/transfer/name", query={"path": "/downloads/Breaking.Bad.S02E03.720p.WEB-DL.mkv",
                                            "filetype": "file"}),
        call("GET", "/transfer/name", query={"path": "/downloads/Breaking.Bad.S02E03.720p.WEB-DL.mkv",
                                            "filetype": "dir"}),
        call("GET", "/transfer/name", query={"path": "/downloads/[ANi] 葬送的芙莉莲 - 05 [1080P][Baha][WEB-DL].mp4",
                                            "filetype": "file"}),
        call("GET", "/transfer/name", query={"path": "/downloads/Severance.S02E09.ass", "filetype": "file"}),
        call("GET", "/transfer/name", query={"path": "/downloads/Unknown.Thing.2001.mkv", "filetype": "file"}),
        call("GET", "/transfer/name", query={"path": "/downloads/Breaking.Bad.S02E03.mkv"}),
        call("GET", "/transfer/name", query={"filetype": "file"}),
    ]},
    {"name": "query_name_single_level_format",
     "settings": {"MOVIE_RENAME_FORMAT": "{{title}} - {{year}}{{fileExt}}"}, "requests": [
        call("GET", "/transfer/name", query={"path": "/downloads/The.Legend.of.1900.1998.mkv", "filetype": "dir"}),
        call("GET", "/transfer/name", query={"path": "/downloads/The.Legend.of.1900.1998.mkv", "filetype": "file"}),
    ]},
    {"name": "query_name_template_error", "settings": {"MOVIE_RENAME_FORMAT": "{{title}}/{% if %}"}, "requests": [
        call("GET", "/transfer/name", query={"path": "/downloads/The.Legend.of.1900.1998.mkv", "filetype": "file"}),
    ]},
    {"name": "preview", "settings": {}, "requests": [
        call("GET", "/transfer/name/preview", query={"title": "The.Legend.of.1900.1998.1080p.BluRay.x264-CHD"}),
        call("GET", "/transfer/name/preview", query={"title": "/downloads/The.Legend.of.1900.1998.1080p.mkv",
                                                    "media_source": "themoviedb", "media_id": "10376",
                                                    "mtype": "电影"}),
        call("GET", "/transfer/name/preview", query={"title": "C:\\downloads\\The.Legend.of.1900.1998.mkv"}),
        call("GET", "/transfer/name/preview", query={"title": "Breaking.Bad.S02E03.720p.WEB-DL.mkv"}),
        call("GET", "/transfer/name/preview", query={"title": "/downloads/Breaking.Bad.S02E03.nfo"}),
        call("GET", "/transfer/name/preview", query={"title": "[ANi] 葬送的芙莉莲 - 05 [1080P][Baha][WEB-DL].mp4"}),
        call("GET", "/transfer/name/preview", query={"title": "Some.Other.Name.2001.mkv",
                                                    "custom_words": "Some.Other.Name => The.Legend.of.1900"}),
        call("GET", "/transfer/name/preview", query={"title": "Breaking.Bad.S02E03.mkv", "subtitle": "第3集",
                                                    "media_source": "tmdb", "media_id": "1396"}),
        call("GET", "/transfer/name/preview", query={"title": "Breaking.Bad.S02E03.mkv", "media_id": "1396"}),
        call("GET", "/transfer/name/preview", query={"title": "Unknown.Thing.2001.mkv"}),
        call("GET", "/transfer/name/preview", query={"title": "Bad.Category.2001.mkv"}),
        call("GET", "/transfer/name/preview", query={"title": "x", "mtype": "动画"}),
        call("GET", "/transfer/name/preview", query={"title": "x", "media_source": "Bad Source"}),
        call("GET", "/transfer/name/preview", query={}),
        call("GET", "/transfer/name/preview", query={"title": "http://example.com/The.Legend.of.1900.1998.mkv"}),
    ]},
    {"name": "preview_template_error", "settings": {"TV_RENAME_FORMAT": "{{title}}/{{ season | nosuchfilter }}"},
     "requests": [
        call("GET", "/transfer/name/preview", query={"title": "Breaking.Bad.S02E03.mkv"}),
        call("GET", "/transfer/name/preview", query={"title": "The.Legend.of.1900.1998.mkv"}),
    ]},
    {"name": "preview_escaping_template", "settings": {"MOVIE_RENAME_FORMAT": "../{{title}}/{{title}}{{fileExt}}"},
     "requests": [
        call("GET", "/transfer/name/preview", query={"title": "The.Legend.of.1900.1998.mkv"}),
    ]},
]

# 递归改名：目录树与请求（只用超级用户）。
RENAME_TREE: list[dict[str, Any]] = [
    {"path": "downloads", "type": "dir"},
    {"path": "downloads/Show", "type": "dir"},
    {"path": "downloads/Show/Breaking.Bad.S02E03.720p.WEB-DL.mkv", "type": "file", "content": "v"},
    {"path": "downloads/Show/Breaking.Bad.S02E03.chs.srt", "type": "file", "content": "s"},
    {"path": "downloads/Show/notes.txt", "type": "file", "content": "n"},
    {"path": "downloads/Show/Extras", "type": "dir"},
    {"path": "downloads/Show/Extras/Breaking.Bad.S02E01.mka", "type": "file", "content": "a"},
    {"path": "downloads/Mixed", "type": "dir"},
    {"path": "downloads/Mixed/Unknown.Thing.2001.mkv", "type": "file", "content": "u"},
    {"path": "downloads/Clash", "type": "dir"},
    {"path": "downloads/Clash/The.Legend.of.1900.1998.mkv", "type": "file", "content": "c"},
    {"path": "downloads/Clash/海上钢琴师 (1998) - 1080p.mkv", "type": "dir"},
    {"path": "downloads/Clash/海上钢琴师 (1998).mkv", "type": "dir"},
    {"path": "downloads/Clash/海上钢琴师 (1998).mkv/keep", "type": "file", "content": "k"},
]


def _item(path: str, kind: str) -> dict[str, Any]:
    name = path.rsplit("/", 1)[-1]
    return {"storage": "local", "path": path, "type": kind, "name": name}


RENAME_SCENARIOS: list[dict[str, Any]] = [
    {"name": "recursive_rename_media_files", "requests": [
        call("POST", "/storage/rename", query={"new_name": "Breaking Bad S02", "recursive": "true"},
             body=_item(f"{R}/downloads/Show", "dir")),
    ]},
    {"name": "recursive_rename_unrecognized", "requests": [
        call("POST", "/storage/rename", query={"new_name": "Mixed2", "recursive": "true"},
             body=_item(f"{R}/downloads/Mixed", "dir")),
    ]},
    {"name": "recursive_rename_target_exists", "requests": [
        call("POST", "/storage/rename", query={"new_name": "Clash2", "recursive": "true"},
             body=_item(f"{R}/downloads/Clash", "dir")),
    ]},
    {"name": "non_recursive_rename", "requests": [
        call("POST", "/storage/rename", query={"new_name": "Show2", "recursive": "false"},
             body=_item(f"{R}/downloads/Show", "dir")),
    ]},
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str, overrides: dict[str, Any] | None = None) -> dict[str, Any]:
    """导入 Python 版运行时：站点资源占位、运行期设置（可覆盖）、固定主机名与磁盘拓扑替身。"""
    import socket  # noqa: PLC0415

    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.application.directory import configure_disk_topology  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values = dict(overrides or {})
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    socket.gethostname = lambda: HOSTNAME  # type: ignore[assignment]

    class FirstSegmentTopology:
        """首段路径相同即视为同盘（Windows 盘符路径取盘符）。"""

        @staticmethod
        def is_same_disk(src: Path, dest: Path) -> bool:
            def head(path: Path) -> str:
                parts = [part for part in path.as_posix().split("/") if part]
                return parts[0] if parts else ""

            return head(src) == head(dest)

    configure_disk_topology(FirstSegmentTopology())

    # 启动组合根的识别装配（与 export_recognition_contract.py 相同）：没有自定义识别规则，媒体扩展名取
    # 运行期设置，使用 Rust 识别加速器。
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
    return values


def _policy() -> Any:
    from app.schemas.category import ClassificationPolicy  # noqa: PLC0415

    return ClassificationPolicy.model_validate(POLICY)


def _configure_policy(enabled: bool = True) -> Any:
    from app.application.classification.reference import (  # noqa: PLC0415
        ClassificationCategoryResolver,
        configure_classification_category_resolver,
    )

    policy = _policy() if enabled else None
    resolver = ClassificationCategoryResolver(lambda: policy)
    configure_classification_category_resolver(resolver)
    return resolver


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
        key = self._key(key)
        if key in self.values and self.values[key] == value:
            return None
        self.values[key] = self.copy.deepcopy(value)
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


def _configure_system_config(values: dict[str, Any]) -> None:
    from app.application import configuration  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415

    configuration.configure_system_config(StorageAwareSystemConfigService(
        repository=MemoryRepository(values), async_executor=SyncExecutor()))


def _plain(value: Any) -> Any:
    """转成 JSON 值；枚举取值，路径取 POSIX 文本，其他对象写成类型标记。"""
    from enum import Enum  # noqa: PLC0415

    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, Path):
        return value.as_posix()
    if isinstance(value, (list, tuple)):
        return [_plain(item) for item in value]
    if isinstance(value, dict):
        return {str(key): _plain(item) for key, item in value.items()}
    return {"__object__": type(value).__name__}


def _plain_context(context: dict[str, Any]) -> dict[str, Any]:
    """模板上下文：双下划线键是原始对象引用，只记录类型（列表另记长度）。"""
    out: dict[str, Any] = {}
    for key, value in context.items():
        if key.startswith("__") and key.endswith("__"):
            marker: dict[str, Any] = {"__object__": type(value).__name__}
            if isinstance(value, list):
                marker["len"] = len(value)
            out[key] = marker
        else:
            out[key] = _plain(value)
    return out


META_FIELDS = (
    "isfile", "title", "org_string", "subtitle", "cn_name", "en_name", "original_name", "year", "total_season",
    "begin_season", "end_season", "total_episode", "begin_episode", "end_episode", "part", "resource_type",
    "resource_effect", "resource_pix", "resource_team", "customization", "content_variant", "web_source",
    "video_encode", "video_bit", "audio_encode", "apply_words", "media_id", "episode_group", "fps",
)


def _meta(spec: dict[str, Any] | None) -> Any:
    if spec is None:
        return None
    from app.domain.metainfo import MetaInfo, MetaInfoPath  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    if spec.get("path"):
        meta = MetaInfoPath(Path(spec["path"]))
    else:
        meta = MetaInfo(spec["title"], spec.get("subtitle"))
    for key, value in (spec.get("set") or {}).items():
        if key == "type":
            value = MediaType(value)
        setattr(meta, key, value)
    return meta


def _meta_snapshot(meta: Any) -> dict[str, Any] | None:
    """元数据字段快照（键名与 mp-meta ``MetaInfo`` 的序列化一致），另附 ``episode_list``。"""
    if meta is None:
        return None
    from app.domain.meta.metaanime import MetaAnime  # noqa: PLC0415

    out: dict[str, Any] = {"kind": "anime" if isinstance(meta, MetaAnime) else "video"}
    for field in META_FIELDS:
        out[field] = _plain(getattr(meta, field, None))
    out["type"] = _plain(meta.type)
    out["media_source"] = _plain(getattr(meta, "media_source", None))
    out["episode_list"] = list(meta.episode_list)
    return out


def _media(spec: dict[str, Any] | None) -> Any:
    if spec is None:
        return None
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    kwargs = dict(spec)
    if kwargs.get("type"):
        kwargs["type"] = MediaType(kwargs["type"])
    if "season_years" in kwargs:
        kwargs["season_years"] = {int(key): value for key, value in kwargs["season_years"].items()}
    return MediaInfo(**kwargs)


def _episodes(spec: list[dict[str, Any]] | None) -> Any:
    if spec is None:
        return None
    from app.schemas.tmdb import TmdbEpisode  # noqa: PLC0415

    return [TmdbEpisode(**episode) for episode in spec]


def _error(err: BaseException) -> dict[str, Any]:
    return {"error": type(err).__name__, "message": str(err)}


def _formats(settings: Any) -> dict[str, str]:
    from app.schemas.types import MediaType  # noqa: PLC0415

    return {"<MOVIE_RENAME_FORMAT>": settings.RENAME_FORMAT(MediaType.MOVIE),
            "<TV_RENAME_FORMAT>": settings.RENAME_FORMAT(MediaType.TV)}


def _template(text: str, formats: dict[str, str]) -> str:
    return formats.get(text, text)


# ---------------------------------------------------------------------------
# 子任务
# ---------------------------------------------------------------------------
def child_context(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from jinja2 import Template  # noqa: PLC0415

    from app.application.messaging.message import TemplateContextBuilder  # noqa: PLC0415
    from app.modules.filemanager.transhandler import TransHandler  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    _configure_policy()
    formats = _formats(settings)
    cases = []
    for case in CONTEXT_CASES:
        meta = _meta(case.get("meta"))
        media = _media(case.get("media"))
        episodes = _episodes(case.get("episodes"))
        out: dict[str, Any] = {**case, "meta_snapshot": _meta_snapshot(meta)}
        built = TemplateContextBuilder().build(
            meta=meta, mediainfo=media, file_extension=case.get("file_ext"), episodes_info=episodes,
            **(case.get("kwargs") or {}))
        out["build"] = _plain_context(built)
        if media is not None and meta is not None:
            try:
                naming = TransHandler.get_naming_dict(meta=meta, mediainfo=media, file_ext=case.get("file_ext"),
                                                      episodes_info=episodes)
            except Exception as err:  # noqa: BLE001
                out["naming"] = _error(err)
            else:
                out["naming"] = _plain_context(naming)
                renders = {}
                for name, text in CONTEXT_TEMPLATES.items():
                    try:
                        renders[name] = Template(_template(text, formats)).render(naming)
                    except Exception as err:  # noqa: BLE001
                        renders[name] = _error(err)
                out["renders"] = renders
        cases.append(out)
    return {"templates": {name: _template(text, formats) for name, text in CONTEXT_TEMPLATES.items()},
            "cases": cases}


PLUGINS = ("none", "build_add", "build_replace", "rename_upper", "rename_unflagged", "rename_empty", "rename_escape",
           "rename_absolute", "both")


def child_render(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from unittest.mock import patch  # noqa: PLC0415

    from jinja2 import Template  # noqa: PLC0415

    from app.application.classification.reference import ensure_path_within_root  # noqa: PLC0415
    from app.modules.filemanager.transhandler import TransHandler  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.events import Event  # noqa: PLC0415
    from app.schemas.event import TransferRenameBuildEventData, TransferRenameEventData  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415
    from app.schemas.types import ChainEventType  # noqa: PLC0415

    formats = _formats(settings)
    renders = []
    for name, text in RENDER_TEMPLATES:
        template = _template(text, formats)
        results: dict[str, Any] = {}
        for ctx_name, ctx in RENDER_CONTEXTS.items():
            try:
                results[ctx_name] = Template(template).render(ctx)
            except Exception as err:  # noqa: BLE001
                results[ctx_name] = _error(err)
        renders.append({"name": name, "template": template, "results": results})

    rename_cases = []
    for case in RENAME_CASES:
        events: list[dict[str, Any]] = []
        plugin = case["plugin"]

        def fake_send_event(event_type: Any, data: Any, **_kwargs: Any) -> Any:
            if event_type is ChainEventType.TransferRenameBuild:
                assert isinstance(data, TransferRenameBuildEventData)
                events.append({
                    "event": event_type.value, "template_string": data.template_string,
                    "rename_dict": _plain_context(data.rename_dict), "source_path": data.source_path,
                    "source_item": data.source_item.path if data.source_item else None,
                })
                if plugin in ("build_add", "both"):
                    data.rename_dict["effect"] = "SDR"
                elif plugin == "build_replace":
                    data.rename_dict = {**data.rename_dict, "codec": "H265"}
                return None if plugin == "none" else Event(event_type=event_type.value, event_data=data)
            assert isinstance(data, TransferRenameEventData)
            events.append({
                "event": event_type.value, "template_string": data.template_string,
                "rename_dict": _plain_context(data.rename_dict), "render_str": data.render_str,
                "path": data.path.as_posix() if data.path else None, "source_path": data.source_path,
                "source_item": data.source_item.path if data.source_item else None,
            })
            if plugin in ("rename_upper", "both"):
                data.updated = True
                data.updated_str = data.render_str.upper()
                data.source = "upper-plugin"
            elif plugin == "rename_unflagged":
                data.updated_str = "IGNORED.mkv"
            elif plugin == "rename_empty":
                data.updated = True
                data.updated_str = ""
            elif plugin == "rename_escape":
                data.updated = True
                data.updated_str = "../escape.mkv"
            elif plugin == "rename_absolute":
                data.updated = True
                data.updated_str = "/etc/passwd"
            return None if plugin == "none" else Event(event_type=event_type.value, event_data=data)

        source_item = FileItem(**case["source_item"]) if case.get("source_item") else None
        out: dict[str, Any] = dict(case)
        with patch("app.modules.filemanager.transhandler.eventmanager.send_event", side_effect=fake_send_event):
            try:
                path = TransHandler.get_rename_path(
                    template_string=case["template"], rename_dict=dict(case["rename_dict"]),
                    path=Path(case["path"]) if case.get("path") else None, source_path=case.get("source_path"),
                    source_item=source_item)
            except Exception as err:  # noqa: BLE001
                out["result"] = _error(err)
            else:
                out["result"] = {"path": path.as_posix()}
        out["events"] = events
        rename_cases.append(out)

    within = []
    for root, target in WITHIN_ROOT_CASES:
        try:
            within.append({"root": root, "target": target,
                           "result": {"path": ensure_path_within_root(Path(root), Path(target)).as_posix()}})
        except Exception as err:  # noqa: BLE001
            within.append({"root": root, "target": target, "result": _error(err)})
    return {"contexts": RENDER_CONTEXTS, "renders": renders, "rename_path": rename_cases, "within_root": within}


def _resolution(value: Any) -> dict[str, Any]:
    return {"category_id": value.category_id, "path": list(value.path), "state": value.state,
            "policy_revision": value.policy_revision, "message": value.message, "requested": value.requested,
            "usable": value.usable, "stable": value.stable, "downgraded": value.downgraded}


def child_directory(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from app.application.classification.reference import (  # noqa: PLC0415
        ClassificationCategoryResolver,
        category_path_below_media_type,
        classification_media_type,
    )
    from app.application.directory import (  # noqa: PLC0415
        DirectoryHelper,
        build_media_download_path,
        build_media_library_path,
    )
    from app.modules.filemanager.transhandler import TransHandler  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.system import TransferDirectoryConf  # noqa: PLC0415

    resolver = _configure_policy()
    _configure_system_config({"Directories": DIRECTORIES, "Storages": STORAGES})
    formats = _formats(settings)
    medias = {name: _media(spec) for name, spec in DIR_MEDIA.items()}
    dirs = [TransferDirectoryConf(**item) for item in DIRECTORIES]
    helper = DirectoryHelper()
    out: dict[str, Any] = {"policy": POLICY, "directories": DIRECTORIES, "storages": STORAGES, "media": DIR_MEDIA}

    out["media_type"] = [{"value": value, "result": classification_media_type(value)} for value in MEDIA_TYPE_VALUES]

    resolve = []
    no_policy = ClassificationCategoryResolver(lambda: None)
    for case in RESOLVE_CASES:
        target = no_policy if case.get("no_policy") else resolver
        args = {key: value for key, value in case.items() if key != "no_policy"}
        try:
            resolve.append({**case, "result": _resolution(target.resolve(**args))})
        except Exception as err:  # noqa: BLE001
            resolve.append({**case, "result": _error(err)})
    out["resolve"] = resolve
    out["resolve_media"] = {name: _resolution(helper.resolve_media_category(media)) for name, media in medias.items()}

    below = []
    for case in BELOW_TYPE_CASES:
        try:
            below.append({**case, "result": list(category_path_below_media_type(
                case["segments"], case["media_type"], type_folder_enabled=case["type_folder_enabled"]))})
        except Exception as err:  # noqa: BLE001
            below.append({**case, "result": _error(err)})
    out["below_media_type"] = below

    roots = []
    for fmt, path in MEDIA_ROOT_CASES:
        fmt = _template(fmt, formats)
        result = DirectoryHelper.get_media_root_path(fmt, Path(path))
        roots.append({"format": fmt, "path": path, "result": result.as_posix() if result else None})
    out["media_root"] = roots

    def attempt(func: Any) -> Any:
        try:
            value = func()
        except Exception as err:  # noqa: BLE001
            return _error(err)
        return _plain(value)

    library = []
    download = []
    category = []
    for index, directory in enumerate(dirs):
        for name, media in medias.items():
            if media is None:
                continue
            for need_type, need_category in ((None, None), (True, True), (False, True), (True, False)):
                if (need_type, need_category) != (None, None) and index not in (0, 2, 3, 6):
                    continue
                library.append({"directory": index, "media": name, "need_type_folder": need_type,
                                "need_category_folder": need_category,
                                "result": attempt(lambda d=directory, m=media, t=need_type, c=need_category:
                                                  build_media_library_path(d, m, need_type_folder=t,
                                                                           need_category_folder=c)),
                                "dest_dir": attempt(lambda d=directory, m=media, t=need_type, c=need_category:
                                                    TransHandler.get_dest_dir(m, d, t, c))})
            if directory.download_path:
                download.append({"directory": index, "media": name,
                                 "result": attempt(lambda d=directory, m=media: build_media_download_path(
                                     Path(d.download_path), d, m))})
            category.append({"directory": index, "media": name,
                             "result": attempt(lambda d=directory, m=media:
                                               list(helper.category_path_for_directory(d, m))),
                             "rank": helper.media_match_rank(directory, media),
                             "rank_stale_allowed": helper.media_match_rank(directory, media,
                                                                           allow_stale_reference=True)})
        category.append({"directory": index, "media": "none", "result": None,
                         "rank": helper.media_match_rank(directory, None),
                         "rank_stale_allowed": helper.media_match_rank(directory, None, allow_stale_reference=True)})
    out["library_path"] = library
    out["download_path"] = download
    out["directory_category"] = category

    dest = []
    for name, media in medias.items():
        if media is None:
            continue
        for need_type in (False, True):
            for need_category in (False, True):
                dest.append({"media": name, "target_path": "/target", "need_type_folder": need_type,
                             "need_category_folder": need_category,
                             "result": attempt(lambda m=media, t=need_type, c=need_category: TransHandler.get_dest_path(
                                 m, Path("/target"), t, c))})
    out["dest_path"] = dest

    def index_of(directory: Any) -> Any:
        if directory is None:
            return None
        return next(i for i, item in enumerate(dirs) if item == directory)

    get_dir = []
    for case in GET_DIR_CASES:
        media = medias[case["media"]]
        kwargs = {key: value for key, value in case.items() if key != "media"}
        for key in ("src_path", "dest_path"):
            if key in kwargs:
                kwargs[key] = Path(kwargs[key])
        get_dir.append({**case, "result": attempt(lambda m=media, k=kwargs: index_of(helper.get_dir(m, **k)))})
    out["get_dir"] = get_dir
    out["download_dirs"] = [index_of(d) for d in helper.get_download_dirs()]
    out["library_dirs"] = [index_of(d) for d in helper.get_library_dirs()]
    out["local_download_dirs"] = [index_of(d) for d in helper.get_local_download_dirs()]
    out["local_library_dirs"] = [index_of(d) for d in helper.get_local_library_dirs()]
    out["download_dir"] = {name: index_of(helper.get_download_dir(media)) for name, media in medias.items()}
    out["by_save_path"] = [{"media": m, "save_path": p, "result": index_of(
        helper.get_download_dir_by_save_path(medias[m], p))} for m, p in SAVE_PATH_CASES]
    out["by_task_path"] = [{"media": m, "task_path": p, "result": index_of(
        helper.get_download_dir_by_task_path(medias[m], p))} for m, p in TASK_PATH_CASES]
    return out


def child_target(payload: dict[str, Any]) -> Any:
    values = _bootstrap(payload["python_repo"])
    from app.application.transfer.workflow import TransferPlanningInput  # noqa: PLC0415
    from app.modules.filemanager.transhandler import TransHandler  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    _configure_policy()
    defaults = {key: getattr(settings, key) for key in ("DEFAULT_SUB", "MOVIE_RENAME_FORMAT", "TV_RENAME_FORMAT")}
    cases = []
    for case in TARGET_CASES:
        for key, value in defaults.items():
            setattr(settings, key, value)
        for key, value in (case.get("settings") or {}).items():
            setattr(settings, key, value)
        values.clear()
        meta = _meta(case["meta"])
        media = _media(case["media"])
        fileitem = FileItem(**case["fileitem"])
        planning_input = TransferPlanningInput(
            source_fileitem=fileitem.model_dump(mode="json"), target_storage="local", target_path="/library",
            requested_transfer_type="copy", need_rename=case.get("need_rename", True), overwrite_mode="never")
        out: dict[str, Any] = {**case, "meta_snapshot": _meta_snapshot(meta)}
        try:
            checkpoint = TransHandler().plan_transfer(
                planning_input, meta=meta, mediainfo=media, source_oper=None, target_storage="local",
                target_path=Path("/library"), transfer_type="copy", need_scrape=False,
                need_rename=case.get("need_rename", True), need_notify=True, overwrite_mode="never",
                episodes_info=_episodes(case.get("episodes")), preview=True)
        except Exception as err:  # noqa: BLE001
            out["result"] = _error(err)
        else:
            out["result"] = {
                "final_target_path": checkpoint.final_target_path,
                "root_target_path": checkpoint.root_target_path,
                "skip_reason": checkpoint.skip_reason,
                "need_notify": checkpoint.need_notify,
                "items": [item.target_path for item in checkpoint.items],
                "meta": {key: checkpoint.resolved_meta.get(key) for key in (
                    "begin_season", "end_season", "total_season", "begin_episode", "end_episode", "total_episode")},
            }
        cases.append(out)
    for key, value in defaults.items():
        setattr(settings, key, value)

    subtitles = []
    for default_sub in ("zh-cn", "zh-tw", "ja", "eng", None):
        settings.DEFAULT_SUB = default_sub
        for name in SUBTITLE_NAMES:
            for ext in ("srt", "ass"):
                item = FileItem(storage="local", type="file", path=f"/source/{name}.{ext}", name=f"{name}.{ext}",
                                extension=ext)
                result = TransHandler._TransHandler__rename_subtitles(  # type: ignore[attr-defined]
                    item, Path("/target/24 Hours.2001.S02E01.[tmdbid=14064].srt"))
                subtitles.append({"name": f"{name}.{ext}", "default_sub": default_sub, "result": result.as_posix()})
    settings.DEFAULT_SUB = defaults["DEFAULT_SUB"]
    discs = [{"value": value, "result": TransHandler._TransHandler__normalize_disc_folder_name(value)}  # type: ignore[attr-defined]
             for value in DISC_NAMES]
    return {"defaults": defaults, "cases": cases, "subtitles": subtitles, "disc_names": discs,
            "subtitle_extensions": list(settings.RMT_SUBEXT), "audio_extensions": list(settings.RMT_AUDIOEXT),
            "media_extensions": list(settings.RMT_MEDIAEXT)}


RECORDED_HEADERS = ("content-type",)


def _normalize_json(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {key: _normalize_json(item, root) for key, item in value.items()}
    if isinstance(value, list):
        return [_normalize_json(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(root, R)
    return value


def child_api(payload: dict[str, Any]) -> Any:
    values = _bootstrap(payload["python_repo"], {"FS_PROXY_ENABLED": False})
    import importlib.util  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import storage as storage_endpoint  # noqa: PLC0415
    from app.api.endpoints import transfer as transfer_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.chain.media import MediaChain  # noqa: PLC0415
    from app.chain.storage import StorageChain  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.domain.context import Context  # noqa: PLC0415
    from app.domain.metainfo import MetaInfoPath  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location("export_storage_contract",
                                                  Path(__file__).with_name("export_storage_contract.py"))
    storage_export = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    spec.loader.exec_module(storage_export)  # type: ignore[union-attr]

    _configure_policy()
    calls: list[dict[str, Any]] = []

    def fake_recognize_by_meta(self: Any, metainfo: Any, media_source: Any = None, episode_group: Any = None,
                               obtain_images: bool = False, mtype: Any = None, *, media_id: Any = None) -> Any:
        calls.append({"op": "recognize_by_meta", "title": metainfo.title, "name": metainfo.name,
                      "year": metainfo.year, "type": _plain(metainfo.type),
                      "begin_season": metainfo.begin_season, "begin_episode": metainfo.begin_episode,
                      "media_source": _plain(media_source), "mtype": _plain(mtype), "media_id": media_id})
        found = API_MEDIA.get(metainfo.name)
        return _media(found) if found else None

    def fake_recognize_by_path(self: Any, path: Any, media_source: Any = None, episode_group: Any = None,
                               obtain_images: bool = False) -> Any:
        calls.append({"op": "recognize_by_path", "path": str(path)})
        meta = MetaInfoPath(Path(path))
        media = fake_recognize_by_meta(self, meta, media_source=media_source, episode_group=episode_group)
        return Context(meta_info=meta, media_info=media) if media else Context(meta_info=meta)

    module = FileManagerModule()
    module.init_module()

    def transfer_run_module(self: Any, method: str, *args: Any, **kwargs: Any) -> Any:
        if method == "tmdb_episodes":
            key = f"{kwargs['tmdbid']}/{kwargs['season']}/{kwargs.get('episode_group') or ''}"
            calls.append({"op": "tmdb_episodes", "key": key})
            return _episodes(API_EPISODES.get(key, []))
        if method == "recommend_name":
            return FileManagerModule.recommend_name(*args, **kwargs)
        raise AssertionError(method)

    def storage_run_module(self: Any, method: str, *args: Any, **kwargs: Any) -> Any:
        try:
            return getattr(module, method)(*args, **kwargs)
        except Exception:  # noqa: BLE001
            return None

    MediaChain.__init__ = lambda self, *a, **k: None  # type: ignore[assignment]
    MediaChain.recognize_by_meta = fake_recognize_by_meta  # type: ignore[assignment]
    MediaChain.recognize_by_path = fake_recognize_by_path  # type: ignore[assignment]
    TransferChain.__init__ = lambda self, *a, **k: None  # type: ignore[assignment]
    TransferChain.run_module = transfer_run_module  # type: ignore[assignment]
    StorageChain.__init__ = lambda self, *a, **k: None  # type: ignore[assignment]
    StorageChain.run_module = storage_run_module  # type: ignore[assignment]

    def runtime_snapshot() -> Any:
        return SimpleNamespace(
            media_extensions=tuple(settings.RMT_MEDIAEXT), subtitle_extensions=tuple(settings.RMT_SUBEXT),
            audio_extensions=tuple(settings.RMT_AUDIOEXT), temp_path=str(settings.TEMP_PATH),
            rename_format=lambda media_type: settings.RENAME_FORMAT(media_type))

    transfer_endpoint.get_api_runtime_config_snapshot = runtime_snapshot  # type: ignore[attr-defined]
    storage_endpoint.get_api_runtime_config_snapshot = runtime_snapshot  # type: ignore[attr-defined]

    admin = SimpleNamespace(id=1, name="admin", is_superuser=True, notification_identity="a")

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return admin

    principal.__annotations__["request"] = Request

    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(transfer_endpoint.router, prefix="/api/v1/transfer")
    app.include_router(storage_endpoint.router, prefix="/api/v1/storage")
    for dep in ("get_current_active_user", "get_current_active_manage_user", "get_current_active_superuser"):
        app.dependency_overrides[getattr(auth_deps, dep)] = principal
    app.dependency_overrides[access.verify_token] = principal
    client = TestClient(app, raise_server_exceptions=False)

    defaults = {key: getattr(settings, key) for key in ("MOVIE_RENAME_FORMAT", "TV_RENAME_FORMAT")}
    scenarios = []
    all_scenarios = [{**sc, "kind": "transfer"} for sc in API_SCENARIOS] + [
        {**sc, "kind": "rename", "settings": {}} for sc in RENAME_SCENARIOS]
    for sc in all_scenarios:
        for key, value in defaults.items():
            setattr(settings, key, value)
        for key, value in sc["settings"].items():
            setattr(settings, key, value)
        values.clear()
        values["FS_PROXY_ENABLED"] = False
        tmp = Path(tempfile.mkdtemp(prefix="mpna-"))
        root = tmp / "root"
        root.mkdir()
        try:
            if sc["kind"] == "rename":
                storage_export._build_tree(root, RENAME_TREE)
            directories = json.loads(json.dumps(API_DIRECTORIES).replace(R, str(root)))
            _configure_system_config({"Directories": directories, "Storages": STORAGES})
            exchanges = []
            for request in sc["requests"]:
                calls.clear()
                kwargs: dict[str, Any] = {}
                if "body" in request:
                    kwargs["content"] = json.dumps(request["body"]).replace(R, str(root)).encode()
                    kwargs["headers"] = {"content-type": "application/json"}
                if "query" in request:
                    kwargs["params"] = request["query"]
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                exchanges.append({
                    "status": response.status_code,
                    "headers": {name: response.headers[name] for name in RECORDED_HEADERS if name in response.headers},
                    "json": _normalize_json(response.json(), str(root)),
                    "calls": _normalize_json(json.loads(json.dumps(calls)), str(root)),
                })
            out = {key: value for key, value in sc.items() if key != "kind"}
            out["responses"] = exchanges
            if sc["kind"] == "rename":
                out["after"] = storage_export._tree_state(root)
            scenarios.append((sc["kind"], out))
        finally:
            shutil.rmtree(tmp)
    for key, value in defaults.items():
        setattr(settings, key, value)
    return {
        "policy": POLICY, "directories": API_DIRECTORIES, "storages": STORAGES, "media": API_MEDIA,
        "episodes": API_EPISODES, "rename_tree": RENAME_TREE,
        "scenarios": [sc for kind, sc in scenarios if kind == "transfer"],
        "rename_scenarios": [sc for kind, sc in scenarios if kind == "rename"],
    }


CHILDREN = {"context": child_context, "render": child_render, "directory": child_directory, "target": child_target,
            "api": child_api}


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpnc-")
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


def _meta_info(python_repo: str, packages: tuple[str, ...], extra: dict[str, Any]) -> dict[str, Any]:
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
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    context = _run_child("context", python_repo)
    render = _run_child("render", python_repo)
    directory = _run_child("directory", python_repo)
    target = _run_child("target", python_repo)
    api = _run_child("api", python_repo)

    _write(output / "context.json", {
        "meta": _meta_info(python_repo, ("jinja2", "pydantic"), {"count": len(context["cases"]),
                                                                  "hostname": HOSTNAME}),
        **context,
    })
    _write(output / "render.json", {
        "meta": _meta_info(python_repo, ("jinja2",), {"templates": len(render["renders"]),
                                                      "contexts": len(render["contexts"]),
                                                      "rename_path": len(render["rename_path"]),
                                                      "within_root": len(render["within_root"])}),
        **render,
    })
    _write(output / "directory.json", {"meta": _meta_info(python_repo, ("pydantic",), {}), **directory})
    _write(output / "target.json", {
        "meta": _meta_info(python_repo, ("jinja2",), {"count": len(target["cases"]),
                                                      "subtitles": len(target["subtitles"])}),
        **target,
    })
    requests = sum(len(sc["requests"]) for sc in api["scenarios"] + api["rename_scenarios"])
    _write(output / "api.json", {
        "meta": _meta_info(python_repo, ("fastapi", "starlette", "pydantic", "jinja2"),
                           {"count": len(api["scenarios"]) + len(api["rename_scenarios"]), "requests": requests}),
        **api,
    })
    print(f"上下文 {len(context['cases'])} 例，模板 {len(render['renders'])} 个，整理目标 {len(target['cases'])} 例，"
          f"接口 {len(api['scenarios']) + len(api['rename_scenarios'])} 个场景（{requests} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
