#!/usr/bin/env python3
"""
从 Python 版导出「切换前检查」的对照样例（工单 #109）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_precheck_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/precheck

输出 ``rules.json``：同一条识别词、过滤正则、命名与通知模板在 Python 版里能不能用、结果是什么。Rust 测试据此核对检查工具的
结论：Python 能用而 Rust 不能用的必须报出来，都能用但结果不同的必须提示人工看一眼。

- ``words``：真实的 ``WordsMatcher``（第三方 ``regex`` 模块；RUST_ACCEL 关闭时的实现）；
- ``filters``：真实的 ``app.modules.filter._regex_search``（标准库 ``re``）；
- ``naming``：真实的 ``TransHandler.get_naming_dict`` 与 jinja2；
- ``notices``：真实的 ``TemplateHelper.render``。

不需要数据库，不访问外网；名称与路径都是合成值。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_precheck_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


naming = _load("export_naming_contract")

# ---------------------------------------------------------------------------
# 样例
# ---------------------------------------------------------------------------
TITLES = [
    "[Group][片名][12][1080p]",
    "Show.Name.S01E02.2160p.WEB-DL.H265-GRP",
    "片名 第12集 a<b> [abc] x{2} ab&&cd a--b",
    "foo fooo foe name.HDR.end",
    "tab\there 　宽 空格 Ⅷ １２",
    "bcde ]x[ a]b abc] 3-1 a~b",
]

# 正则写法：识别词与过滤规则都用同一批。
PATTERNS = {
    "plain": "WEB-DL",
    "alternation": "1080p|2160p",
    "char_class": r"[abc]\]",
    "digits": r"S\d{2}E\d{2}",
    "word_boundary": r"\bHDR\b",
    "lookbehind": r"(?<=S01)E02",
    "lookbehind_neg": r"(?<!S01)E\d+",
    "lookahead": r"Show(?=\.Name)",
    "backreference": r"(.)\1",
    "named_group": r"(?P<name>\d+)集",
    "named_backreference": r"(?P<c>o)(?P=c)",
    "lazy": r"\[.*?\]",
    "possessive": r"fo++",
    "atomic": r"(?>fo+)e?",
    "comment": r"foo(?#注释)o",
    "scoped_flag": r"(?i:show)",
    "leading_flag": r"(?i)show",
    "inner_flag": r"Show(?i)\.name",
    "ascii_flag": r"(?a)\d+",
    "locale_flag": r"(?L)abc",
    "verbose_flag": r"(?x) show \. name",
    "class_bracket": r"[[【]片名",
    "class_bracket_closed": r"[[ab]c]",
    "class_escaped_bracket": r"[\[【]片名",
    "class_leading_close": r"[]a]b",
    "class_and": r"[a&&b]",
    "class_dash_dash": r"[a--b]",
    "class_tilde": r"[a~~b]",
    "class_posix": r"[[:alpha:]]+",
    "class_range_end_dash": r"[a-]+",
    "class_negated": r"[^\[\]]+",
    "class_shorthand_dash": r"[\w-]+",
    "class_empty_negated": r"[^]]b",
    "brace_literal": r"x{2}",
    "brace_text": r"x\{2\}",
    "brace_word": r"x{a}",
    "brace_open": r"x{",
    "brace_comma_max": r"fo{,2}",
    "brace_min": r"fo{2,}",
    "fuzzy": r"(?:foe){e<=1}",
    "end_z": r"GRP\Z",
    "end_small_z": r"GRP\z",
    "start_a": r"\A\[Group",
    "end_dollar": r"GRP$",
    "word_start": r"\mfoo",
    "word_end": r"foo\M",
    "angle_escape": r"a\<b\>",
    "horizontal_space": r"\hhere",
    "hex_escape": r"\x41|\x61b",
    "unicode_escape": r"\u7247\u540d",
    "long_unicode_escape": r"\U00007247",
    "octal_escape": r"\101|\141b",
    "null_escape": r"\0",
    "named_char": r"\N{LATIN SMALL LETTER A}b",
    "unicode_property": r"\p{Han}+",
    "unicode_property_is": r"\p{IsHan}+",
    "unicode_property_script": r"\p{Script=Han}+",
    "not_property": r"\P{Han}+",
    "chinese_range": r"[\u4e00-\u9fff]+",
    "chinese_range_literal": "[一-龥]+",
    "escaped_chinese": r"\片名",
    "escaped_fullwidth": r"\　宽",
    "escaped_punct": r"\-|\/|\:|\!|\#|\@|\%|\_",
    "escaped_space": r"foo\ fooo",
    "escaped_letter": r"\q",
    "escaped_letter_y": r"\y",
    "bell_escape": r"\a|\f|\v|\e",
    "keep_out": r"S01\KE02",
    "grapheme": r"\X",
    "any_newline": r"\R",
    "variable_lookbehind": r"(?<=fo+)e",
    "variable_lookbehind_alt": r"(?<=S01|Name\.)S?\w",
    "conditional": r"(\[)?片名(?(1)\]|x)",
    "recursion": r"\[(?:[^\[\]]|(?R))*\]",
    "subroutine": r"(\d)(?1)",
    "branch_reset": r"(?|(a)|(b))",
    "duplicate_names": r"(?P<x>a)|(?P<x>b)",
    "dotnet_named_group": r"(?<name>\d+)集",
    "unclosed_group": r"(abc",
    "unopened_group": r"abc)",
    "unclosed_class": r"[abc",
    "nothing_to_repeat": r"*abc",
    "multiple_repeat": r"a**",
    "double_star_glob": r"**WEB",
    "plus_plus": r"C++",
    "question_repeat": r"o{2}?",
    "repeat_of_repeat": r"(?:o{2}){2}",
    "empty_group": r"()a",
    "empty_alternative": r"abc|",
    "digit_shorthand_fullwidth": r"\d+",
    "word_shorthand": r"\w+",
    "space_shorthand": r"\s+",
    "not_space": r"\S+",
    "dot": r"a.b",
    "invalid_backreference": r"(a)\2",
    "forward_reference": r"(?:\2x|(a)(b))+",
    "literal_ampersand": r"ab&&cd",
    "literal_double_dash": r"a--b",
    "literal_tilde": r"a~b",
    "unescaped_close_bracket": r"a]b",
    "unescaped_close_brace": r"x\{2}",
    "range_reversed": r"[z-a]",
    "range_from_shorthand": r"[\d-x]+",
    "repeat_reversed": r"o{3,1}",
    "repeat_huge": r"(?:o{1000}){1000}",
    "unknown_property": r"\p{Nope}",
    "unicode_flag": r"(?u)名",
    "dotall_flag": r"(?s)a.b",
    "multiline_flag": r"(?m)^\[",
    "unknown_flag": r"(?Q)a",
    "unclosed_flag": r"(?i",
    "class_backspace": r"[\b]x",
    "class_open_bracket_first": r"[[]片",
    "class_open_bracket_escaped_close": r"[\[\]]+",
    "bad_hex_escape": r"\xZZ",
    "fuzzy_plain": r"(?:foe){e}",
    "fuzzy_counted": r"(?:foe){1<=s<=2}",
    "trailing_backslash": "abc\\",
}

# 识别词整行：替换文本、偏移与复合格式。
WORDS = {
    "block": "1080p",
    "comment_line": "# 1080p",
    "replace": "Show => 节目",
    "replace_empty": "Show => ",
    "replace_group": r"(片)(名) => \2\1",
    "replace_named_group": r"(?P<n>\d+)集 => \g<n>话",
    "replace_numbered_group": r"(\d+)集 => \g<1>话",
    "replace_missing_group": r"片名 => \1",
    "replace_missing_group_name": r"(片)名 => \g<x>",
    "replace_unknown_escape": r"片名 => \d",
    "replace_newline_escape": r"片名 => a\\b",
    "replace_dollar": "片名 => $1",
    "offset_between": "第 <> 集 >> EP+1",
    "offset_front_only": r"S\d+E <>  >> EP+1",
    "offset_back_only": " <> 集 >> EP-1",
    "offset_multiply": "第 <> 集 >> EP*2-1",
    "offset_implicit": "第 <> 集 >> 2EP",
    "offset_text": "第 <> 集 >> 加一",
    "offset_power": "第 <> 集 >> EP**2",
    "offset_lower": "第 <> 集 >> ep+1",
    "offset_bad_front": "(第 <> 集 >> EP+1",
    "offset_flag": "(?i)第 <> 集 >> EP+1",
    "combined": "片名 => 新名 && 第 <> 集 >> EP+1",
    "combined_disordered": "第 <> 集 >> EP+1 && 片名 => 新名",
    "combined_bad_pattern": "(片名 => 新名 && 第 <> 集 >> EP+1",
    "double_arrow": "片 => 新 => 旧",
}

# 命名模板：先用默认格式，再是常见自定义写法。
NAMING = {
    "movie_default": "<MOVIE_RENAME_FORMAT>",
    "tv_default": "<TV_RENAME_FORMAT>",
    "percent_operator": "S{{ '%02d' % season|int }}",
    "percent_operator_paren": "S{{ \"%02d\" % (season|int) }}E{{ episode }}",
    "percent_operator_tuple": "{{ '%s-%s' % (title, year) }}",
    "percent_operator_hidden": "{{ title }}{% if part %}{{ '%s' % part }}{% endif %}",
    "percent_modulo": "{{ title }}{{ (year|int) % 100 }}",
    "percent_in_text": "{{ title }} 100% {{ '%' }}",
    "format_filter": "S{{ '%02d' | format(season | int(0)) }}",
    "zfill": "{{ title }} S{{ (season | string).zfill(2) }}",
    "first_letter": "{{ title[:1] }}/{{ title }}",
    "slice_missing": "{{ title }}{{ part[:2] }}",
    "slice_guarded": "{{ title }}{% if part %}{{ part[:2] }}{% endif %}",
    "tilde": "{{ title ~ ' (' ~ year ~ ')' }}",
    "tilde_missing": "{{ title ~ part }}",
    "tilde_none": "{{ title ~ none }}",
    "tilde_true": "{{ title ~ (year == '2008') }}",
    "tilde_comparison": "{{ (season == '1') ~ title }}",
    "unknown_filter": "{{ title | pinyin }}",
    "unknown_filter_hidden": "{{ title }}{% if part %}{{ part | pinyin }}{% endif %}",
    "syntax_error": "{{ title }}{% if year %}({{ year }})",
    "unclosed": "{{ title ",
    "attribute_of_missing": "{{ title }}{{ part.name }}",
    "raw_object": "{{ title }} {{ __meta__.resource_pix }}",
    "raw_method": "{{ title }} {{ title.isdigit() }}",
    "regex_method": "{{ title }} {{ title.encode('utf-8') }}",
    "macro": "{% macro pad(v) %}{{ '%02d' | format(v|int) }}{% endmacro %}{{ title }} {{ pad(year) }}",
    "set_namespace": "{% set ns = namespace(x=1) %}{% set ns.x = 2 %}{{ title }}{{ ns.x }}",
    "loop_controls": "{% for c in title %}{% if loop.first %}{{ c }}{% break %}{% endif %}{% endfor %}",
    "loop_index": "{% for c in title %}{{ loop.index0 }}{{ c }}{% endfor %}",
    "filter_block": "{% filter upper %}{{ title }}{% endfilter %}",
    "test_defined": "{{ title }}{% if part is defined %}-{{ part }}{% endif %}",
    "wordcount": "{{ title | wordcount }}",
    "center": "{{ title | center(20) }}",
    "replace_filter": "{{ title | replace(':', '：') }}",
    "regex_replace": "{{ title | regex_replace('a', 'b') }}",
    "list_format": "{{ '{0:02d}'.format(season|int(0)) }}",
    "format_float_spec": "{{ '{:>5}'.format(title) }}",
    "power": "{{ title }}{{ 2 ** 3 }}",
    "include": "{% include 'x' %}",
}

NOTICES = {
    "default": "{'title': '{{ title_year }}', 'text': '类型：{{ type }}{% if category %}，类别：{{ category }}{% endif %}'}",
    "percent_operator": "{'title': '{{ title }}', 'text': 'S{{ \"%02d\" % 1 }}'}",
    "joined_strings": "{'title': '{{ title }}'\n  '{% if season_fmt %} {{ season_fmt }}{% endif %}'}",
    "raw_string": "{'title': r'{{ title }}\\d'}",
    "function_call": "{'title': str('{{ title }}')}",
    "not_a_dict": "['{{ title }}']",
    "plain_text": "{{ title }}",
    "json_text": '{"title": "{{ title }}", "text": null}',
    "json_true": '{"title": "{{ title }}", "disable_web_page_preview": true}',
    "syntax_error": "{'title': '{{ title '}",
    "unclosed_dict": "{'title': '{{ title }}'",
    "triple_quoted": "{'title': '''{{ title }}\n第二行'''}",
    "bytes_literal": "{'title': b'abc'}",
    "set_literal": "{'title'}",
    "string_plus": "{'title': '{{ title }}' + 'x'}",
}

MEDIA = {
    "movie": {
        "meta": {"title": "The.Legend.of.1900.1998.1080p.BluRay.x264-CHD.mkv"},
        "media": {"type": "电影", "title": "海上钢琴师", "en_title": "The Legend of 1900", "year": "1998",
                  "tmdb_id": 10376, "vote_average": 8.5},
    },
    "tv": {
        "meta": {"title": "Breaking.Bad.S01E02.2008.1080p.WEB-DL.H264-GRP.mkv"},
        "media": {"type": "电视剧", "title": "绝命毒师", "en_title": "Breaking Bad", "year": "2008", "tmdb_id": 1396,
                  "season": 1},
    },
}


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _word_case(name: str, word: str) -> dict[str, Any]:
    from app.domain.meta import words  # noqa: PLC0415

    rule = words._compile_single_word_rule(word)  # noqa: SLF001
    case: dict[str, Any] = {"name": name, "word": word}
    if rule is None:
        return {**case, "ignored": True}
    # 正则在编译时失败，偏移表达式与替换文本在执行时失败，都会让这条识别词不起作用。
    errored = rule.error_stage is not None
    results = []
    for title in TITLES:
        output, _, _, failed = words.WordsMatcher._apply_compiled_rules(title, None, (rule,))  # noqa: SLF001
        errored = errored or failed
        results.append(output)
    return {**case, "errored": errored, "results": results}


def _filter_case(name: str, pattern: str) -> dict[str, Any]:
    from app.modules.filter import _regex_search  # noqa: PLC0415

    case: dict[str, Any] = {"name": name, "pattern": pattern}
    try:
        return {**case, "errored": False, "results": [_regex_search(pattern, title) for title in TITLES]}
    except Exception:  # noqa: BLE001
        return {**case, "errored": True, "results": []}


def _naming_cases() -> list[dict[str, Any]]:
    from jinja2 import Template  # noqa: PLC0415

    from app.modules.filemanager.transhandler import TransHandler  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    naming._configure_policy()  # noqa: SLF001
    formats = naming._formats(settings)  # noqa: SLF001
    contexts = {
        kind: TransHandler.get_naming_dict(meta=naming._meta(spec["meta"]), mediainfo=naming._media(spec["media"]),  # noqa: SLF001
                                           file_ext=".mkv", episodes_info=None)
        for kind, spec in MEDIA.items()
    }
    cases = []
    for name, text in NAMING.items():
        template = naming._template(text, formats)  # noqa: SLF001
        results: dict[str, Any] = {}
        for kind, context in contexts.items():
            try:
                results[kind] = Template(template).render(context)
            except Exception as err:  # noqa: BLE001
                results[kind] = {"error": type(err).__name__}
        cases.append({"name": name, "template": template, "results": results})
    return cases


def _notice_cases() -> list[dict[str, Any]]:
    from app.application.messaging.message import TemplateHelper  # noqa: PLC0415

    cases = []
    for name, template in NOTICES.items():
        results: dict[str, Any] = {}
        for kind, spec in MEDIA.items():
            try:
                rendered = TemplateHelper().render(template, meta=naming._meta(spec["meta"]),  # noqa: SLF001
                                                   mediainfo=naming._media(spec["media"]))  # noqa: SLF001
                results[kind] = json.loads(json.dumps(rendered))
            except Exception as err:  # noqa: BLE001
                results[kind] = {"error": type(err).__name__}
        cases.append({"name": name, "template": template, "results": results})
    return cases


def child(payload: dict[str, Any]) -> dict[str, Any]:
    """在 Python 版运行时里算出全部样例。"""
    naming._bootstrap(payload["python_repo"], {"RUST_ACCEL": False})  # noqa: SLF001
    words = [_word_case(name, word) for name, word in WORDS.items()]
    words += [_word_case(f"pattern_{name}", pattern) for name, pattern in PATTERNS.items()]
    return {
        "titles": TITLES,
        "media": MEDIA,
        "words": words,
        "filters": [_filter_case(name, pattern) for name, pattern in PATTERNS.items()],
        "naming": _naming_cases(),
        "notices": _notice_cases(),
    }


def main() -> int:
    """入口。"""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child")
    args = parser.parse_args()
    if args.child:
        print(json.dumps(child(json.loads(sys.stdin.read())), ensure_ascii=False))
        return 0
    python_repo = str(Path(args.python_repo).resolve())
    naming.__file__ = str(Path(__file__).resolve())
    result = naming._run_child("rules", python_repo)  # noqa: SLF001
    counts = {name: len(result[name]) for name in ("words", "filters", "naming", "notices")}
    meta = naming._meta_info(python_repo, ("regex", "jinja2"), counts)  # noqa: SLF001
    meta["generator"] = GENERATOR
    naming._write(Path(args.output_dir) / "rules.json", {"meta": meta, **result})  # noqa: SLF001
    print("，".join(f"{name} {count}" for name, count in counts.items()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
