#!/usr/bin/env python3
"""
从 Python 版导出二级分类策略引擎契约（工单 #43）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_classification_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/classification \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres

输出：

- ``vocabulary.json``：Rust 运行时直接嵌入的静态目录——TMDB Genre 键与复合键、风格与国家别名、标准字段
  目录（``standard_field_definitions``）、结构限制与内置默认策略（``build_default_classification_policy``）。
- ``domain.json``：pydantic 模型对代表性输入的校验结果（规范化输出或 ``errors()``）；
  ``ClassificationPolicyValidator.validate`` 对合法策略与全部错误、警告代码的结果；
  ``evaluate_classification_facts``（含旧 TMDB 规则兼容）对电影、剧集、动画、国家、语言、风格、年份、
  时长、扩展字段、别名与缺失事实矩阵的求值与轨迹；``build_classification_facts`` 对 ``MediaInfo.from_dict``
  载荷的投影。
- ``legacy.json``：``category.yaml``（官方默认文件与各种变体）经 ruamel ``safe`` 加载后的迁移结果（策略、
  退役字段、诊断）、迁移策略的发布校验与旧格式投影、``resolve_legacy_tmdb_category``、
  ``build_legacy_tmdb_extension_facts``、``legacy_extension_fields_from_policy`` 与
  ``discard_removed_source_fallbacks``。
- ``execution.json``：``ClassificationExecutionService.async_finalize`` / ``async_build_facts``（活动策略、
  策略不可用时的旧格式回退、人工覆盖、降级保留、身份不完整）与 ``ClassificationEnrichmentService``
  （按脚本应答的替身 provider：请求裁剪、响应校验、合并顺序、缓存键、超时与异常隔离）。
- ``chain.json``：复用 ``export_recognition_contract.py`` 的 mock 代理子进程，驱动注入了真实分类执行服务
  （真实 TMDB 补充 provider、TTL 缓存）的识别链与补充服务；TMDB 请求经 mock 代理按场景应答并记录。
- ``api.json``：``TestClient`` 驱动只挂载 ``/api/v1/media/classification`` 与 ``/api/v1/media/category*``
  的 FastAPI 应用（异常处理器与生产相同）；策略状态存放在一次性 PostgreSQL 库（真实
  ``SystemConfigClassificationPolicyStore``，行锁事务与目录引用复验），影响分析的近期历史读真实
  ``downloadhistory``/``transferhistory`` 表，重新识别换成按来源与编号查表的替身。时钟固定。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit, urlunsplit

GENERATOR = "scripts/export_classification_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent
FIXED_NOW = "2026-12-10T08:00:00+00:00"
CONTRACT_DB = "mp_classification_contract"

MOVIE = "电影"
TV = "电视剧"
TMDB = "themoviedb"
DOUBAN = "douban"

# ---------------------------------------------------------------------------
# 公共输入：策略与事实构造
# ---------------------------------------------------------------------------


def cond(field: str, operator: str, value: Any = None, *, omit_value: bool = False) -> dict[str, Any]:
    node: dict[str, Any] = {"field": field, "operator": operator}
    if not omit_value:
        node["value"] = value
    return node


def cat(cid: str, media_type: str, name: str, path: list[str] | None = None, **extra: Any) -> dict[str, Any]:
    return {"id": cid, "media_type": media_type, "name": name, "path": path if path is not None else [name], **extra}


def rule(rid: str, media_type: str | list[str], when: dict[str, Any], *, target: str | None = None,
         kind: str = "category", labels: list[str] | None = None, **extra: Any) -> dict[str, Any]:
    types = media_type if isinstance(media_type, list) else [media_type]
    out: dict[str, Any] = {"id": rid, "name": extra.pop("name", rid), "kind": kind, "media_types": types,
                           "when": when, "target": {"category_id": target, "labels": labels or []}}
    out.update(extra)
    return out


BASE_CATEGORIES = [
    cat("movie.animation", MOVIE, "动画电影"),
    cat("movie.chinese", MOVIE, "华语电影"),
    cat("movie.foreign", MOVIE, "外语电影", labels=["foreign"]),
    cat("movie.uncategorized", MOVIE, "未分类"),
    cat("tv.anime", TV, "日番", ["动漫", "日番"]),
    cat("tv.cn", TV, "国产剧"),
    cat("tv.western", TV, "欧美剧"),
    cat("tv.uncategorized", TV, "未分类"),
    cat("tv.off", TV, "停用", enabled=False),
]
BASE_FALLBACKS = {MOVIE: "movie.uncategorized", TV: "tv.uncategorized"}


def policy(rules: list[dict[str, Any]], **extra: Any) -> dict[str, Any]:
    out: dict[str, Any] = {"schema_version": 2, "revision": extra.pop("revision", 3),
                           "categories": extra.pop("categories", BASE_CATEGORIES), "rules": rules,
                           "fallbacks": extra.pop("fallbacks", BASE_FALLBACKS)}
    out.update(extra)
    return out


def facts(source: str = TMDB, media_id: str = "1", media_type: str = MOVIE, **media: Any) -> dict[str, Any]:
    extensions = media.pop("extensions", None)
    field_sources = media.pop("field_sources", None)
    out: dict[str, Any] = {"identity": {"media_source": source, "media_id": media_id},
                           "media": {"type": media_type, **media}}
    if extensions is not None:
        out["extensions"] = extensions
    if field_sources is not None:
        out["field_sources"] = field_sources
    return out


# 覆盖全部操作符与组的主策略：分类规则首个命中、标签规则累积、来源与类型限定、别名。
OPERATOR_POLICY = policy([
    rule("label.adult", [MOVIE, TV], cond("media.adult", "is_true"), kind="label", labels=["adult", "nsfw"]),
    rule("label.short", MOVIE, cond("media.runtime", "lt", 40), kind="label", labels=["short"]),
    rule("label.no-rating", [MOVIE, TV], cond("media.content_rating", "not_exists"), kind="label",
         labels=["unrated"]),
    rule("movie.anim", MOVIE, cond("media.genre_keys", "contains_any", ["animation"]), target="movie.animation"),
    rule("movie.cn", MOVIE, {"any": [cond("media.language", "in", ["zh", "cn", "yue"]),
                                     cond("media.countries", "contains_any", ["CN", "HK", "TW"])]},
         target="movie.chinese"),
    rule("movie.old-foreign", MOVIE, {"all": [cond("media.year", "between", [1900, 1999]),
                                              {"not": cond("media.language", "equals", "zh")}]},
         target="movie.foreign", labels=["classic"]),
    rule("movie.foreign", MOVIE, cond("media.language", "not_in", ["zh", "cn"]), target="movie.foreign"),
    rule("tv.anime", TV, {"all": [cond("media.genre_keys", "contains_all", ["animation"]),
                                  cond("media.countries", "contains_any", ["JP"])]}, target="tv.anime"),
    rule("tv.cn.douban", TV, cond("identity.media_source", "equals", DOUBAN), target="tv.cn", sources=[DOUBAN]),
    rule("tv.cn", TV, cond("media.countries", "contains_any", ["CN"]), target="tv.cn"),
    rule("tv.western", TV, {"any": [cond("media.networks", "contains_any", ["HBO", "Netflix"]),
                                    cond("media.countries", "contains_none", ["CN", "JP", "KR"])]},
         target="tv.western"),
    rule("tv.title", TV, {"all": [cond("media.title", "starts_with", "The"), cond("media.title", "ends_with", "s"),
                                  cond("media.title", "contains", "rone")]}, kind="label", labels=["throne"]),
    rule("tv.long", TV, cond("media.runtime", "gte", 50), kind="label", labels=["long"]),
    rule("tv.rated", TV, cond("media.content_rating", "not_equals", "TV-MA"), kind="label", labels=["family"]),
    rule("tv.recent", TV, cond("media.year", "gt", 2020), kind="label", labels=["recent"]),
    rule("tv.lte", TV, cond("media.year", "lte", 1990), kind="label", labels=["vintage"]),
    rule("tv.off", TV, cond("media.year", "exists"), kind="label", labels=["never"], enabled=False),
], field_aliases={"media.language": {"cmn": "zh", "mandarin": "cmn"}})

EVAL_FACTS: list[tuple[str, dict[str, Any]]] = [
    ("movie_anim", facts(media_id="10", title="千与千寻", year=2001, language="ja", countries=["JP"],
                         genre_keys=["animation", "fantasy"], runtime=125, adult=False, content_rating="PG")),
    ("movie_cn_alias", facts(media_id="11", title="霸王别姬", year=1993, language="mandarin", countries=["CN"],
                             genre_keys=["drama"], runtime=171)),
    ("movie_cn_country_only", facts(media_id="12", title="无语言", countries=["HK"])),
    ("movie_old_foreign", facts(media_id="13", title="Casablanca", year=1942, language="en", countries=["US"],
                                runtime=102, adult=True)),
    ("movie_foreign_short", facts(media_id="14", title="Short", year=2020, language="fr", runtime=20,
                                  content_rating="R")),
    ("movie_missing_everything", facts(media_id="15")),
    ("movie_null_values", facts(media_id="16", language=None, countries=None, year=None, adult=None)),
    ("movie_float_year_between", facts(media_id="17", language="de", year=1999)),
    ("tv_anime", facts(media_id="20", media_type=TV, title="葬送的芙莉莲", year=2023, language="ja", countries=["JP"],
                       genre_keys=["animation", "action"], runtime=24, networks=["Nippon TV"],
                       content_rating="TV-14")),
    ("tv_douban_source", facts(DOUBAN, "30", TV, title="繁花", year=2023, countries=["CN"])),
    ("tv_cn", facts(media_id="21", media_type=TV, title="繁花", year=2023, countries=["CN"], runtime=45)),
    ("tv_western_network", facts(media_id="22", media_type=TV, title="Game of Thrones", year=2011, language="en",
                                 countries=["US"], networks=["HBO"], runtime=60, content_rating="TV-MA")),
    ("tv_western_missing_countries", facts(media_id="23", media_type=TV, title="The Crown", year=1988,
                                           networks=["BBC"])),
    ("tv_korea", facts(media_id="24", media_type=TV, title="Kdrama", year=2019, countries=["KR"], runtime=70)),
    ("tv_field_sources", facts(DOUBAN, "31", TV, title="补充", countries=["US"], language="en",
                               field_sources={"media.countries": {"media_source": TMDB,
                                                                  "provider_id": "host:TheMovieDbModule",
                                                                  "provider_name": "TheMovieDb"}})),
]

# 扩展字段、来源限定与 identity 字段、Python 比较语义（1 == 1.0 == True、列表顺序比较、类型不兼容）。
EXTENSION_POLICY = policy([
    rule("ext.score", MOVIE, cond("extensions.plugin.demo.score", "gte", 7.5), kind="label", labels=["good"],
         sources=["plugin.demo"]),
    rule("ext.bool-eq", MOVIE, cond("extensions.plugin.demo.flag", "equals", 1), kind="label", labels=["flag1"]),
    rule("ext.tags", MOVIE, cond("extensions.plugin.demo.tags", "contains_any", ["a", "b"]), kind="label",
         labels=["tagged"]),
    rule("ext.in-mixed", MOVIE, cond("extensions.plugin.demo.code", "in", [1, "x", 2.5]), kind="label",
         labels=["code"]),
    rule("ext.between", MOVIE, cond("extensions.plugin.demo.score", "between", [5, 9.5]), kind="label",
         labels=["mid"]),
    rule("ext.list-lt", MOVIE, cond("extensions.plugin.demo.tags", "lt", "z"), kind="label", labels=["typeerror"]),
    rule("ext.str-gt", MOVIE, cond("extensions.plugin.demo.name", "gt", "M"), kind="label", labels=["late"]),
    rule("ext.dotted", MOVIE, cond("extensions.plugin.demo.nested.key", "equals", "v"), kind="label",
         labels=["dotted"]),
    rule("ext.cat", MOVIE, cond("extensions.plugin.demo.flag", "is_true"), target="movie.foreign"),
    rule("legacy.movie.0000000000000001.rule", MOVIE,
         cond("extensions.themoviedb.original_language", "contains_any", ["ZH"]), target="movie.chinese",
         sources=[TMDB]),
], field_aliases={"extensions.plugin.demo.tags": {"A": "a"}})

EXTENSION_FACTS: list[tuple[str, dict[str, Any]]] = [
    ("ext_full", facts("plugin.demo", "p1", extensions={"plugin.demo": {
        "score": 8, "flag": True, "tags": ["A", "c"], "code": 1.0, "name": "Neo", "nested.key": "v"}})),
    ("ext_partial", facts("plugin.demo", "p2", extensions={"plugin.demo": {
        "score": None, "flag": 0, "tags": [], "code": "y", "name": "Abe"}})),
    ("ext_other_source", facts("plugin.other", "o1", extensions={"plugin.demo": {"score": 9.9, "flag": 1}})),
    ("ext_longest_prefix", facts("plugin.demo", "p3", extensions={
        "plugin": {"demo.flag": False}, "plugin.demo": {"flag": 1.0, "tags": "ab"}})),
    ("legacy_compat_language", facts(DOUBAN, "d1", language="zh", countries=["CN"])),
    ("legacy_compat_tmdb_primary", facts(TMDB, "t1", language="zh",
                                         extensions={TMDB: {"original_language": ["ZH"]}})),
]

DEFAULT_POLICY_FACTS: list[tuple[str, dict[str, Any]]] = [
    ("default_movie_animation", facts(media_id="100", genre_keys=["animation"], language="ja")),
    ("default_movie_chinese", facts(media_id="101", language="zh")),
    ("default_movie_foreign", facts(media_id="102", language="en")),
    ("default_movie_unknown", facts(media_id="103")),
    ("default_tv_kids_over_anime", facts(media_id="104", media_type=TV, genre_keys=["kids", "animation"],
                                         countries=["JP"])),
    ("default_tv_dongman_cn", facts(media_id="105", media_type=TV, genre_keys=["animation"], countries=["CN"])),
    ("default_tv_documentary", facts(media_id="106", media_type=TV, genre_keys=["documentary"])),
    ("default_tv_variety", facts(media_id="107", media_type=TV, genre_keys=["talk"], countries=["US"])),
    ("default_tv_western", facts(media_id="108", media_type=TV, countries=["GB"])),
    ("default_tv_asian", facts(media_id="109", media_type=TV, countries=["TH"])),
    ("default_tv_unknown", facts(media_id="110", media_type=TV, countries=["BR"])),
]

# ---------------------------------------------------------------------------
# 校验用例
# ---------------------------------------------------------------------------
VALID_POLICY = policy([
    rule("movie.cn", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese"),
    rule("movie.cn.dup", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese"),
    rule("tv.douban", TV, cond("media.countries", "contains_any", ["CN"]), target="tv.cn", sources=[DOUBAN]),
], field_aliases={"media.language": {"cmn": "zh"}})

PLUGIN_FIELDS = [
    {"id": "extensions.plugin.demo.score", "label": "评分", "value_type": "number",
     "operators": ["gte", "between", "exists"], "media_types": [MOVIE], "source_support": {"plugin.demo": "extension"}},
    {"id": "extensions.plugin.demo.kind", "label": "类别", "value_type": "enum", "operators": ["equals", "in"],
     "media_types": [MOVIE], "options": ["a", {"value": "b", "label": "B"}], "allow_custom_values": False,
     "source_support": {"plugin.demo": "extension"}},
]

VALIDATION_CASES: list[dict[str, Any]] = [
    {"name": "valid_with_overlap_and_partial_warnings", "policy": VALID_POLICY},
    {"name": "builtin_default", "policy": "__default__"},
    {"name": "operator_policy", "policy": OPERATOR_POLICY},
    {"name": "extension_policy_without_fields", "policy": EXTENSION_POLICY},
    {"name": "plugin_fields", "extra_fields": PLUGIN_FIELDS, "policy": policy([
        rule("p.score", MOVIE, cond("extensions.plugin.demo.score", "between", [9, 1]), kind="label", labels=["x"]),
        rule("p.kind", MOVIE, cond("extensions.plugin.demo.kind", "equals", "c"), kind="label", labels=["y"],
             sources=["plugin.demo"]),
        rule("p.kind2", MOVIE, cond("extensions.plugin.demo.kind", "in", ["a", 1]), kind="label", labels=["z"],
             sources=["other"]),
        rule("p.score2", MOVIE, cond("extensions.plugin.demo.score", "equals", 3), kind="label", labels=["w"]),
    ])},
    {"name": "bad_extra_fields", "extra_fields": [
        {"id": "media.year", "label": "dup", "value_type": "year", "operators": ["equals"], "media_types": [MOVIE]},
        {"id": "custom.x", "label": "x", "value_type": "string", "operators": ["gt"], "media_types": []},
        {"id": "extensions.a.b", "label": "x", "value_type": "string", "operators": ["equals"],
         "media_types": [MOVIE, MOVIE], "source_support": {"a": "extension", "b": "extension"}},
        {"id": "extensions.Bad.x", "label": "x", "value_type": "boolean", "operators": ["is_true"],
         "media_types": [MOVIE], "source_support": {"Bad": "extension"}},
        {"id": "extensions.src.", "label": "x", "value_type": "integer", "operators": ["gt"],
         "media_types": [TV], "source_support": {"src": "extension"}},
        {"id": "extensions.src.Ok", "label": "x", "value_type": "string_list", "operators": ["contains_any"],
         "media_types": [TV], "source_support": {"src": "extension"}},
        {"id": "extensions.src.Ok", "label": "dup", "value_type": "string", "operators": ["equals"],
         "media_types": [TV], "source_support": {"src": "extension"}},
    ], "policy": policy([])},
    {"name": "category_errors", "policy": policy([], categories=[
        cat("movie.a", MOVIE, "A", ["A"]),
        cat("movie.a", MOVIE, "A2", ["A2"]),
        cat("Movie Bad", MOVIE, "  ", ["a"]),
        cat("movie.dup-path", MOVIE, "dup", ["Ａ"]),
        cat("movie.dup-path2", MOVIE, "dup", ["a"]),
        cat("movie.nfc", MOVIE, "nfc", ["e\u0301"]),
        cat("movie.nfc2", MOVIE, "nfc2", ["\u00e9"]),
        cat("tv.a", TV, "same path other type", ["A"]),
        cat("movie.empty-path", MOVIE, "empty", []),
        cat("movie.deep", MOVIE, "deep", ["1", "2", "3", "4", "5"]),
        cat("movie.illegal", MOVIE, "illegal", [".", "..", " x", "x ", "x.", "a:b", "con", "Com1.txt", "lpt9",
                                                 "a\tb", "", "  ", "ok"]),
        cat("movie.long", MOVIE, "long", ["x" * 65, "y" * 64, "z" * 64, "w" * 50]),
        cat("movie.uncategorized", MOVIE, "未分类"),
        cat("tv.uncategorized", TV, "未分类"),
    ])},
    {"name": "rule_errors", "policy": policy([
        rule("dup", MOVIE, cond("media.year", "equals", 1), target="movie.chinese"),
        rule("dup", MOVIE, cond("media.year", "equals", 1), target="movie.chinese", name=" "),
        rule("Bad Id", [], cond("media.year", "equals", 1), target="movie.chinese"),
        rule("types", [MOVIE, MOVIE], cond("media.year", "equals", 1), target="movie.chinese",
             sources=["Bad", "ok.source", "9x"]),
        rule("label.target", MOVIE, cond("media.year", "equals", 1), kind="label", target="movie.chinese"),
        rule("label.empty", MOVIE, cond("media.year", "equals", 1), kind="label"),
        rule("cat.none", MOVIE, cond("media.year", "equals", 1)),
        rule("cat.missing", MOVIE, cond("media.year", "equals", 1), target="nope"),
        rule("cat.disabled", TV, cond("media.year", "equals", 1), target="tv.off"),
        rule("cat.type", TV, cond("media.year", "equals", 1), target="movie.chinese"),
        rule("cond.unknown", MOVIE, cond("media.nope", "equals", 1), target="movie.chinese"),
        rule("cond.operator", MOVIE, cond("media.year", "contains", 1), target="movie.chinese"),
        rule("cond.networks", MOVIE, cond("media.networks", "contains_any", ["HBO"]), target="movie.chinese"),
        rule("cond.unexpected", MOVIE, cond("media.adult", "is_true", True), target="movie.chinese"),
        rule("cond.empty-in", MOVIE, cond("media.year", "in", []), target="movie.chinese"),
        rule("cond.in-null", MOVIE, cond("media.year", "in", [None]), target="movie.chinese"),
        rule("cond.in-type", MOVIE, cond("media.year", "not_in", [1999, "2000", True]), target="movie.chinese"),
        rule("cond.list-type", MOVIE, cond("media.genre_keys", "contains_all", ["a", 1]), target="movie.chinese"),
        rule("cond.list-empty", MOVIE, cond("media.genre_keys", "contains_none", []), target="movie.chinese"),
        rule("cond.list-scalar", MOVIE, cond("media.genre_keys", "contains_any", "drama"), target="movie.chinese"),
        rule("cond.between-shape", MOVIE, cond("media.year", "between", [1]), target="movie.chinese"),
        rule("cond.between-bool", MOVIE, cond("media.year", "between", [True, 2]), target="movie.chinese"),
        rule("cond.between-order", MOVIE, cond("media.runtime", "between", [100, 10.5]), target="movie.chinese"),
        rule("cond.scalar-type", MOVIE, cond("media.year", "equals", "1999"), target="movie.chinese"),
        rule("cond.scalar-bool", MOVIE, cond("media.runtime", "gt", True), target="movie.chinese"),
        rule("cond.float-year", MOVIE, cond("media.year", "gte", 1999.0), target="movie.chinese"),
        rule("cond.enum", MOVIE, cond("media.type", "equals", "动画"), target="movie.chinese"),
        rule("cond.enum-type", MOVIE, cond("media.type", "equals", 1), target="movie.chinese"),
        rule("cond.string-none", MOVIE, cond("media.language", "equals", None), target="movie.chinese"),
        rule("cond.bool-list", MOVIE, cond("media.adult", "equals", True), target="movie.chinese"),
        rule("cond.number-string", MOVIE, cond("media.language", "starts_with", 3), target="movie.chinese"),
        rule("cond.empty-group", MOVIE, {"all": []}, target="movie.chinese"),
        rule("cond.deep", MOVIE, {"all": [{"any": [{"not": {"all": [cond("media.year", "exists")]}}]}]},
             target="movie.chinese"),
        rule("cond.max", MOVIE, {"any": [cond("media.year", "equals", i) for i in range(31)]},
             target="movie.chinese"),
        rule("cond.douban-unavailable", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese",
             sources=[DOUBAN]),
        rule("cond.unknown-source", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese",
             sources=["custom"]),
        rule("cond.ext-unknown", MOVIE, cond("extensions.x.y", "equals", 1), target="movie.chinese"),
        rule("off.dup", MOVIE, cond("media.year", "equals", 1), target="movie.chinese", enabled=False),
    ])},
    {"name": "fallback_and_alias_errors", "policy": policy([], fallbacks={MOVIE: "tv.cn"},
                                                             field_aliases={
                                                                 "media.nope": {"a": "b"},
                                                                 "media.language": {"": "x", "y": "", "a": "b",
                                                                                    "b": "c", "c": "a", "d": "a"},
                                                             })},
    {"name": "fallback_missing_and_disabled", "policy": policy([], fallbacks={MOVIE: "nope", TV: "tv.off"})},
    {"name": "fallback_empty", "policy": policy([], fallbacks={MOVIE: "", TV: "movie.foreign"})},
    {"name": "too_many_rules", "policy": "__too_many_rules__"},
]

# 超量规则：r0..r1000 共 1001 条电影分类规则，条件 media.year equals i，目标 movie.chinese。
TOO_MANY_RULES_POLICY = policy([
    rule(f"r{i}", MOVIE, cond("media.year", "equals", i), target="movie.chinese") for i in range(1001)
])

# pydantic 结构校验：模型名 → 输入。
SCHEMA_CASES: list[tuple[str, str, Any]] = [
    ("policy_defaults", "policy", {}),
    ("policy_not_object", "policy", []),
    ("policy_coercions", "policy", {"revision": " 7 ", "schema_version": 2.0, "enrichment_mode": "enrich_missing",
                                    "updated_at": "2026-01-02T03:04:05.120+08:00"}),
    ("policy_updated_at_z", "policy", {"updated_at": "2026-01-02T03:04:05Z"}),
    ("policy_updated_at_date", "policy", {"updated_at": "2026-01-02"}),
    ("policy_updated_at_naive", "policy", {"updated_at": "2026-01-02 03:04:05.5"}),
    ("policy_updated_at_unix", "policy", {"updated_at": 1700000000}),
    ("policy_updated_at_bad", "policy", {"updated_at": "bad"}),
    ("policy_bad_scalars", "policy", {"schema_version": "2", "revision": -1, "mode": 1, "enrichment_mode": "x",
                                      "fallbacks": {"x": "y", MOVIE: 1}, "field_aliases": {"a": {"b": 1}, "c": []},
                                      "categories": {}, "rules": None, "extra": 1}),
    ("policy_revision_float", "policy", {"revision": 3.5}),
    ("policy_revision_bool", "policy", {"revision": True}),
    ("policy_revision_text", "policy", {"revision": "x"}),
    ("category_errors", "policy", {"categories": [
        {"id": 1, "media_type": "电影", "name": "x", "enabled": "yes", "path": "abc"},
        {"id": "a", "media_type": "动画", "name": "x", "enabled": "maybe", "labels": [1, None]},
        {"media_type": TV},
        "str",
        {"id": "ok", "media_type": TV, "name": "ok", "enabled": "off", "labels": ["l"], "path": ["p", "q"]},
    ]}),
    ("rule_when_union", "policy", {"rules": [
        {"id": "r", "name": "n", "kind": "category", "when": {"field": "x"}},
        {"id": "r", "name": "n", "kind": "category", "when": {"all": [], "any": []}},
        {"id": "r", "name": "n", "kind": "category", "when": {"all": [{"field": "a", "operator": "bad"}]}},
        {"id": "r", "name": "n", "kind": "category", "when": {"field": "a", "operator": "equals", "value": {"a": 1}}},
        {"id": "r", "name": "n", "kind": "category", "when": 5},
        {"id": "r", "name": "n", "kind": "category", "when": {"any": [{"not": {"all": [{"x": 1}]}}]}},
        {"id": "r", "name": "n", "kind": "category", "when": {"field": "a", "operator": "in",
                                                              "value": [1, [2], {"a": 1}]}},
        {"id": "r", "name": "n", "kind": "label", "when": {"not": None}},
        {"id": "r", "name": "n", "kind": "x", "when": {"all": "a"}, "media_types": ["动画"], "sources": [1],
         "priority": "p", "enabled": None, "target": {"category_id": 1, "labels": "x", "x": 1}},
        {"name": "n", "kind": "category"},
    ]}),
    ("rule_when_ok", "policy", {"rules": [
        {"id": "r", "name": "n", "kind": "category", "priority": "5", "enabled": "true", "media_types": [MOVIE],
         "when": {"not_": {"field": "a", "operator": "exists"}}, "target": {}},
        {"id": "r2", "name": "n", "kind": "label",
         "when": {"any": [{"field": "a", "operator": "in", "value": [1, 2.5, True, None, "x"]},
                          {"not": {"all": [{"field": "b", "operator": "exists", "value": None}]}}]}},
    ]}),
    ("facts_ok", "facts", {"identity": {"media_source": "a", "media_id": "1"},
                           "media": {"type": MOVIE, "year": "1999", "adult": "true", "runtime": 90.0,
                                     "countries": ["US"]},
                           "extensions": {"s": {"a": [1, None, "x"], "b": 1.5, "c": None}},
                           "field_sources": {"media.year": {"media_source": "b", "provider_id": "p",
                                                            "provider_name": "P"}}}),
    ("facts_errors", "facts", {"identity": {"media_source": "a", "media_id": 1},
                               "media": {"type": "动画", "year": "x", "adult": "maybe", "countries": "US",
                                         "runtime": 1.5, "genre_keys": [1], "title": 5, "extra": 1},
                               "extensions": {"s": {"a": {"x": 1}, "b": [[1]]}, "t": 1},
                               "field_sources": {"x": {"media_source": "b"}}}),
    ("facts_missing", "facts", {}),
    ("state_ok", "state", {"active": {"revision": 3}, "history": [{"revision": 2}, {"revision": 1}]}),
    ("state_bad_active", "state", {"active": {"revision": 0}}),
    ("state_bad_history_value", "state", {"active": {"revision": 3}, "history": [{"revision": 0}]}),
    ("state_duplicate", "state", {"active": {"revision": 3}, "history": [{"revision": 2}, {"revision": 2}]}),
    ("state_order", "state", {"active": {"revision": 3}, "history": [{"revision": 1}, {"revision": 2}]}),
    ("state_newer", "state", {"active": {"revision": 3}, "history": [{"revision": 4}]}),
    ("state_too_long", "state", {"active": {"revision": 20}, "history": [{"revision": i} for i in range(19, 8, -1)]}),
    ("state_missing", "state", {"history": []}),
    ("publish_ok", "publish", {"expected_revision": 0, "policy": {}}),
    ("publish_errors", "publish", {"expected_revision": -1, "policy": [], "x": 1}),
    ("publish_missing", "publish", {}),
    ("rollback_ok", "rollback", {"expected_revision": "2"}),
    ("rollback_errors", "rollback", {"expected_revision": 0}),
    ("rollback_missing", "rollback", {"x": 1}),
    ("validate_missing", "validate", {}),
    ("preview_media_missing_id", "preview", {"input": {"kind": "media", "media": {"media_source": "x"}}}),
    ("preview_media_missing_source", "preview", {"input": {"media": {"media_id": "1"}}}),
    ("preview_media_bad_type", "preview", {"input": {"media": {"media_source": "x", "media_id": 1, "type": "动画"}}}),
    ("preview_facts_kind_missing_facts", "preview", {"input": {"kind": "facts"}}),
    ("preview_empty_input", "preview", {"input": {}}),
    ("preview_media_ok", "preview", {"input": {"media": {"media_source": " x ", "media_id": 1, "type": MOVIE}}}),
    ("preview_facts_ok", "preview", {"input": {"facts": {"identity": {"media_source": "a", "media_id": "1"},
                                                         "media": {"type": TV}}}, "policy": None}),
    ("preview_input_not_object", "preview", {"input": "x"}),
    ("preview_missing_input", "preview", {"policy": {}}),
    ("impact_defaults", "impact", {"expected_revision": 1, "policy": {}}),
    ("impact_errors", "impact", {"expected_revision": 0, "policy": {}, "sample_limit": 201, "example_limit": -1,
                                 "samples": [{"identity": {}}]}),
    ("impact_limits_low", "impact", {"expected_revision": 1, "policy": {}, "sample_limit": 0, "example_limit": 51,
                                     "samples": "x"}),
    ("impact_too_many_samples", "impact", {"expected_revision": 1, "policy": {}, "samples": [
        {"identity": {"media_source": "a", "media_id": str(i)}, "media": {"type": MOVIE}} for i in range(201)]}),
]

# MediaInfo.from_dict 载荷 → build_classification_facts。
FACTS_MEDIA_CASES: list[tuple[str, dict[str, Any], Any]] = [
    ("tmdb_movie_full", {
        "type": MOVIE, "title": " 千与千寻 ", "year": "2001", "tmdb_id": 129, "media_source": TMDB, "media_id": "129",
        "original_language": "ja", "origin_country": ["jp", "Japan"], "production_countries": [
            {"iso_3166_1": "US", "name": "United States of America"}],
        "genre_ids": [16, "10765", 14, 999], "genres": [{"id": 16, "name": "动画"}, {"id": 14, "name": "Sci-Fi & Fantasy"},
                                                     "Animation", {"name": " "}, {"id": 1}],
        "adult": False, "runtime": "125", "content_rating": "PG",
        "production_companies": [{"name": "Studio Ghibli"}, {"name": "Studio Ghibli"}, {"id": 2}],
        "networks": [{"name": "NHK"}],
    }, None),
    ("production_countries_fallback", {
        "type": MOVIE, "title": "X", "year": "1999-05-01", "tmdb_id": 1, "media_source": TMDB, "media_id": "1",
        "origin_country": [], "production_countries": [{"iso_3166_1": "gb"}, {"name": "中国大陆"}, {"name": "Atlantis"},
                                                       {"iso_3166_1": "GB"}, "skip"],
        "runtime": None, "episode_run_time": [None, "", "abc", "42"], "adult": "true",
    }, None),
    ("tv_douban", {
        "type": TV, "title": "繁花", "year": "2023", "douban_id": "36151692", "media_source": DOUBAN,
        "media_id": "36151692", "origin_country": "中国大陆", "genres": ["剧情", "爱情", "动作冒险"],
        "episode_run_time": [45, 50], "runtime": 0,
    }, None),
    ("genre_name_aliases", {
        "type": TV, "title": "G", "media_source": TMDB, "media_id": "2", "tmdb_id": 2,
        "genres": [{"name": "Action & Adventure"}, {"name": "war-politics"}, {"name": "Kids"}, {"name": "儿童"},
                   {"name": "SCIENCE_FICTION"}],
        "genre_ids": [10759, 10768],
    }, None),
    ("with_extensions", {"type": MOVIE, "title": "E", "media_source": "plugin.demo", "media_id": "e1"},
     {"plugin.demo": {"score": 7, "tags": ["a"]}}),
    ("year_variants", {"type": MOVIE, "title": "Y", "media_source": TMDB, "media_id": "3", "tmdb_id": 3,
                       "year": "20x1"}, None),
    ("missing_identity", {"type": MOVIE, "title": "No identity"}, None),
    ("unsupported_type", {"type": "未知", "title": "U", "media_source": TMDB, "media_id": "4", "tmdb_id": 4}, None),
]


# ---------------------------------------------------------------------------
# 旧格式：category.yaml 变体与运行时兼容
# ---------------------------------------------------------------------------
LEGACY_YAML_CASES: list[tuple[str, str]] = [
    ("empty_file", ""),
    ("only_comments", "# nothing\n"),
    ("top_level_list", "- a\n- b\n"),
    ("syntax_error", "movie: [\n"),
    ("unknown_top_level", "movie:\n  外语电影:\nanime:\n  x:\n"),
    ("movie_not_mapping", "movie: abc\ntv:\n"),
    ("first_empty_is_fallback", (
        "movie:\n  动画电影:\n    genre_ids: '16'\n  兜底:\n  其后:\n    original_language: 'zh'\n  再兜底:\n"
        "tv:\n  全部字段为空:\n    genre_ids: ''\n    origin_country:\n  其后剧集:\n    origin_country: 'CN'\n")),
    ("no_empty_entry_uses_common_fallback", (
        "movie:\n  华语电影:\n    original_language: 'zh,CN,Yue'\n  未分类:\n    genre_ids: '99'\n"
        "tv:\n  国产剧:\n    origin_country: 'CN,tw,中国香港,Atlantis'\n")),
    ("genre_mixed", (
        "movie:\n  混合:\n    genre_ids: '16,!99,28-30,!10751'\n  已知排除:\n    genre_ids: '!16,!99'\n"
        "  未知:\n    genre_ids: '16,abc'\n  空列表:\n    genre_ids: ','\n")),
    ("years_and_runtime", (
        "movie:\n  年代:\n    release_year: '1990-1992,!1991,abc-def,2000'\n  时长:\n    runtime: '90,!120,long'\n"
        "  成人:\n    adult: 'true,!no,maybe'\n  否成人:\n    adult: 'FALSE'\n")),
    ("unknown_fields", (
        "movie:\n  评分:\n    vote_average: '8,9'\n    status: '!Rumored'\n  非法字段:\n    Bad-Field: 'x'\n"
        "  非字符串值:\n    original_language: 5\n  列表值:\n    original_language: [zh]\n")),
    ("invalid_names", (
        "movie:\n  'a/b':\n    original_language: 'en'\n  ' 前空格':\n    original_language: 'fr'\n"
        "  'x:y':\n    original_language: 'de'\n  123:\n    original_language: 'it'\n  'ok/..':\n"
        "    original_language: 'es'\n  'bad rule': abc\n  '列表规则': [1]\n")),
    ("countries_movie_tv", (
        "movie:\n  欧美:\n    production_countries: 'us,GB,United Kingdom,!cn'\n"
        "tv:\n  欧美剧:\n    origin_country: 'US,FR,GB,DE,ES,IT,NL,PT,RU,UK'\n  未分类:\n")),
    ("fallback_metadata_fields", (
        "movie:\n  空字段:\n    genre_ids:\n    vote_count: ''\n    Bad: ''\n  之后:\n    genre_ids: '16'\n")),
    ("duplicate_common_path", "movie:\n  未分类:\n    genre_ids: '99'\ntv:\n  未分类:\n    genre_ids: '99'\n"),
    ("scalar_types", "movie:\n  True:\n    original_language: 'en'\n  1.5:\n  null:\n"),
]

LEGACY_RESOLVE_CASES: list[dict[str, Any]] = [
    {"name": "default_movie_anim", "media_type": MOVIE, "media_source": TMDB,
     "tmdb_info": {"genre_ids": [16, 18], "original_language": "ja"}},
    {"name": "default_movie_cn", "media_type": MOVIE, "media_source": TMDB,
     "tmdb_info": {"genre_ids": [18], "original_language": "zh"}},
    {"name": "default_movie_foreign", "media_type": MOVIE, "media_source": TMDB,
     "tmdb_info": {"genre_ids": [], "original_language": "en"}},
    {"name": "default_tv_jp", "media_type": TV, "media_source": TMDB,
     "tmdb_info": {"genre_ids": [16], "origin_country": ["jp"]}},
    {"name": "default_tv_west", "media_type": TV, "media_source": TMDB,
     "tmdb_info": {"genre_ids": [18], "origin_country": ["UK"]}},
    {"name": "default_tv_none", "media_type": TV, "media_source": TMDB, "tmdb_info": {"genre_ids": [18]}},
    {"name": "non_tmdb", "media_type": TV, "media_source": DOUBAN, "tmdb_info": {"genre_ids": [16]}},
    {"name": "empty_info", "media_type": MOVIE, "media_source": TMDB, "tmdb_info": {}},
    {"name": "unknown_type", "media_type": "未知", "media_source": TMDB, "tmdb_info": {"genre_ids": [16]}},
    {"name": "custom_years", "media_type": MOVIE, "media_source": TMDB,
     "tmdb_info": {"release_date": "1991-03-01", "production_countries": [{"iso_3166_1": "us"}, "x"]},
     "config": {"movie": {"九十年代非美": {"release_year": "1990-1999", "production_countries": "!US"},
                          "九十年代": {"release_year": "1990-1999,abc-def"}, "其他": None}}},
    {"name": "custom_first_air", "media_type": TV, "media_source": TMDB,
     "tmdb_info": {"first_air_date": "2001-01-01", "vote_average": 8.5, "adult": False},
     "config": {"tv": {"成人": {"adult": "TRUE"}, "高分": {"vote_average": "8.5,9"}, "其他": None}}},
]

EXTENSION_FACT_CASES: list[dict[str, Any]] = [
    {"name": "all_kinds", "fields": ["genre_ids", "origin_country", "production_countries", "release_year",
                                     "vote_average", "adult", "spoken_languages", "missing", "Bad"],
     "tmdb_info": {"genre_ids": [16, 18], "origin_country": "jp", "production_countries": [
         {"iso_3166_1": "us"}, {"name": "x"}, "y"], "first_air_date": "2001-02-03", "vote_average": 7.5,
         "adult": False, "spoken_languages": [{"iso_639_1": "en"}]}},
    {"name": "falsy", "fields": ["genre_ids", "release_year", "production_countries"],
     "tmdb_info": {"genre_ids": [], "release_date": "", "production_countries": "US"}},
]

DISCARD_CASES: list[tuple[str, Any]] = [
    ("not_mapping", [1, 2]),
    ("no_source_fallbacks", {"active": {"revision": 1}, "history": []}),
    ("promote", {"active": {"revision": 2, "fallbacks": {MOVIE: "movie.uncategorized", TV: "tv.custom"},
                            "rules": [{"id": "a", "priority": 5}, {"id": "b", "priority": True}, "junk"],
                            "source_fallbacks": {
                                "themoviedb": {MOVIE: "movie.tmdb", TV: "tv.tmdb"},
                                " Douban ": {MOVIE: "movie.douban", TV: "", "动画": "x"},
                                "plugin.x": {TV: "tv.plugin"},
                                "": {MOVIE: "y"},
                                "bad": "x",
                            }},
                 "history": [{"revision": 1, "source_fallbacks": {"douban": {TV: "tv.d"}},
                              "rules": [{"id": "compat.source-fallback.douban.tv"}]}, "junk"]}),
    ("rules_not_list", {"active": {"revision": 1, "rules": None, "source_fallbacks": {"douban": {MOVIE: "m"}}}}),
]


# ---------------------------------------------------------------------------
# 执行服务与补充
# ---------------------------------------------------------------------------
EXECUTION_POLICY = policy([
    rule("movie.anim", MOVIE, cond("media.genre_keys", "contains_any", ["animation"]), target="movie.animation"),
    rule("movie.cn", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese"),
    rule("movie.foreign", MOVIE, cond("media.language", "not_in", ["zh"]), target="movie.foreign"),
    rule("tv.cn", TV, cond("media.countries", "contains_any", ["CN"]), target="tv.cn"),
    rule("label.adult", [MOVIE, TV], cond("media.adult", "is_true"), kind="label", labels=["adult"]),
], revision=5, enrichment_mode="enrich_missing")

LEGACY_EXEC_POLICY = policy([
    rule("legacy.movie.aaaaaaaaaaaaaaaa.rule", MOVIE,
         cond("extensions.themoviedb.vote_average", "contains_any", ["8.5"]), target="movie.foreign",
         sources=[TMDB]),
    rule("legacy.movie.bbbbbbbbbbbbbbbb.rule", MOVIE,
         cond("extensions.themoviedb.original_language", "contains_any", ["ZH"]), target="movie.chinese",
         sources=[TMDB]),
], revision=2)

MEDIA_TMDB_MOVIE = {
    "type": MOVIE, "title": "霸王别姬", "year": "1993", "tmdb_id": 10997, "imdb_id": "tt0106332",
    "media_source": TMDB, "media_id": "10997", "original_language": "zh", "genre_ids": [18, 10749],
    "origin_country": ["CN"], "adult": False, "vote_average": 8.5,
    "tmdb_info": {"original_language": "zh", "vote_average": 8.5, "genre_ids": [18, 10749]},
}
MEDIA_DOUBAN_TV = {
    "type": TV, "title": "繁花", "year": "2023", "douban_id": "36151692", "tmdb_id": 1396, "imdb_id": "tt9",
    "media_source": DOUBAN, "media_id": "36151692", "genres": ["剧情"],
}
MEDIA_DOUBAN_MOVIE = {
    "type": MOVIE, "title": "无语言", "year": "2020", "douban_id": "1", "tmdb_id": 550, "tvdb_id": 7,
    "bangumi_id": None, "anilist_id": 5, "media_source": DOUBAN, "media_id": "1", "genres": ["动画"],
}

AUTO_CLASSIFICATION = {"recommended": {"category_id": "movie.chinese", "category_path": ["华语电影"],
                                       "rule_id": "movie.cn", "source": "automatic"},
                       "effective": {"category_id": "movie.chinese", "category_path": ["华语电影"],
                                     "rule_id": "movie.cn", "source": "automatic"},
                       "labels": [], "policy_revision": 5, "state": "complete"}
MANUAL_SELECTION = {"category_id": "movie.foreign", "category_path": ["外语电影"], "rule_id": None,
                    "source": "manual"}

FINALIZE_CASES: list[dict[str, Any]] = [
    {"name": "tmdb_movie_active", "policy": EXECUTION_POLICY, "media": MEDIA_TMDB_MOVIE},
    {"name": "tmdb_movie_sync_build_facts", "policy": EXECUTION_POLICY, "media": MEDIA_TMDB_MOVIE,
     "call": "build_facts"},
    {"name": "douban_movie_enriched", "policy": EXECUTION_POLICY, "media": MEDIA_DOUBAN_MOVIE,
     "providers": ["tmdb_full"]},
    {"name": "douban_movie_offline", "policy": EXECUTION_POLICY, "media": MEDIA_DOUBAN_MOVIE,
     "providers": ["tmdb_full"], "allow_enrichment": False},
    {"name": "douban_movie_provider_error", "policy": EXECUTION_POLICY, "media": MEDIA_DOUBAN_MOVIE,
     "providers": ["raises"]},
    {"name": "douban_tv_build_facts_candidate_policy", "policy": EXECUTION_POLICY, "media": MEDIA_DOUBAN_TV,
     "providers": ["tmdb_full"], "call": "build_facts"},
    {"name": "manual_override_preserved", "policy": EXECUTION_POLICY,
     "media": {**MEDIA_TMDB_MOVIE, "classification": {**AUTO_CLASSIFICATION, "effective": MANUAL_SELECTION}}},
    {"name": "subscription_override_preserved", "policy": EXECUTION_POLICY,
     "media": {**MEDIA_TMDB_MOVIE, "classification": {**AUTO_CLASSIFICATION, "effective": {
         **MANUAL_SELECTION, "source": "subscription"}}}},
    {"name": "explicit_override_argument", "policy": EXECUTION_POLICY, "media": MEDIA_TMDB_MOVIE,
     "effective_override": {"category_id": "x", "category_path": ["自选", "子目录"], "source": "manual"}},
    {"name": "degraded_keeps_automatic", "policy": EXECUTION_POLICY,
     "media": {"type": MOVIE, "title": "裁剪", "tmdb_id": 3, "media_source": TMDB, "media_id": "3",
               "classification": AUTO_CLASSIFICATION}},
    {"name": "degraded_other_revision", "policy": {**EXECUTION_POLICY, "revision": 6},
     "media": {"type": MOVIE, "title": "裁剪", "tmdb_id": 3, "media_source": TMDB, "media_id": "3",
               "classification": AUTO_CLASSIFICATION}},
    {"name": "complete_fallback_not_carried", "policy": EXECUTION_POLICY,
     "media": {"type": TV, "title": "完整", "tmdb_id": 4, "media_source": TMDB, "media_id": "4",
               "origin_country": ["US"], "adult": False,
               "classification": {**AUTO_CLASSIFICATION, "effective": {
                   "category_id": "tv.cn", "category_path": ["国产剧"], "rule_id": "tv.cn", "source": "automatic"}}}},
    {"name": "incomplete_identity", "policy": EXECUTION_POLICY,
     "media": {"type": MOVIE, "title": "无身份"}},
    {"name": "incomplete_identity_with_override", "policy": EXECUTION_POLICY,
     "media": {"type": MOVIE, "title": "无身份", "classification": {"effective": MANUAL_SELECTION}}},
    {"name": "unsupported_type", "policy": EXECUTION_POLICY,
     "media": {"type": "未知", "title": "x", "media_source": TMDB, "media_id": "9", "tmdb_id": 9}},
    {"name": "invalid_policy_legacy_fallback", "policy": None,
     "legacy_config": {"movie": {"华语电影": {"original_language": "zh"}, "外语电影": None}},
     "media": MEDIA_TMDB_MOVIE},
    {"name": "invalid_policy_legacy_no_match", "policy": None,
     "legacy_config": {"movie": {"华语电影": {"original_language": "en"}}}, "media": MEDIA_TMDB_MOVIE},
    {"name": "invalid_policy_non_tmdb", "policy": None, "legacy_config": {"movie": {"外语电影": None}},
     "media": MEDIA_DOUBAN_MOVIE},
    {"name": "invalid_policy_manual", "policy": None, "legacy_config": {"movie": {"外语电影": None}},
     "media": {**MEDIA_TMDB_MOVIE, "classification": {**AUTO_CLASSIFICATION, "effective": MANUAL_SELECTION}}},
    {"name": "legacy_rules_tmdb_extension", "policy": LEGACY_EXEC_POLICY, "media": MEDIA_TMDB_MOVIE},
    {"name": "legacy_rules_non_tmdb_compat", "policy": LEGACY_EXEC_POLICY,
     "media": {**MEDIA_DOUBAN_MOVIE, "original_language": "zh"}},
    {"name": "supplied_extensions", "policy": EXTENSION_POLICY,
     "media": {"type": MOVIE, "title": "插件", "media_source": "plugin.demo", "media_id": "p9"},
     "extensions": {"plugin.demo": {"flag": True, "score": 9}}},
]

# 替身 provider：按名称引用；``response`` 为回调原样返回值（或 ``raises``/``sleep``）。
PROVIDERS: dict[str, dict[str, Any]] = {
    "tmdb_full": {"provider_id": "host:TheMovieDbModule", "provider_name": "TheMovieDb", "media_sources": [TMDB],
                  "response": {"media_source": TMDB,
                               "match": {"kind": "external_id", "media_source": TMDB, "media_id": "550"},
                               "facts": {"media.language": "en", "media.countries": ["US"],
                                         "media.genre_keys": ["drama"], "media.adult": True,
                                         "media.networks": ["HBO"], "media.year": 1999,
                                         "media.runtime": "139", "identity.media_source": "x",
                                         "extensions.themoviedb.x": ["1"], "media.unknown": 1}}},
    "tmdb_tv": {"provider_id": "host:TheMovieDbModule", "provider_name": "TheMovieDb", "media_sources": [TMDB],
                "response": {"media_source": TMDB,
                             "match": {"kind": "external_id", "media_source": TMDB, "media_id": "1396"},
                             "facts": {"media.countries": ["US"], "media.networks": ["AMC"]}}},
    "imdb_language": {"provider_id": "host:imdb", "provider_name": "IMDb", "media_sources": ["imdb"],
                      "response": {"media_source": "imdb",
                                   "match": {"kind": "external_id", "media_source": "imdb", "media_id": "tt9"},
                                   "facts": {"media.language": "fr", "media.countries": ["FR"]}}},
    "explicit_mapping": {"provider_id": "plugin:map", "provider_name": "Map", "media_sources": [],
                         "response": {"media_source": "mapper",
                                      "match": {"kind": "explicit_mapping", "media_source": DOUBAN,
                                                "media_id": "36151692"},
                                      "facts": {"media.countries": ["JP"], "media.content_rating": "TV-14"}}},
    "bad_match": {"provider_id": "host:bad", "provider_name": "Bad", "media_sources": [TMDB],
                  "response": {"media_source": TMDB,
                               "match": {"kind": "external_id", "media_source": TMDB, "media_id": "999"},
                               "facts": {"media.countries": ["XX"]}}},
    "same_source": {"provider_id": "host:same", "provider_name": "Same", "media_sources": [DOUBAN, TMDB],
                    "response": {"media_source": DOUBAN,
                                 "match": {"kind": "explicit_mapping", "media_source": DOUBAN,
                                           "media_id": "36151692"},
                                 "facts": {"media.countries": ["XX"]}}},
    "undeclared_source": {"provider_id": "host:undeclared", "provider_name": "Undeclared", "media_sources": [TMDB],
                          "response": {"media_source": "imdb",
                                       "match": {"kind": "external_id", "media_source": "imdb", "media_id": "tt9"},
                                       "facts": {"media.countries": ["XX"]}}},
    "invalid_shape": {"provider_id": "host:invalid", "provider_name": "Invalid", "media_sources": [TMDB],
                      "response": {"media_source": TMDB, "facts": {}}},
    "returns_none": {"provider_id": "host:none", "provider_name": "None", "media_sources": [TMDB], "response": None},
    "raises": {"provider_id": "host:raises", "provider_name": "Raises", "media_sources": [TMDB], "raises": "boom"},
    "slow": {"provider_id": "host:slow", "provider_name": "Slow", "media_sources": ["imdb"], "sleep": 1.0,
             "response": {"media_source": "imdb",
                          "match": {"kind": "external_id", "media_source": "imdb", "media_id": "tt9"},
                          "facts": {"media.language": "xx"}}},
    "primary_only_source": {"provider_id": "host:douban", "provider_name": "Douban", "media_sources": [DOUBAN],
                            "response": None},
    "bad_values": {"provider_id": "host:values", "provider_name": "Values", "media_sources": ["imdb"],
                   "response": {"media_source": "imdb",
                                "match": {"kind": "external_id", "media_source": "imdb", "media_id": "tt9"},
                                "facts": {"media.countries": "US", "media.language": 5, "media.year": 1999.0,
                                          "media.adult": None, "media.runtime": True,
                                          "media.genre_keys": ["drama", 1]}}},
}

ENRICH_POLICY_TV = policy([
    rule("tv.us", TV, {"all": [cond("media.countries", "contains_any", ["US"]),
                               cond("media.networks", "contains_any", ["AMC"]),
                               cond("identity.media_source", "exists"),
                               cond("extensions.douban.x", "exists")]}, target="tv.western"),
    rule("tv.lang", TV, {"any": [cond("media.language", "equals", "fr"),
                                 cond("media.content_rating", "exists"),
                                 cond("media.year", "exists"), cond("media.genre_keys", "exists"),
                                 cond("media.runtime", "exists"), cond("media.adult", "exists")]},
         kind="label", labels=["lang"]),
    rule("tv.off", TV, cond("media.companies", "exists"), kind="label", labels=["x"], enabled=False),
    rule("movie.only", MOVIE, cond("media.title", "exists"), kind="label", labels=["x"]),
    rule("tv.other-source", TV, cond("media.title", "exists"), kind="label", labels=["x"], sources=["imdb"]),
    rule("tv.networks-movie", [TV], cond("media.networks", "exists"), kind="label", labels=["n"]),
], revision=4, enrichment_mode="enrich_missing")

ENRICH_FACTS_TV = facts(DOUBAN, "36151692", TV, title="繁花", year=2023, genre_names=["剧情"])
ENRICH_MEDIA = {"tmdb_id": 1396, "imdb_id": " tt9 ", "douban_id": "36151692", "tvdb_id": None, "bangumi_id": 0,
                "anilist_id": "", "type": TV, "media_source": DOUBAN, "media_id": "36151692"}

ENRICH_CASES: list[dict[str, Any]] = [
    {"name": "multi_provider_order", "providers": ["tmdb_tv", "imdb_language", "explicit_mapping"]},
    {"name": "rejected_responses", "providers": ["bad_match", "same_source", "undeclared_source", "invalid_shape",
                                                 "returns_none", "raises", "bad_values"]},
    {"name": "primary_only_mode", "providers": ["tmdb_tv"], "policy": {**ENRICH_POLICY_TV,
                                                                       "enrichment_mode": "primary_only"}},
    {"name": "provider_owns_primary_only", "providers": ["primary_only_source", "tmdb_tv"]},
    {"name": "no_missing_fields", "providers": ["tmdb_tv"],
     "facts": facts(DOUBAN, "36151692", TV, countries=["CN"], networks=["CCTV"], language="zh", content_rating="G",
                    year=2023, genre_keys=["drama"], runtime=45, adult=False)},
    {"name": "timeout", "providers": ["slow", "tmdb_tv"], "timeout": 0.3, "max_concurrency": 1},
    {"name": "cache_hit_second_call", "providers": ["tmdb_tv"], "repeat": 2, "cache": True},
    {"name": "tmdb_primary_skips_tmdb_provider", "providers": ["tmdb_tv"],
     "facts": facts(TMDB, "1396", TV, title="x"), "media": {**ENRICH_MEDIA, "media_source": TMDB, "media_id": "1396"}},
]


# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------
API_POLICY_V2 = policy([
    rule("movie.cn", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese"),
    rule("tv.cn", TV, cond("media.countries", "contains_any", ["CN"]), target="tv.cn"),
], revision=0)
API_POLICY_V3 = policy([
    rule("movie.anim", MOVIE, cond("media.genre_keys", "contains_any", ["animation"]), target="movie.animation"),
    rule("movie.cn", MOVIE, cond("media.language", "in", ["zh"]), target="movie.chinese", labels=["华语"]),
    rule("tv.cn", TV, cond("media.countries", "contains_any", ["CN", "HK"]), target="tv.cn"),
    rule("tv.west", TV, cond("media.countries", "contains_any", ["US"]), target="tv.western"),
], revision=0, categories=[*BASE_CATEGORIES[:5], cat("tv.cn", TV, "国产剧", ["华语剧"]), *BASE_CATEGORIES[6:]])
API_BAD_POLICY = policy([rule("x", MOVIE, cond("media.nope", "equals", 1), target="nope")], revision=0)

API_DIRECTORIES = [
    {"name": "电影库", "media_type": MOVIE, "media_category_id": "movie.chinese", "media_category": "华语电影"},
    {"name": "剧集库", "media_type": TV, "media_category_id": "", "media_category": ""},
    None,
]
API_DIRECTORIES_BAD = [
    {"name": "电影库", "media_type": MOVIE, "media_category_id": "movie.chinese"},
    {"name": "", "media_type": "动画", "media_category_id": "tv.cn"},
    "junk",
    {"name": "剧集库", "media_type": TV, "media_category_id": "movie.foreign"},
]

API_SAMPLES = [
    facts(TMDB, "1", MOVIE, title="霸王别姬", language="zh"),
    facts(TMDB, "1", MOVIE, title="重复", language="zh"),
    facts(TMDB, "2", MOVIE, title="千与千寻", language="ja", genre_keys=["animation"]),
    facts(" ", "3", MOVIE, title="缺来源"),
    facts(DOUBAN, "4", TV, title="繁花", countries=["CN"]),
    facts(TMDB, "5", TV, title="Breaking Bad", countries=["US"]),
    facts(TMDB, "6", TV, title="未知"),
]

# 近期历史：下载与整理记录（日期决定合并顺序），重新识别替身按 (来源, 编号, 类型) 查表。
API_DOWNLOAD_HISTORY = [
    {"id": 1, "title": "霸王别姬", "type": MOVIE, "year": "1993", "media_source": TMDB, "media_id": "10997",
     "date": "2026-12-01 10:00:00"},
    {"id": 2, "title": "繁花", "type": "tv", "year": "2023", "media_source": DOUBAN, "media_id": "36151692",
     "date": "2026-12-03 10:00:00"},
    {"id": 3, "title": "缺身份", "type": MOVIE, "year": "2020", "media_source": None, "media_id": None,
     "date": "2026-12-04 10:00:00"},
    {"id": 4, "title": "未识别", "type": "电视", "year": "20x", "media_source": TMDB, "media_id": "404",
     "date": "2026-12-05 10:00:00"},
]
API_TRANSFER_HISTORY = [
    {"id": 1, "title": "霸王别姬", "type": MOVIE, "year": "1993", "media_source": TMDB, "media_id": "10997",
     "date": "2026-12-02 10:00:00", "status": True},
    {"id": 2, "title": "千与千寻", "type": "Movie", "year": "2001", "media_source": TMDB, "media_id": "129",
     "date": "2026-12-06 10:00:00", "status": True},
    {"id": 3, "title": "失败记录", "type": MOVIE, "year": "2001", "media_source": TMDB, "media_id": "777",
     "date": "2026-12-07 10:00:00", "status": False},
    {"id": 4, "title": "身份不符", "type": TV, "year": "2011", "media_source": TMDB, "media_id": "1399",
     "date": "2026-12-08 10:00:00", "status": True},
]
API_RECOGNIZED = {
    "themoviedb|10997|电影": {**MEDIA_TMDB_MOVIE},
    "douban|36151692|电视剧": {**MEDIA_DOUBAN_TV, "origin_country": ["CN"]},
    "themoviedb|129|电影": {"type": MOVIE, "title": "千与千寻", "year": "2001", "tmdb_id": 129,
                           "media_source": TMDB, "media_id": "129", "original_language": "ja",
                           "genre_ids": [16]},
    "themoviedb|1399|电视剧": {"type": TV, "title": "其他", "tmdb_id": 1400, "media_source": TMDB,
                            "media_id": "1400"},
}

PREVIEW_MEDIA = {"type": MOVIE, "title": "千与千寻", "year": "2001", "tmdb_id": 129, "media_source": TMDB,
                 "media_id": "129", "original_language": "ja", "genre_ids": [16], "adult": False,
                 "classification_facts": {"extensions.plugin.demo.score": 9, "extensions.bad": 1, "media.x": 1,
                                          "extensions.plugin.demo.tags": ["a", None], "extensions.p.q": {"x": 1}},
                 "tmdb_info": {"original_language": "ja", "vote_average": 8.5}}
PREVIEW_MEDIA_PLUGIN = {"type": TV, "title": "插件剧", "media_source": "plugin.demo", "media_id": "x1",
                        "year": 2020, "adult": "true", "runtime": "45",
                        "classification_facts": {"extensions.plugin.demo.score": 9}}


def req(method: str, path: str, user: str = "admin", body: Any = None, *, raw: str | None = None,
        query: dict[str, str] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = {"method": method, "path": path, "user": user}
    if body is not None:
        out["body"] = body
    if raw is not None:
        out["raw"] = raw
    if query is not None:
        out["query"] = query
    return out


C = "/media/classification"
API_SCENARIOS: list[dict[str, Any]] = [
    {"name": "fresh_install_default", "setup": {"initialize": "default"}, "requests": [
        req("GET", C + "/policy", "user"),
        req("GET", C + "/policy", "user", query={"template": "default"}),
        req("GET", C + "/policy", "user", query={"template": "other"}),
        req("GET", C + "/history"),
        req("GET", C + "/history", "user"),
        req("GET", C + "/fields", "user"),
        req("GET", "/media/category", "user"),
        req("GET", "/media/category/config", "user"),
    ]},
    {"name": "publish_conflict_validation_history_rollback", "setup": {"initialize": "default",
                                                                       "directories": API_DIRECTORIES}, "requests": [
        req("PUT", C + "/policy", "user", {"expected_revision": 1, "policy": API_POLICY_V2}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 0, "policy": API_POLICY_V2}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 1, "policy": API_BAD_POLICY}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 1, "policy": {
            **API_POLICY_V2, "categories": [c for c in BASE_CATEGORIES if c["id"] != "movie.chinese"],
            "rules": []}}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 1, "policy": API_POLICY_V2}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 2, "policy": API_POLICY_V3}),
        req("GET", C + "/policy", "user"),
        req("GET", C + "/history"),
        req("POST", C + "/rollback/2", "admin", {"expected_revision": 2}),
        req("POST", C + "/rollback/9", "admin", {"expected_revision": 3}),
        req("POST", C + "/rollback/1", "user", {"expected_revision": 3}),
        req("POST", C + "/rollback/2", "admin", {"expected_revision": 3}),
        req("POST", C + "/rollback/1", "admin", {"expected_revision": 4}),
        req("POST", C + "/rollback/abc", "admin", {"expected_revision": 5}),
        req("POST", C + "/rollback/1", "admin", {"expected_revision": 0}),
        req("POST", C + "/rollback/1", "admin", raw="{bad"),
        req("GET", C + "/history"),
        req("GET", "/media/category", "user"),
        req("GET", "/media/category/config", "user"),
    ]},
    {"name": "publish_body_errors", "setup": {"initialize": "default"}, "requests": [
        req("PUT", C + "/policy", "admin", raw=""),
        req("PUT", C + "/policy", "admin", raw="[1]"),
        req("PUT", C + "/policy", "admin", {"expected_revision": "x", "policy": {"rules": [{"when": 5}]}}),
        req("PUT", C + "/policy", "admin", {"policy": {"categories": [{"id": "a"}]}, "extra": True}),
        req("POST", C + "/validate", "admin", {"policy": API_BAD_POLICY}),
        req("POST", C + "/validate", "admin", {"policy": API_POLICY_V3}),
        req("POST", C + "/validate", "user", {"policy": API_POLICY_V3}),
        req("POST", C + "/validate", "admin", {"policy": "x"}),
    ]},
    {"name": "directory_references_block_publish", "setup": {"initialize": "default",
                                                             "directories": API_DIRECTORIES_BAD}, "requests": [
        req("POST", C + "/validate", "admin", {"policy": API_POLICY_V2}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 1, "policy": API_POLICY_V2}),
    ]},
    {"name": "directories_not_list", "setup": {"initialize": "default", "directories": {"x": 1}}, "requests": [
        req("POST", C + "/validate", "admin", {"policy": API_POLICY_V2}),
    ]},
    {"name": "preview", "setup": {"initialize": "policy", "policy": API_POLICY_V3}, "requests": [
        req("POST", C + "/preview", "user", {"input": {"kind": "facts", "facts": API_SAMPLES[0]}}),
        req("POST", C + "/preview", "user", {"input": {"facts": API_SAMPLES[6]}}),
        req("POST", C + "/preview", "user", {"input": {"kind": "media", "media": PREVIEW_MEDIA}}),
        req("POST", C + "/preview", "user", {"input": {"media": PREVIEW_MEDIA_PLUGIN}}),
        req("POST", C + "/preview", "user", {"input": {"media": PREVIEW_MEDIA}, "policy": API_POLICY_V2}),
        req("POST", C + "/preview", "user", {"input": {"media": PREVIEW_MEDIA}, "policy": API_BAD_POLICY}),
        req("POST", C + "/preview", "user", {"input": {"media": {"media_source": "x"}}}),
        req("POST", C + "/preview", "user", {"input": {"facts": API_SAMPLES[0]}, "policy": {"x": 1}}),
    ]},
    {"name": "impact_samples", "setup": {"initialize": "policy", "policy": API_POLICY_V2}, "requests": [
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3, "samples": API_SAMPLES,
                                             "sample_limit": 4, "example_limit": 1}),
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3,
                                             "samples": API_SAMPLES}),
        req("POST", C + "/impact", "admin", {"expected_revision": 1, "policy": API_POLICY_V3}),
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_BAD_POLICY}),
        req("POST", C + "/impact", "user", {"expected_revision": 2, "policy": API_POLICY_V3}),
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3,
                                             "sample_limit": 500}),
    ]},
    {"name": "impact_recent_history", "setup": {"initialize": "policy", "policy": API_POLICY_V2,
                                                "download_history": API_DOWNLOAD_HISTORY,
                                                "transfer_history": API_TRANSFER_HISTORY}, "requests": [
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3}),
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3, "sample_limit": 2}),
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V2, "sample_limit": 1}),
    ]},
    {"name": "impact_empty_history", "setup": {"initialize": "policy", "policy": API_POLICY_V2}, "requests": [
        req("POST", C + "/impact", "admin", {"expected_revision": 2, "policy": API_POLICY_V3}),
    ]},
    {"name": "corrupt_state", "setup": {"raw_state": {"active": {"revision": "bad"}}}, "requests": [
        req("GET", C + "/policy", "user"),
        req("GET", C + "/policy", "user", query={"template": "default"}),
        req("GET", C + "/history"),
        req("GET", C + "/fields", "user"),
        req("POST", C + "/preview", "user", {"input": {"facts": API_SAMPLES[0]}}),
        req("POST", C + "/preview", "user", {"input": {"facts": API_SAMPLES[0]}, "policy": API_POLICY_V2}),
        req("POST", C + "/impact", "admin", {"expected_revision": 1, "policy": API_POLICY_V2}),
        req("POST", C + "/rollback/1", "admin", {"expected_revision": 1}),
        req("PUT", C + "/policy", "admin", {"expected_revision": 0, "policy": API_POLICY_V2}),
        req("GET", "/media/category", "user"),
    ]},
    {"name": "legacy_migration_invalid_then_recover", "setup": {"legacy_yaml": (
        "movie:\n  华语电影:\n    original_language: 'zh'\n  非法字段:\n    Bad-Field: 'x'\n  外语电影:\n")},
     "requests": [
         req("GET", C + "/policy", "user"),
         req("GET", "/media/category", "user"),
         req("GET", "/media/category/config", "user"),
         req("PUT", C + "/policy", "admin", {"expected_revision": 1, "policy": API_POLICY_V2}),
         req("PUT", C + "/policy", "admin", {"expected_revision": 0, "policy": API_POLICY_V2}),
         req("GET", C + "/policy", "user"),
         req("GET", C + "/history"),
     ]},
    {"name": "legacy_migration_valid", "setup": {"legacy_yaml": (
        "movie:\n  华语电影:\n    original_language: 'zh,cn'\n  高分:\n    vote_average: '8,9'\n  外语电影:\n"
        "tv:\n  国产剧:\n    origin_country: 'CN'\n  未分类:\n")},
     "requests": [
         req("GET", C + "/policy", "user"),
         req("GET", C + "/fields", "user"),
         req("GET", "/media/category", "user"),
         req("GET", "/media/category/config", "user"),
         req("POST", C + "/validate", "admin", {"policy": "__active__"}),
     ]},
]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> None:
    """导入 Python 版运行时：站点资源占位与识别装配（与 export_recognition_contract.py 相同）。"""
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.adapters.system import rust as rust_accelerator  # noqa: PLC0415
    from app.domain.meta.customization import configure_customization_provider  # noqa: PLC0415
    from app.domain.meta.releasegroup import configure_release_groups_provider  # noqa: PLC0415
    from app.domain.meta.runtime import configure_recognition_runtime  # noqa: PLC0415
    from app.domain.meta.variant import configure_content_variant_provider  # noqa: PLC0415
    from app.domain.meta.words import configure_custom_words_provider  # noqa: PLC0415
    from app.domain.metainfo import clear_rust_parse_options_cache  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    configure_customization_provider(lambda: [])
    configure_content_variant_provider(lambda: [])
    configure_release_groups_provider(lambda: [])
    configure_custom_words_provider(lambda: [])
    configure_recognition_runtime(
        media_extensions_provider=lambda: (*settings.RMT_MEDIAEXT, *settings.RMT_SUBEXT, *settings.RMT_AUDIOEXT),
        accelerator=rust_accelerator,
    )
    clear_rust_parse_options_cache()


def _errors(error: Any) -> list[dict[str, Any]]:
    return [{"loc": list(item["loc"]), "msg": item["msg"], "type": item["type"]}
            for item in error.errors(include_url=False, include_input=False, include_context=False)]


def _dump(model: Any) -> Any:
    return json.loads(json.dumps(model.model_dump(mode="json"), ensure_ascii=False))


def child_vocabulary(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from app.application.classification.configuration import build_default_classification_policy  # noqa: PLC0415
    from app.domain.classification import validation, vocabulary  # noqa: PLC0415
    from app.domain.classification.fields import VALUE_TYPE_OPERATORS, standard_field_definitions  # noqa: PLC0415
    from app.domain.classification.sources import (  # noqa: PLC0415
        BUILTIN_CLASSIFICATION_SOURCES,
        builtin_source_field_support,
    )

    return {
        "tmdb_genre_keys": vocabulary.TMDB_GENRE_KEYS,
        "tmdb_composite_genre_keys": {key: list(value) for key, value in vocabulary.TMDB_COMPOSITE_GENRE_KEYS.items()},
        "genre_key_aliases": vocabulary.GENRE_KEY_ALIASES,
        "country_code_aliases": vocabulary.COUNTRY_CODE_ALIASES,
        "value_type_operators": {key: list(value) for key, value in VALUE_TYPE_OPERATORS.items()},
        "builtin_sources": list(BUILTIN_CLASSIFICATION_SOURCES),
        "source_field_support": {source: builtin_source_field_support(source)
                                 for source in BUILTIN_CLASSIFICATION_SOURCES},
        "standard_fields": [_dump(item) for item in standard_field_definitions()],
        "country_options": [_dump(item) for item in vocabulary.classification_field_options("media.countries")],
        "limits": {
            "max_category_depth": validation.MAX_CATEGORY_DEPTH,
            "max_category_segment_length": validation.MAX_CATEGORY_SEGMENT_LENGTH,
            "max_category_path_length": validation.MAX_CATEGORY_PATH_LENGTH,
            "max_condition_depth": validation.MAX_CONDITION_DEPTH,
            "max_conditions_per_rule": validation.MAX_CONDITIONS_PER_RULE,
            "max_rules": validation.MAX_RULES,
            "max_total_conditions": validation.MAX_TOTAL_CONDITIONS,
        },
        "default_policy": _dump(build_default_classification_policy()),
    }


def child_domain(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    from pydantic import ValidationError  # noqa: PLC0415

    from app.application.classification.configuration import build_default_classification_policy  # noqa: PLC0415
    from app.application.classification.execution import evaluate_classification_facts  # noqa: PLC0415
    from app.domain.classification.facts import build_classification_facts  # noqa: PLC0415
    from app.domain.classification.validation import ClassificationPolicyValidator  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas import category as schemas  # noqa: PLC0415

    models = {
        "policy": schemas.ClassificationPolicy, "facts": schemas.ClassificationFacts,
        "state": schemas.ClassificationPolicyState, "publish": schemas.ClassificationPolicyPublishRequest,
        "rollback": schemas.ClassificationPolicyRollbackRequest, "validate": schemas.ClassificationPolicyValidateRequest,
        "preview": schemas.ClassificationPreviewRequest, "impact": schemas.ClassificationImpactRequest,
    }
    schema_cases = []
    for name, model_name, value in SCHEMA_CASES:
        try:
            result: dict[str, Any] = {"ok": _dump(models[model_name].model_validate(value))}
        except ValidationError as error:
            result = {"errors": _errors(error)}
        schema_cases.append({"name": name, "model": model_name, "input": value, **result})

    default_policy = _dump(build_default_classification_policy())
    validation_cases = []
    for case in VALIDATION_CASES:
        raw = {"__default__": default_policy, "__too_many_rules__": TOO_MANY_RULES_POLICY}.get(
            case["policy"], case["policy"]) if isinstance(case["policy"], str) else case["policy"]
        extra = [schemas.ClassificationFieldDefinition.model_validate(item) for item in case.get("extra_fields", [])]
        parsed = schemas.ClassificationPolicy.model_validate(raw)
        result = ClassificationPolicyValidator.validate(parsed, extra_fields=extra)
        # 内置默认策略与超量规则策略只记标记：前者见 vocabulary.json，后者由回放按同一规则生成。
        validation_cases.append({"name": case["name"], "policy": case["policy"],
                                 "extra_fields": [_dump(item) for item in extra],
                                 "result": _dump(result)})

    evaluation_cases = []
    groups = [("operator", OPERATOR_POLICY, EVAL_FACTS), ("extension", EXTENSION_POLICY, EXTENSION_FACTS),
              ("default", default_policy, DEFAULT_POLICY_FACTS)]
    for group, raw_policy, items in groups:
        parsed_policy = schemas.ClassificationPolicy.model_validate(raw_policy)
        for name, raw_facts in items:
            parsed_facts = schemas.ClassificationFacts.model_validate(raw_facts)
            for trace in (True, False):
                evaluation = evaluate_classification_facts(parsed_policy, parsed_facts, trace=trace)
                evaluation_cases.append({"name": f"{name}{'' if trace else '_no_trace'}", "policy": group,
                                         "facts": raw_facts, "trace": trace, "evaluation": _dump(evaluation)})

    facts_cases = []
    for name, media_payload, extensions in FACTS_MEDIA_CASES:
        media = MediaInfo()
        media.from_dict(json.loads(json.dumps(media_payload)))
        try:
            value: dict[str, Any] = {"facts": _dump(build_classification_facts(media, extensions=extensions))}
        except ValueError as error:
            value = {"error": str(error)}
        facts_cases.append({"name": name, "media": media_payload, "extensions": extensions, **value})

    return {
        "policies": {"operator": OPERATOR_POLICY, "extension": EXTENSION_POLICY, "default": default_policy},
        "schema": schema_cases, "validation": validation_cases, "evaluation": evaluation_cases,
        "facts": facts_cases,
    }


def child_legacy(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    import io  # noqa: PLC0415

    import ruamel.yaml  # noqa: PLC0415

    from app.application.classification.legacy import (  # noqa: PLC0415
        build_legacy_tmdb_extension_facts,
        legacy_extension_fields_from_policy,
        migrate_legacy_category_config,
        project_policy_to_legacy_category_projection,
        resolve_legacy_tmdb_category,
    )
    from app.db.adapters.classification import discard_removed_source_fallbacks  # noqa: PLC0415
    from app.domain.classification.validation import ClassificationPolicyValidator  # noqa: PLC0415
    from app.schemas.category import CategoryConfig, ClassificationFieldDefinition, ClassificationPolicy  # noqa: PLC0415
    from app.startup.composition.classification import _legacy_config_snapshot  # noqa: PLC0415

    def diag(item: Any) -> dict[str, Any]:
        return {"severity": item.severity, "code": item.code, "message": item.message, "path": list(item.path)}

    def plain(value: Any) -> Any:
        if isinstance(value, dict):
            return {str(k) if not isinstance(k, (int, float, bool)) and k is not None else k: plain(v)
                    for k, v in value.items()}
        if isinstance(value, list):
            return [plain(v) for v in value]
        return value

    def load(text: str) -> Any:
        """同启动组合根 ``_load_legacy_yaml``（从文本读取）。"""
        value = ruamel.yaml.YAML(typ="safe").load(io.StringIO(text))
        if value is None:
            return {}
        if not isinstance(value, dict):
            raise ValueError("category.yaml 顶层必须是映射")
        return value

    yaml_cases = [("official_default", (Path(payload["python_repo"]) / "config" / "category.yaml").read_text(
        encoding="utf-8")), *LEGACY_YAML_CASES]
    migrations = []
    for name, text in yaml_cases:
        try:
            raw = load(text)
        except ValueError as error:
            migrations.append({"name": name, "yaml": text, "load_error": str(error)})
            continue
        except Exception as error:  # noqa: BLE001
            migrations.append({"name": name, "yaml": text, "load_error": None, "load_error_type": type(error).__name__})
            continue
        result = migrate_legacy_category_config(raw)
        validation = ClassificationPolicyValidator.validate(result.policy, extra_fields=result.extra_fields)
        projection = project_policy_to_legacy_category_projection(result.policy)
        migrations.append({
            "name": name, "yaml": text,
            "policy": _dump(result.policy), "extra_fields": [_dump(item) for item in result.extra_fields],
            "issues": [diag(item) for item in result.issues], "valid": result.valid,
            "publish_validation": _dump(validation),
            "snapshot": _legacy_config_snapshot(raw).model_dump(mode="json"),
            "projection": {"config": projection.config.model_dump(mode="json"),
                           "diagnostics": [diag(item) for item in projection.diagnostics]},
            "extension_fields_from_policy": [_dump(item) for item in legacy_extension_fields_from_policy(
                result.policy)],
        })

    default_config = load((Path(payload["python_repo"]) / "config" / "category.yaml").read_text(encoding="utf-8"))
    resolves = []
    for case in LEGACY_RESOLVE_CASES:
        config = CategoryConfig.model_validate(case.get("config", default_config))
        resolves.append({**case, "config": config.model_dump(mode="json"),
                         "result": resolve_legacy_tmdb_category(config, media_type=case["media_type"],
                                                                media_source=case["media_source"],
                                                                tmdb_info=case["tmdb_info"])})

    extension_facts = []
    for case in EXTENSION_FACT_CASES:
        fields = [ClassificationFieldDefinition(id=f"extensions.themoviedb.{name}", label=name,
                                                value_type="string_list", source_support={"themoviedb": "extension"})
                  for name in case["fields"]]
        rules = [{"id": f"r{index}", "name": "r", "kind": "label", "media_types": [MOVIE],
                  "when": {"field": f"extensions.themoviedb.{name}", "operator": "exists"},
                  "target": {"labels": ["x"]}} for index, name in enumerate(case["fields"])]
        rule_policy = ClassificationPolicy.model_validate({"rules": rules})
        extension_facts.append({**case,
                                "from_fields": build_legacy_tmdb_extension_facts(fields, case["tmdb_info"]),
                                "from_policy": build_legacy_tmdb_extension_facts(rule_policy, case["tmdb_info"])})

    discards = [{"name": name, "input": value, "output": discard_removed_source_fallbacks(value)}
                for name, value in DISCARD_CASES]

    projections = []
    for name, raw_policy in (("operator_policy", OPERATOR_POLICY), ("extension_policy", EXTENSION_POLICY),
                             ("hand_written_legacy", policy([
                                 rule("legacy.movie.1111111111111111.rule", MOVIE, {"all": [
                                     cond("media.genre_keys", "contains_any", ["animation", "nope"]),
                                     cond("media.genre_keys", "contains_none", ["documentary"]),
                                     cond("media.language", "not_in", ["en"]),
                                     cond("media.language", "equals", "x"),
                                     cond("media.countries", "contains_none", ["us"]),
                                     cond("media.countries", "exists"),
                                     cond("media.year", "in", [1999, 2000]),
                                     cond("media.year", "gt", 1),
                                     cond("media.runtime", "not_in", [90]),
                                     cond("media.runtime", "lt", 1),
                                     cond("media.adult", "is_false"),
                                     cond("media.adult", "exists"),
                                     cond("media.title", "exists"),
                                     cond("extensions.themoviedb.vote_average", "contains_none", ["8"]),
                                     cond("media.genre_keys", "exists"),
                                 ]}, target="legacy.movie.1111111111111111"),
                                 rule("legacy.tv.2222222222222222.rule", TV, cond("media.countries", "contains_any",
                                                                                  ["CN"]),
                                      target="legacy.tv.2222222222222222"),
                                 rule("legacy.tv.4444444444444444.rule", TV, cond("identity.media_source", "equals",
                                                                                  TMDB),
                                      target="legacy.tv.4444444444444444", enabled=False),
                                 rule("archived", TV, cond("media.year", "exists"), kind="label", enabled=False,
                                      labels=["legacy-category:legacy.tv.5555555555555555"]),
                             ], categories=[
                                 cat("legacy.movie.1111111111111111", MOVIE, "混合"),
                                 cat("legacy.movie.3333333333333333", MOVIE, "无规则"),
                                 cat("legacy.tv.2222222222222222", TV, "国产"),
                                 cat("legacy.tv.4444444444444444", TV, "占位"),
                                 cat("legacy.tv.5555555555555555", TV, "归档", enabled=False),
                                 cat("legacy.tv.6666666666666666", TV, "兜底"),
                                 cat("legacy.anime.1", TV, "非迁移前缀"),
                                 cat("movie.uncategorized", MOVIE, "未分类"),
                             ], fallbacks={MOVIE: "movie.uncategorized", TV: "legacy.tv.6666666666666666"},
                                 field_aliases={"media.language": {"EN": "en", "En": "en", "en_us": "en"},
                                                "media.countries": {"us": "US", "Us": "US"},
                                                "extensions.themoviedb.vote_average": {"8": "8"}}))):
        parsed = ClassificationPolicy.model_validate(raw_policy)
        projection = project_policy_to_legacy_category_projection(parsed)
        projections.append({"name": name, "policy": raw_policy,
                            "config": projection.config.model_dump(mode="json"),
                            "diagnostics": [diag(item) for item in projection.diagnostics],
                            "extension_fields_from_policy": [_dump(item) for item in
                                                             legacy_extension_fields_from_policy(parsed)]})

    return {"migrations": plain(migrations), "resolve": resolves, "extension_facts": extension_facts,
            "discard_removed_source_fallbacks": discards, "projections": projections}


def child_execution(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    import asyncio  # noqa: PLC0415
    import time  # noqa: PLC0415
    from concurrent.futures import ThreadPoolExecutor  # noqa: PLC0415

    from app.application.classification.enrichment import (  # noqa: PLC0415
        ClassificationEnrichmentProvider,
        ClassificationEnrichmentService,
    )
    from app.application.classification.execution import ClassificationExecutionService  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.category import (  # noqa: PLC0415
        CategoryConfig,
        ClassificationFacts,
        ClassificationPolicy,
        ClassificationSelection,
    )
    from app.startup.composition.enrichment import RuntimeClassificationEnrichmentCache  # noqa: PLC0415

    executor = ThreadPoolExecutor(max_workers=8)

    class Runtime:
        def __init__(self, raw_policy: Any, legacy: Any) -> None:
            self.policy = None if raw_policy is None else ClassificationPolicy.model_validate(raw_policy)
            self.legacy = CategoryConfig.model_validate(legacy or {})

        def active_policy(self) -> Any:
            return None if self.policy is None else self.policy.model_copy(deep=True)

        def legacy_config(self) -> Any:
            return self.legacy.model_copy(deep=True)

    def make_providers(names: list[str], log: list[dict[str, Any]]) -> list[Any]:
        providers = []
        for name in names:
            spec = PROVIDERS[name]

            def callback(request: Any, spec: dict[str, Any] = spec) -> Any:
                dumped = _dump(request)
                dumped["timeout_seconds"] = "<remaining>"
                log.append({"provider_id": spec["provider_id"], "request": dumped})
                if "sleep" in spec:
                    time.sleep(spec["sleep"])
                if "raises" in spec:
                    raise RuntimeError(spec["raises"])
                return json.loads(json.dumps(spec["response"]))

            providers.append(ClassificationEnrichmentProvider(
                provider_id=spec["provider_id"], provider_name=spec["provider_name"],
                media_sources=tuple(spec["media_sources"]), callback=callback))
        return providers

    class Catalog:
        def __init__(self, providers: list[Any]) -> None:
            self._providers = tuple(providers)

        def providers(self) -> Any:
            return self._providers

    def media_from(payload_media: dict[str, Any]) -> Any:
        media = MediaInfo()
        media.from_dict(json.loads(json.dumps(payload_media)))
        return media

    def finalized_view(media: Any) -> dict[str, Any]:
        data = media.to_dict()
        return {"classification": data["classification"], "library_category": data["library_category"],
                "category": data["category"], "media_source": data["media_source"], "media_id": data["media_id"]}

    async def run_finalize(case: dict[str, Any]) -> dict[str, Any]:
        log: list[dict[str, Any]] = []
        warnings: list[str] = []
        enrichment = None
        if case.get("providers"):
            enrichment = ClassificationEnrichmentService(
                Catalog(make_providers(case["providers"], log)), submit=executor.submit, logger=warnings.append)
        service = ClassificationExecutionService(Runtime(case["policy"], case.get("legacy_config")),
                                                 enrichment=enrichment)
        media = media_from(case["media"])
        before = media.to_dict()
        if case.get("call") == "build_facts":
            result = await service.async_build_facts(media)
            out: dict[str, Any] = {"facts": None if result is None else _dump(result)}
        else:
            override = case.get("effective_override")
            finalized = await service.async_finalize(
                media, extensions=case.get("extensions"),
                effective_override=None if override is None else ClassificationSelection.model_validate(override),
                allow_enrichment=case.get("allow_enrichment", True))
            out = {"result": finalized_view(finalized), "isolated": finalized is not media}
        out["original_unchanged"] = media.to_dict() == before
        # 提供方在线程中并发执行，调用与告警按完成顺序记录；按提供方排序以保持输出稳定。
        out["provider_calls"] = sorted(log, key=lambda item: item["provider_id"])
        out["warnings"] = sorted(item.split(" error=")[0] for item in warnings)
        return out

    async def run_enrich(case: dict[str, Any]) -> dict[str, Any]:
        log: list[dict[str, Any]] = []
        warnings: list[str] = []
        service = ClassificationEnrichmentService(
            Catalog(make_providers(case["providers"], log)), submit=executor.submit,
            cache=RuntimeClassificationEnrichmentCache() if case.get("cache") else None,
            timeout_seconds=case.get("timeout", 3.0), max_concurrency=case.get("max_concurrency", 3),
            logger=warnings.append)
        policy_model = ClassificationPolicy.model_validate(case.get("policy", ENRICH_POLICY_TV))
        facts_model = ClassificationFacts.model_validate(case.get("facts", ENRICH_FACTS_TV))
        media = media_from(case.get("media", ENRICH_MEDIA))
        results = []
        for _ in range(case.get("repeat", 1)):
            results.append(_dump(await service.async_enrich(policy_model, facts_model, media)))
        from app.application.classification import enrichment as enrichment_module  # noqa: PLC0415

        calls = enrichment_module.ClassificationEnrichmentService._build_calls(service, policy_model, facts_model,
                                                                                 media)
        return {"results": results, "provider_calls": sorted(log, key=lambda item: item["provider_id"]),
                "cache_keys": [call.cache_key for call in calls],
                "warnings": sorted(item.split(" error=")[0] for item in warnings)}

    async def main() -> Any:
        from app.runtime.cache import MemoryBackend  # noqa: PLC0415
        from app.startup.composition.cache import configure_cache_composition  # noqa: PLC0415

        configure_cache_composition()
        finalize = []
        for case in FINALIZE_CASES:
            finalize.append({**case, **(await run_finalize(case))})
        enrich = []
        for case in ENRICH_CASES:
            MemoryBackend._region_caches.clear()
            enrich.append({**case, **(await run_enrich(case))})
        return {"providers": PROVIDERS, "enrich_policy": ENRICH_POLICY_TV, "enrich_facts": ENRICH_FACTS_TV,
                "enrich_media": ENRICH_MEDIA, "finalize": finalize, "enrich": enrich}

    try:
        return asyncio.run(main())
    finally:
        executor.shutdown(wait=True)


# ---------------------------------------------------------------------------
# 识别链（mock 代理）
# ---------------------------------------------------------------------------
CHAIN_POLICY = policy([
    rule("movie.anim", MOVIE, cond("media.genre_keys", "contains_any", ["animation"]), target="movie.animation"),
    rule("movie.drama.us", MOVIE, {"all": [cond("media.genre_keys", "contains_any", ["drama"]),
                                           cond("media.countries", "contains_any", ["US"])]},
         target="movie.foreign", labels=["drama"]),
    rule("tv.us", TV, cond("media.countries", "contains_any", ["US"]), target="tv.western"),
    rule("label.network", TV, cond("media.networks", "contains_any", ["AMC"]), kind="label", labels=["amc"]),
], revision=8, enrichment_mode="enrich_missing")


def _load_recognition_exporter() -> Any:
    spec = importlib.util.spec_from_file_location("export_recognition_contract",
                                                  SCRIPTS / "export_recognition_contract.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


CHAIN_INJECTION = r'''
from concurrent.futures import ThreadPoolExecutor as _Pool
from app.application.classification.enrichment import ClassificationEnrichmentService
from app.application.classification.execution import ClassificationExecutionService
from app.schemas.category import CategoryConfig as _CategoryConfig, ClassificationFacts as _Facts, ClassificationPolicy as _Policy
from app.startup.composition.enrichment import (
    RuntimeClassificationEnrichmentCache as _EnrichmentCache,
    RuntimeClassificationEnrichmentProviderCatalog as _ProviderCatalog,
)

_POOL = _Pool(max_workers=3)
CLASSIFICATION = {"policy": None, "service": None, "warnings": []}


class _ClassificationRuntime:
    def active_policy(self):
        policy = CLASSIFICATION["policy"]
        return None if policy is None else policy.model_copy(deep=True)

    def legacy_config(self):
        return _CategoryConfig()


class _ModuleManager:
    def list_specs(self):
        return (types.SimpleNamespace(id="TheMovieDbModule", metadata={"name": "TheMovieDb"}),
                types.SimpleNamespace(id="DoubanModule", metadata={"name": "豆瓣"}))

    def get_running_module(self, module_id):
        return {"TheMovieDbModule": CATALOG.modules[0], "DoubanModule": CATALOG.modules[1]}.get(module_id)


_ENRICHMENT = ClassificationEnrichmentService(
    _ProviderCatalog(module_manager=_ModuleManager, plugin_manager=lambda: None),
    submit=_POOL.submit, cache=_EnrichmentCache(), logger=CLASSIFICATION["warnings"].append)
CLASSIFICATION["service"] = ClassificationExecutionService(_ClassificationRuntime(), enrichment=_ENRICHMENT)

_orig_run_call = run_call


async def run_call(call):
    if call["target"] == "classification_policy":
        CLASSIFICATION["policy"] = None if call["policy"] is None else _Policy.model_validate(call["policy"])
        return None
    if call["target"] == "enrich":
        policy = _Policy.model_validate(call["policy"])
        facts = _Facts.model_validate(call["facts"])
        media = MediaInfo()
        media.from_dict(call["media"])
        result = await _ENRICHMENT.async_enrich(policy, facts, media)
        return {"facts": result.model_dump(mode="json")}
    if call["target"] == "finalize":
        media = MediaInfo()
        media.from_dict(call["media"])
        result = await CLASSIFICATION["service"].async_finalize(media)
        return {"media": media_dict(result)}
    return await _orig_run_call(call)


_orig_run_scenario = run_scenario


async def run_scenario(scenario):
    CLASSIFICATION["policy"] = None
    CLASSIFICATION["warnings"].clear()
    out = await _orig_run_scenario(scenario)
    out["warnings"] = [item.split(" error=")[0] for item in CLASSIFICATION["warnings"]]
    return out


result = asyncio.run(main())
'''


def _chain_scenarios(rec: Any) -> list[dict[str, Any]]:
    tmdb, ok = rec.tmdb, rec.ok
    policy_call = {"target": "classification_policy", "policy": CHAIN_POLICY}
    douban_tv = {"type": TV, "title": "绝命毒师", "year": "2008", "douban_id": "3016187", "tmdb_id": 1396,
                 "imdb_id": "tt0903747", "media_source": DOUBAN, "media_id": "3016187"}
    douban_movie = {"type": MOVIE, "title": "搏击俱乐部", "douban_id": "1292000", "tmdb_id": 550,
                    "media_source": DOUBAN, "media_id": "1292000"}
    tv_detail = tmdb("/tv/1396", ok("tmdb", "tv_1396"))
    movie_detail = tmdb("/movie/550", ok("tmdb", "movie_550"))
    return [
        {"name": "recognize_movie_classified", "routes": rec.FIGHT_CLUB, "calls": [
            policy_call,
            {"target": "recognize_by_meta", "meta": {"title": rec.FIGHT_CLUB_TITLE}},
            {"target": "recognize_media", "meta": None, "media_source": TMDB, "media_id": "550", "mtype": MOVIE},
        ]},
        {"name": "recognize_without_policy_uses_legacy", "routes": [movie_detail], "calls": [
            {"target": "classification_policy", "policy": None},
            {"target": "recognize_media", "meta": None, "media_source": TMDB, "media_id": "550", "mtype": MOVIE},
        ]},
        {"name": "recognize_tv_classified", "routes": rec.BREAKING_BAD, "calls": [
            policy_call,
            {"target": "recognize_media", "meta": {"title": "Breaking.Bad.S01E02.720p.BluRay.x264-DEMAND"}},
            {"target": "recognize_by_path", "path": "/downloads/Breaking.Bad.S01E02.720p.BluRay.x264-DEMAND.mkv"},
        ]},
        {"name": "enrich_douban_tv_from_tmdb", "routes": [tv_detail], "calls": [
            policy_call,
            {"target": "enrich", "policy": CHAIN_POLICY, "media": douban_tv,
             "facts": facts(DOUBAN, "3016187", TV, title="绝命毒师", year=2008)},
            {"target": "enrich", "policy": CHAIN_POLICY, "media": douban_tv,
             "facts": facts(DOUBAN, "3016187", TV, title="绝命毒师", year=2008)},
            {"target": "finalize", "media": douban_tv},
        ]},
        {"name": "enrich_tmdb_not_found", "routes": [tmdb("/tv/1396", rec.TMDB_NOT_FOUND)], "calls": [
            {"target": "enrich", "policy": CHAIN_POLICY, "media": douban_tv,
             "facts": facts(DOUBAN, "3016187", TV, title="绝命毒师")},
        ]},
        {"name": "enrich_movie_from_tmdb", "routes": [movie_detail], "calls": [
            policy_call,
            {"target": "finalize", "media": douban_movie},
        ]},
    ]


def _run_chain(python_repo: str) -> Any:
    rec = _load_recognition_exporter()
    scenarios = _chain_scenarios(rec)
    code = rec.CHILD_CODE
    for old, new in (("    chain.classification_service = None\n",
                      "    chain.classification_service = CLASSIFICATION[\"service\"]\n"),
                     ("result = asyncio.run(main())\n", CHAIN_INJECTION)):
        assert code.count(old) == 1, old
        code = code.replace(old, new)
    tmp = tempfile.mkdtemp(prefix="mpclc-")
    payload = {"python_repo": python_repo, "tmp": tmp, "material": rec.MATERIAL, "scenarios": scenarios,
               "baseline": rec.BASELINE, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2,
               "fake_uid": rec.FAKE_UID, "load_ts": rec.LOAD_TS}
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run([sys.executable, "-I", "-B", "-X", "utf8", "-c", code],
                                 input=json.dumps(payload, ensure_ascii=False), env=env, cwd=tmp, capture_output=True, text=True,
                                 check=False)
        if process.returncode != 0:
            raise SystemExit(f"识别链子进程失败：\n{process.stderr[-6000:]}\n{process.stdout[-2000:]}")
        recorded = json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)
    cases = [{**item, **record} for item, record in zip(scenarios, recorded["scenarios"], strict=True)]
    used = sorted({resp["material"] for sc in scenarios for route in sc["routes"] for resp in route["responses"]
                   if "material" in resp})
    materials = {}
    for key in used:
        group, name = key.split("/", 1)
        materials[key] = rec.MATERIAL[group][name]
    return {"constants": recorded["constants"], "baseline_settings": rec.BASELINE, "fake_api_key": rec.FAKE_KEY,
            "fake_api_key2": rec.FAKE_KEY2, "fake_user_uid": rec.FAKE_UID, "load_ts": rec.LOAD_TS,
            "call_ts": rec.CALL_TS, "policy": CHAIN_POLICY, "materials": materials, "scenarios": cases}


# ---------------------------------------------------------------------------
# 接口（一次性 PostgreSQL）
# ---------------------------------------------------------------------------
def child_api(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    _bootstrap(payload["python_repo"])
    import asyncio  # noqa: PLC0415
    import datetime as dt  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory  # noqa: PLC0415
    from app.api import context as api_context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import classification as endpoint  # noqa: PLC0415
    from app.api.endpoints import media as media_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.classification import analysis as analysis_module  # noqa: PLC0415
    from app.application.classification.analysis import (  # noqa: PLC0415
        ClassificationAnalysisService,
        RecentHistoryClassificationSampleProvider,
    )
    from app.application.classification.configuration import ClassificationPolicyConfigurationService  # noqa: PLC0415
    from app.application.classification.execution import ClassificationExecutionService  # noqa: PLC0415
    from app.application.classification.reference import (  # noqa: PLC0415
        DirectoryClassificationReferenceValidator,
        validate_directory_classification_references,
    )
    from app.db.adapters.classification import SystemConfigClassificationPolicyStore  # noqa: PLC0415
    from app.db.models.downloadhistory import DownloadHistory  # noqa: PLC0415
    from app.db.models.transferhistory import TransferHistory  # noqa: PLC0415
    from app.db.session import get_session_factory  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.startup.composition import classification as composition  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(FIXED_NOW)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return fixed if tz is not None else fixed.replace(tzinfo=None)

    analysis_module.datetime = FixedDatetime  # type: ignore[attr-defined]
    session_factory = get_session_factory()

    def sql(statement: str, **params: Any) -> Any:
        with session_factory() as session:
            result = session.execute(text(statement), params)
            rows = result.fetchall() if result.returns_rows else None
            session.commit()
            return rows

    def system_config(key: str) -> Any:
        rows = sql("SELECT value FROM systemconfig WHERE key = :key", key=key)
        return rows[0][0] if rows else None

    class SyncExecutor:
        async def run(self, func: Any) -> Any:
            return func()

    class SystemConfigView:
        """启动组合根只用到 ``all``/``get``/``publish_many``；直接读写一次性库。"""

        def all(self) -> dict[str, Any]:
            return {row[0]: row[1] for row in sql("SELECT key, value FROM systemconfig")}

        def get(self, key: Any) -> Any:
            return system_config(getattr(key, "value", key))

        def publish_many(self, values: Any) -> None:
            del values

    recognized_calls: list[dict[str, Any]] = []

    class StubMediaChain:
        async def async_recognize_media(self, media_source: Any, media_id: str, mtype: Any) -> Any:
            key = f"{media_source.value}|{media_id}|{mtype.value}"
            recognized_calls.append({"media_source": media_source.value, "media_id": media_id,
                                     "mtype": mtype.value})
            data = API_RECOGNIZED.get(key)
            if data is None:
                return None
            media = MediaInfo()
            media.from_dict(json.loads(json.dumps(data)))
            return media

    endpoint.MediaChain = StubMediaChain  # type: ignore[attr-defined]

    class SyncRepository:
        def __init__(self, model: Any, **filters: Any) -> None:
            self.model = model
            self.filters = filters

        async def async_list_by_page(self, page: int = 1, count: int = 30, **kwargs: Any) -> Any:
            with session_factory() as session:
                rows = self.model.list_by_page(session, page=page, count=count, **kwargs)
                session.expunge_all()
                return rows

    state: dict[str, Any] = {}

    def host_runtime() -> Any:
        return state["host"]

    def classification_runtime() -> Any:
        return state["host"].classification

    def analysis_service() -> Any:
        host = state["host"]
        return ClassificationAnalysisService(
            host.classification.service, execution=host.classification_execution,
            sample_provider=RecentHistoryClassificationSampleProvider(
                download_history=SyncRepository(DownloadHistory),
                transfer_history=SyncRepository(TransferHistory),
                facts_resolver=lambda history, active, candidate: endpoint._resolve_history_facts(
                    host.classification_execution, history, active, candidate)))

    principals = {
        "admin": SimpleNamespace(id=1, name="admin", is_superuser=True),
        "user": SimpleNamespace(id=2, name="user", is_superuser=False),
    }

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return principals[request.headers["x-contract-user"]]

    principal.__annotations__ = {"request": Request}

    def superuser(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        user = principals[request.headers["x-contract-user"]]
        if not user.is_superuser:
            raise HTTPException(status_code=403, detail="用户权限不足")
        return user

    superuser.__annotations__ = {"request": Request}

    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/media/classification")
    app.include_router(media_endpoint.router, prefix="/api/v1/media")
    for dep in ("get_current_active_user_async", "get_current_active_user", "verify_token"):
        if hasattr(auth_deps, dep):
            app.dependency_overrides[getattr(auth_deps, dep)] = principal
    app.dependency_overrides[media_endpoint.verify_token] = principal
    app.dependency_overrides[media_endpoint.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_superuser_async] = superuser
    app.dependency_overrides[api_context.get_classification_runtime] = classification_runtime
    app.dependency_overrides[media_endpoint.get_classification_runtime] = classification_runtime
    app.dependency_overrides[api_context.get_host_runtime] = host_runtime
    app.dependency_overrides[endpoint._get_analysis_service] = analysis_service
    app.dependency_overrides[api_context.get_async_session] = lambda: None
    client = TestClient(app, raise_server_exceptions=False)

    def reset_database() -> None:
        sql("DELETE FROM systemconfig")
        sql("DELETE FROM downloadhistory")
        sql("DELETE FROM transferhistory")

    async def compose(setup: dict[str, Any], config_dir: Path) -> Any:
        settings = SimpleNamespace(CONFIG_PATH=str(config_dir))
        return await composition.compose_classification(
            executor=SyncExecutor(), settings=settings, system_config=SystemConfigView())

    def seed(setup: dict[str, Any], config_dir: Path) -> None:
        reset_database()
        if "raw_state" in setup:
            sql("INSERT INTO systemconfig (key, value) VALUES ('MediaClassificationPolicy', CAST(:v AS json))",
                v=json.dumps(setup["raw_state"], ensure_ascii=False))
        for row in setup.get("download_history", []):
            sql("INSERT INTO downloadhistory (id, path, title, type, year, media_source, media_id, date) "
                "VALUES (:id, '/downloads', :title, :type, :year, :media_source, :media_id, :date)", **row)
        for row in setup.get("transfer_history", []):
            sql("INSERT INTO transferhistory (id, src_storage, title, type, year, media_source, media_id, date, "
                "status) VALUES (:id, 'local', :title, :type, :year, :media_source, :media_id, :date, :status)",
                **row)
        if "legacy_yaml" in setup:
            (config_dir / "category.yaml").write_text(setup["legacy_yaml"], encoding="utf-8")

    original_clock_init = ClassificationPolicyConfigurationService.__init__

    def clock_init(self: Any, *args: Any, **kwargs: Any) -> None:
        kwargs["clock"] = lambda: fixed
        original_clock_init(self, *args, **kwargs)

    ClassificationPolicyConfigurationService.__init__ = clock_init  # type: ignore[method-assign]
    _ = (SystemConfigClassificationPolicyStore, validate_directory_classification_references,
         DirectoryClassificationReferenceValidator)

    scenarios = []
    for sc in API_SCENARIOS:
        tmp = Path(tempfile.mkdtemp(prefix="mpcla-"))
        try:
            setup = sc["setup"]
            seed(setup, tmp)
            if setup.get("initialize") == "policy":
                with session_factory() as session:
                    del session
                composed = asyncio.run(compose({}, tmp))
                asyncio.run(composed.runtime.publish_policy(
                    __import__("app.schemas.category", fromlist=["x"]).ClassificationPolicy.model_validate(
                        setup["policy"]), expected_revision=1))
                composed = asyncio.run(compose(setup, tmp))
            else:
                composed = asyncio.run(compose(setup, tmp))
            if "directories" in setup:
                # 目录配置在策略初始化之后写入：初始化发布同样复验目录引用。
                sql("INSERT INTO systemconfig (key, value) VALUES ('Directories', CAST(:v AS json))",
                    v=json.dumps(setup["directories"], ensure_ascii=False))
            state["host"] = SimpleNamespace(
                classification=composed.runtime,
                classification_execution=ClassificationExecutionService(composed.runtime),
            )
            recognized_calls.clear()
            exchanges = []
            for request in sc["requests"]:
                body = request.get("body")
                if isinstance(body, dict) and body.get("policy") == "__active__":
                    body = {**body, "policy": composed.runtime.active_policy().model_dump(mode="json")}
                    request = {**request, "body": body}
                kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
                if "raw" in request:
                    kwargs["content"] = request["raw"].encode()
                    kwargs["headers"]["content-type"] = "application/json"
                elif body is not None:
                    kwargs["content"] = json.dumps(body, ensure_ascii=False).encode()
                    kwargs["headers"]["content-type"] = "application/json"
                if "query" in request:
                    kwargs["params"] = request["query"]
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                out: dict[str, Any] = {"status": response.status_code}
                revision_header = response.headers.get("x-classification-current-revision")
                if revision_header is not None:
                    out["headers"] = {"x-classification-current-revision": revision_header}
                out["json"] = response.json()
                exchanges.append({"request": request, "response": out})
            scenarios.append({"name": sc["name"], "setup": setup, "exchanges": exchanges,
                              # 重新识别按并发上限 3 并行，按调用内容排序以保持输出稳定。
                              "recognized": sorted(recognized_calls, key=lambda item: json.dumps(item)),
                              "state_after": system_config("MediaClassificationPolicy")})
        finally:
            shutil.rmtree(tmp)
    return {"now": FIXED_NOW, "recognized_media": API_RECOGNIZED, "scenarios": scenarios}


CHILDREN = {"vocabulary": child_vocabulary, "domain": child_domain, "legacy": child_legacy,
            "execution": child_execution, "api": child_api}


def _pg_env(pg_url: str | None) -> dict[str, str]:
    if not pg_url:
        return {}
    parts = urlsplit(pg_url)
    return {"DB_POSTGRESQL_HOST": parts.hostname or "127.0.0.1", "DB_POSTGRESQL_PORT": str(parts.port or 5432),
            "DB_POSTGRESQL_USERNAME": parts.username or "postgres",
            "DB_POSTGRESQL_PASSWORD": parts.password or "", "DB_POSTGRESQL_DATABASE": CONTRACT_DB}


def _prepare_database(pg_url: str) -> None:
    """建一次性库并按基线结构建表（``contracts/schema/baseline.sql``）。"""
    import psycopg  # noqa: PLC0415

    with psycopg.connect(pg_url, autocommit=True) as conn:
        conn.execute(f'DROP DATABASE IF EXISTS "{CONTRACT_DB}"')
        conn.execute(f'CREATE DATABASE "{CONTRACT_DB}"')
    parts = urlsplit(pg_url)
    target = urlunsplit((parts.scheme, parts.netloc, "/" + CONTRACT_DB, parts.query, parts.fragment))
    baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
    with psycopg.connect(target, autocommit=True) as conn:
        conn.execute(baseline)


def _drop_database(pg_url: str) -> None:
    import psycopg  # noqa: PLC0415

    with psycopg.connect(pg_url, autocommit=True) as conn:
        conn.execute(f'DROP DATABASE IF EXISTS "{CONTRACT_DB}"')


def _run_child(mode: str, python_repo: str, extra_env: dict[str, str] | None = None) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpclx-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **(extra_env or {})}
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
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 连接串（api.json 需要）")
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
    vocabulary = _run_child("vocabulary", python_repo)
    domain = _run_child("domain", python_repo)
    legacy = _run_child("legacy", python_repo)
    execution = _run_child("execution", python_repo)
    chain = _run_chain(python_repo)
    _prepare_database(args.pg_url)
    try:
        api = _run_child("api", python_repo, _pg_env(args.pg_url))
    finally:
        _drop_database(args.pg_url)

    _write(output / "vocabulary.json", {"meta": _meta(python_repo, ("pydantic",), {
        "standard_fields": len(vocabulary["standard_fields"])}), **vocabulary})
    _write(output / "domain.json", {"meta": _meta(python_repo, ("pydantic",), {
        "schema": len(domain["schema"]), "validation": len(domain["validation"]),
        "evaluation": len(domain["evaluation"]), "facts": len(domain["facts"])}), **domain})
    _write(output / "legacy.json", {"meta": _meta(python_repo, ("pydantic", "ruamel.yaml"), {
        "migrations": len(legacy["migrations"]), "resolve": len(legacy["resolve"]),
        "extension_facts": len(legacy["extension_facts"]),
        "discard_removed_source_fallbacks": len(legacy["discard_removed_source_fallbacks"]),
        "projections": len(legacy["projections"])}), **legacy})
    _write(output / "execution.json", {"meta": _meta(python_repo, ("pydantic",), {
        "finalize": len(execution["finalize"]), "enrich": len(execution["enrich"])}), **execution})
    _write(output / "chain.json", {"meta": _meta(python_repo, ("pydantic", "httpx"), {
        "scenarios": len(chain["scenarios"]), "calls": sum(len(sc["calls"]) for sc in chain["scenarios"])}), **chain})
    requests = sum(len(sc["exchanges"]) for sc in api["scenarios"])
    _write(output / "api.json", {"meta": _meta(python_repo, ("fastapi", "starlette", "pydantic", "sqlalchemy"), {
        "scenarios": len(api["scenarios"]), "requests": requests}), **api})
    print(f"结构 {len(domain['schema'])} 例，校验 {len(domain['validation'])} 例，求值 {len(domain['evaluation'])} 例，"
          f"迁移 {len(legacy['migrations'])} 例，执行 {len(execution['finalize'])}+{len(execution['enrich'])} 例，"
          f"识别链 {len(chain['scenarios'])} 个场景，接口 {len(api['scenarios'])} 个场景（{requests} 个请求），"
          f"已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
