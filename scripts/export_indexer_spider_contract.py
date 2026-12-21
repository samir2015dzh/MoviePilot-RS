#!/usr/bin/env python3
"""
从 Python 版导出通用站点 HTML 解析契约（工单 #62）。

在隔离的 Python 环境中运行，只读 Python 仓，不连数据库、不发真实网络请求：

    /path/to/venv/bin/python scripts/export_indexer_spider_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/indexer_spider

输出：
- ``search.json``：``SiteSpider`` 搜索地址构造（关键词、批量、IMDb、分类参数、媒体类型路径、浏览与翻页）、
  本地分页偏移、按请求类型标注结果、能否搜索。
- ``parse.json``：``SiteSpider.parse`` 在合成站点配置与 HTML/RSS 样本上的结果。每条同时记录
  生产路径（Python 调用 ``moviepilot_rust`` 扩展，扩展编译不了配置时回退 PyQuery）与纯 Python
  回退路径的结果，``backend`` 标明生产路径实际走了哪个后端；Rust 版以生产结果为准。
- ``hdwing.json``：HDWinG 促销补全的纯函数部分（CSRF、Turnstile 门控、占位符、接口载荷净化与注入）
  以及 ``_describe_unusable_response``。

站点配置、域名与 Cookie 都是合成测试值，不含闭源资源包里的站点定义，也不含真实凭据。
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_indexer_spider_contract.py"


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
    dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())
    return {"sha": sha, "dirty": dirty}


WORKER = r'''
import json
import sys

python_repo = sys.argv[1]
cases_path = sys.argv[2]
sys.path.insert(0, python_repo)

import types

import moviepilot_rust

# 索引模块包的 __init__ 依赖未开源的站点资源包，这里只登记包路径，不执行包初始化。
_indexer_pkg = types.ModuleType("app.modules.indexer")
_indexer_pkg.__path__ = [python_repo + "/app/modules/indexer"]
sys.modules["app.modules.indexer"] = _indexer_pkg

from app.adapters.system import rust as rust_accel
from app.modules.indexer import spider as spider_module
from app.modules.indexer.spider import SiteSpider, _describe_unusable_response
from app.modules.indexer.spider import hdwing
from app.schemas.types import MediaType

cases = json.loads(open(cases_path, encoding="utf-8").read())

_MTYPES = {None: None, "movie": MediaType.MOVIE, "tv": MediaType.TV, "unknown": MediaType.UNKNOWN}
_native_calls = []


def _native(**kwargs):
    result = moviepilot_rust.parse_indexer_torrents_fast(
        kwargs["html_text"], kwargs["domain"], kwargs["list_config"],
        kwargs["fields"], kwargs["category"], kwargs["result_num"],
    )
    _native_calls.append(result is not None)
    return result


def _python(**_kwargs):
    _native_calls.append(False)
    return None


def _spider(case):
    request = case.get("request") or {}
    return SiteSpider(
        indexer=case["indexer"],
        keyword=request.get("keyword"),
        mtype=_MTYPES[request.get("mtype")],
        cat=request.get("cat"),
        page=request.get("page", 0),
    )


def _plain(value):
    if isinstance(value, MediaType):
        return value.value
    return value


def run_search(case):
    spider = _spider(case)
    out = {"can_search": spider._SiteSpider__can_search()}
    try:
        out["url"] = spider._SiteSpider__get_search_url()
        out["result_offset"] = spider._result_offset
        out["requested_result_media_type"] = _plain(spider.requested_result_media_type)
        out["result_num"] = spider.result_num
    except Exception as err:  # noqa: BLE001
        out["error"] = type(err).__name__
    return out


def run_parse(case, engine):
    spider_module.rust_accel.parse_indexer_torrents = _native if engine == "production" else _python
    _native_calls.clear()
    spider = _spider(case)
    if case.get("prepare_url", True) and spider.search is not None:
        try:
            spider._SiteSpider__get_search_url()
        except Exception:  # noqa: BLE001
            pass
    rows = spider.parse(case["html"])
    return {
        "torrents": [{key: _plain(value) for key, value in row.items()} for row in rows],
        "is_error": spider.is_error,
        "error_detail": spider.error_detail,
        "backend": "rust" if any(_native_calls) else "python",
    }


class _Response:
    def __init__(self, status_code, text):
        self.status_code = status_code
        self.text = text


class _PromotionSpider(hdwing.HDWingPromotionMixin):
    """只替换接口请求，其余沿用真实注入逻辑。"""

    def __init__(self, promotion):
        self.indexername = "HDWinG"
        self._promotion = promotion

    def _HDWingPromotionMixin__fetch_promotion_html(self, html_text):
        return self._promotion


search_out = [dict(case, expected=run_search(case)) for case in cases["search"]]
parse_out = []
for case in cases["parse"]:
    production = run_parse(case, "production")
    python = run_parse(case, "python")
    parse_out.append(dict(case, expected=production, python=python))

hd = cases["hdwing"]
hdwing_out = {
    "csrf_cases": [dict(html=item, expected=hdwing._extract_csrf(item)) for item in hd["csrf"]],
    "turnstile_cases": [dict(html=item, expected=hdwing._is_turnstile_gated(item)) for item in hd["turnstile"]],
    "placeholder_cases": [
        dict(html=item, expected=list(dict.fromkeys(m.group("id") for m in hdwing._PLACEHOLDER_PATTERN.finditer(item))))
        for item in hd["placeholders"]
    ],
    "fragment_cases": [
        dict(sp_state=item[0], timeout=item[1], expected=hdwing._format_promotion_fragment(item[0], item[1]))
        for item in hd["fragments"]
    ],
    "promotion_map_cases": [
        dict(payload=item, expected=hdwing._extract_promotion_map(item, "HDWinG")) for item in hd["payloads"]
    ],
    "inject_cases": [
        dict(html=item["html"], promotion=item["promotion"],
             expected=_PromotionSpider(item["promotion"]).inject_promotions(item["html"]))
        for item in hd["inject"]
    ],
    "unusable_response_cases": [
        dict(status_code=item["status_code"], text=item["text"],
             expected=_describe_unusable_response(
                 None if item["status_code"] is None else _Response(item["status_code"], item["text"])))
        for item in hd["unusable"]
    ],
}

json.dump({"search": search_out, "parse": parse_out, "hdwing": hdwing_out}, sys.stdout, ensure_ascii=False)
'''


# ---------------------------------------------------------------------------
# 合成样本
# ---------------------------------------------------------------------------

DOMAIN = "https://pt.example.org/"

NEXUS_DATE = {
    "text": "{% if fields['date_elapsed'] or fields['date_added'] %}"
    "{{ fields['date_elapsed'] if fields['date_elapsed'] else fields['date_added'] }}"
    "{% else %}now{% endif %}",
    "filters": [{"name": "dateparse", "args": "%Y-%m-%d %H:%M:%S"}],
}


def _nexus_fields(**overrides: Any) -> dict[str, Any]:
    """NexusPHP 通用模板的字段配置（与公开资源包的通用写法同形，站点名与域名为合成值）。"""
    fields: dict[str, Any] = {
        "title_default": {"selector": 'a[href*="details.php?id="]'},
        "title_optional": {"optional": True, "selector": 'a[title][href*="details.php?id="]', "attribute": "title"},
        "title": {
            "text": "{% if fields['title_optional'] %}{{ fields['title_optional'] }}"
            "{% else %}{{ fields['title_default'] }}{% endif %}"
        },
        "details": {"selector": 'a[href*="details.php?id="]', "attribute": "href"},
        "download": {"selector": 'a[href*="download.php?id="]', "attribute": "href"},
        "imdbid": {
            "selector": 'div.imdb_100 > a',
            "attribute": "href",
            "filters": [{"name": "re_search", "args": ["tt\\d+", 0]}],
        },
        "date_elapsed": {"selector": "td:nth-child(4) > span", "optional": True},
        "date_added": {"selector": "td:nth-child(4) > span", "attribute": "title", "optional": True},
        "date": NEXUS_DATE,
        "size": {"selector": "td:nth-child(5)"},
        "seeders": {"selector": "td:nth-child(6)"},
        "leechers": {"selector": "td:nth-child(7)"},
        "grabs": {"selector": "td:nth-child(8)"},
        "downloadvolumefactor": {
            "case": {
                "img.pro_free": 0,
                "img.pro_free2up": 0,
                "img.pro_50pct": 0.5,
                "img.pro_30pct": 0.3,
                "img.pro_50pctdown2up": 0.5,
                "*": 1,
            }
        },
        "uploadvolumefactor": {
            "case": {
                "img.pro_50pctdown2up": 2,
                "img.pro_free2up": 2,
                "img.pro_2up": 2,
                "*": 1,
            }
        },
        "free_deadline": {
            "default_value": "",
            "selector": 'img.pro_free,img.pro_free2up,img.pro_50pct,img.pro_30pct,img.pro_50pctdown2up',
            "attribute": "onmouseover",
            "filters": [{"name": "re_search", "args": ["\\d+-\\d+-\\d+ \\d+:\\d+:\\d+", 0]}],
        },
        "freedate": {"selector": "td.embedded > span[title]", "attribute": "title"},
        "description": {
            "selector": "table.torrentname > tr > td.embedded",
            "contents": -1,
        },
        "labels": {"selector": "table.torrentname > tr > td.embedded > span.tags"},
        "hr": {"selector": 'img.hitandrun'},
        "category": {
            "selector": 'a[href^="?cat="]',
            "attribute": "href",
            "filters": [{"name": "querystring", "args": "cat"}],
        },
    }
    fields.update(overrides)
    return fields


def _nexus_row(tid: int, title: str, *, promo: str = "", subtitle: str = "", tags: str = "", hr: bool = False,
               cat: int = 401, date_cell: str | None = None, size: str = "1.5 GB", seeders: str = "12",
               leechers: str = "3", grabs: str = "45", imdb: str = "", optional_title: str | None = None,
               freedate: str = "") -> str:
    title_attr = f' title="{optional_title}"' if optional_title is not None else ""
    date_html = date_cell if date_cell is not None else '<span title="2026-12-01 08:09:10">20天</span>'
    imdb_html = f'<div class="imdb_100"><a href="https://www.imdb.com/title/{imdb}/">IMDb</a></div>' if imdb else ""
    hr_html = '<img class="hitandrun" src="pic/hit_run.gif" alt="H&amp;R" />' if hr else ""
    freedate_html = f'<span title="{freedate}">剩余</span>' if freedate else ""
    return (
        '<tr>'
        f'<td class="rowfollow nowrap"><a href="?cat={cat}"><img class="c_movie" alt="分类" /></a></td>'
        '<td class="rowfollow" width="100%" align="left"><table class="torrentname" width="100%"><tr>'
        '<td class="embedded"><a href="javascript:void(0)"><img src="pic/cattrans.gif" /></a></td>'
        f'<td class="embedded"><a{title_attr} href="details.php?id={tid}&amp;hit=1"><b>{title}</b></a>'
        f'{promo}{hr_html}{freedate_html}{tags}<br />{subtitle}</td>'
        f'<td width="80" class="embedded" align="right"><a href="download.php?id={tid}">'
        '<img class="download" src="pic/trans.gif" alt="download" /></a>'
        f'{imdb_html}</td>'
        '</tr></table></td>'
        '<td class="rowfollow"><a href="comment.php?id=1">0</a></td>'
        f'<td class="rowfollow nowrap">{date_html}</td>'
        f'<td class="rowfollow">{size}</td>'
        f'<td class="rowfollow" align="center">{seeders}</td>'
        f'<td class="rowfollow">{leechers}</td>'
        f'<td class="rowfollow">{grabs}</td>'
        '<td class="rowfollow"><i>匿名</i></td>'
        '</tr>'
    )


def _nexus_page(rows: list[str], *, title: str = "种子 - 合成站点") -> str:
    header = '<tr><td class="colhead">类型</td><td class="colhead">标题</td></tr>'
    return (
        f'<html><head><title>{title}</title></head><body>'
        f'<table class="torrents" cellspacing="0" cellpadding="5" width="100%">{header}{"".join(rows)}</table>'
        '</body></html>'
    )


def _nexus_indexer(**overrides: Any) -> dict[str, Any]:
    indexer: dict[str, Any] = {
        "id": "synthetic_nexus",
        "name": "合成站点",
        "domain": DOMAIN,
        "encoding": "UTF-8",
        "public": False,
        "search": {
            "paths": [{"path": "torrents.php", "method": "get"}],
            "params": {"search": "{keyword}", "search_area": 4},
        },
        "category": {
            "movie": [{"id": 401, "cat": "Movies", "desc": "电影"}],
            "tv": [{"id": 402, "cat": "TV", "desc": "剧集"}, {"id": 403, "cat": "TV/Anime", "desc": "动漫"}],
        },
        "torrents": {
            "list": {"selector": 'table.torrents > tr:has("table.torrentname")'},
            "fields": _nexus_fields(),
        },
    }
    indexer.update(overrides)
    return indexer


PROMOS = {
    "free": '<img class="pro_free" src="pic/trans.gif" alt="Free" onmouseover="domTT_activate(this, event, \'content\', \'<b>免费</b>剩余：<span title=&quot;2026-12-25 10:00:00&quot;>3天</span>\')" />',
    "2xfree": '<img class="pro_free2up" src="pic/trans.gif" alt="2X Free" />',
    "50": '<img class="pro_50pct" src="pic/trans.gif" alt="50%" />',
    "30": '<img class="pro_30pct" src="pic/trans.gif" alt="30%" />',
    "2up": '<img class="pro_2up" src="pic/trans.gif" alt="2X" />',
    "2x50": '<img class="pro_50pctdown2up" src="pic/trans.gif" alt="2X 50%" />',
}


def _nexus_cases() -> list[dict[str, Any]]:
    rows = [
        _nexus_row(1001, "Movie.One.2026.1080p.BluRay.x264-GRP", promo=PROMOS["free"], subtitle="电影一 | 中字",
                   imdb="tt1234567", tags='<span class="tags tgf">官方</span><span class="tags tzz">中字</span>',
                   optional_title="Movie.One.2026.1080p.BluRay.x264-GRP 完整标题"),
        _nexus_row(1002, "Show.S01.2160p.WEB-DL.H265-GRP", promo=PROMOS["2xfree"], subtitle="剧集一 第一季",
                   cat=402, hr=True, size="23.45 GB", seeders="1,234", leechers="56", grabs="7,890"),
        _nexus_row(1003, "Movie.Two.2025.720p", promo=PROMOS["50"], subtitle="", size="700 MB",
                   date_cell='<span title="2026-11-30 23:59:59">1天</span>'),
        _nexus_row(1004, "Anime.Three.2026", promo=PROMOS["30"], cat=403, size="1,024.5 MiB",
                   freedate="2026-12-31 00:00:00"),
        _nexus_row(1005, "Movie.Four.2026", promo=PROMOS["2up"], cat=999, size="2 TB", seeders="0", leechers="0"),
        _nexus_row(1006, "Movie.Five.2026", promo=PROMOS["2x50"], size="512 KB",
                   date_cell='2026-12-02<br />13:14:15'),
        _nexus_row(1007, "Movie.Six.2026", size="", seeders="", leechers="", grabs="",
                   date_cell='<span>3小时</span>'),
    ]
    page = _nexus_page(rows)
    cases = [
        {"name": "nexus_full_page", "indexer": _nexus_indexer(), "request": {"keyword": "Movie"}, "html": page},
        {"name": "nexus_full_page_browse", "indexer": _nexus_indexer(), "request": {}, "html": page},
        {"name": "nexus_requested_media_type", "indexer": _nexus_indexer(
            search={"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}"},
                    "result_media_type": "requested"}),
         "request": {"keyword": "Movie", "mtype": "movie"}, "html": page},
        {"name": "nexus_site_media_type_tv", "indexer": _nexus_indexer(media_type="tv"),
         "request": {"keyword": "Show"}, "html": page},
        {"name": "nexus_result_num_limit", "indexer": _nexus_indexer(result_num=3),
         "request": {"keyword": "Movie"}, "html": page},
        {"name": "nexus_no_category_config", "indexer": _nexus_indexer(category=None),
         "request": {"keyword": "Movie"}, "html": page},
        {"name": "nexus_empty_table", "indexer": _nexus_indexer(), "request": {"keyword": "None"},
         "html": _nexus_page([])},
        {"name": "nexus_login_page_title", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><head><title>合成站点 :: 登录</title></head><body><form>用户名</form></body></html>"},
        {"name": "nexus_login_page_exact_title", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><head><title>登录</title></head><body></body></html>"},
        {"name": "nexus_login_marker_cookies", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><body><p>注意：你需要启用cookies才能登录或切换语言。</p></body></html>"},
        {"name": "nexus_permission_marker", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><body><div>该页面必须在登录后才能访问</div></body></html>"},
        {"name": "nexus_not_logged_in_marker", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><body><div>您尚未登录 未登录</div></body></html>"},
        {"name": "nexus_login_register_marker", "indexer": _nexus_indexer(), "request": {"keyword": "x"},
         "html": "<html><body><div>欢迎 登录 / 注册</div></body></html>"},
        {"name": "empty_html", "indexer": _nexus_indexer(), "request": {"keyword": "x"}, "html": ""},
        {"name": "nexus_xml_declaration_prefix", "indexer": _nexus_indexer(), "request": {"keyword": "Movie"},
         "html": "\ufeff  <?xml version='1.0' encoding='GBK'?>" + _nexus_page(rows[:2])},
    ]
    return cases


def _jquery_cases() -> list[dict[str, Any]]:
    """扩展编译不了的 jQuery 伪类（生产走 PyQuery 回退）。"""
    html = (
        '<html><body><table class="list">'
        '<tr class="head"><th>t</th></tr>'
        '<tr class="row"><td><a class="t" href="/d/1">First Title</a><a class="t" href="/d/1b">Alt</a></td>'
        '<td>1.0 GB</td><td>5</td><td>6</td><td><b>Free</b> <i>2X</i></td>'
        '<td><span>2026-12-03 01:02:03</span></td><td><a href="/dl/1">dl</a><a href="/dl/1m">magnet</a></td></tr>'
        '<tr class="row"><td><a class="t" href="/d/2">Second Title</a></td>'
        '<td>2.0 GB</td><td>7</td><td>8</td><td><b>Normal</b></td>'
        '<td><span>2026-12-04 01:02:03</span></td><td><a href="/dl/2">dl</a></td></tr>'
        '<tr class="row"><td><a class="t" href="/d/3">Third Title</a></td>'
        '<td>3.0 GB</td><td>9</td><td>10</td><td><b>50%</b></td>'
        '<td><span>2026-12-05 01:02:03</span></td><td><a href="/dl/3">dl</a></td></tr>'
        '</table></body></html>'
    )

    def indexer(list_selector: str, fields: dict[str, Any]) -> dict[str, Any]:
        return {
            "id": "synthetic_jq",
            "name": "jQuery 伪类",
            "domain": "https://jq.example.net",
            "search": {"paths": [{"path": "search?q={keyword}"}]},
            "torrents": {"list": {"selector": list_selector}, "fields": fields},
        }

    base_fields = {
        "title": {"selector": "td:eq(0) a.t"},
        "details": {"selector": "td:eq(0) > a", "attribute": "href"},
        "download": {"selector": "td:last a:first", "attribute": "href"},
        "size": {"selector": "td:eq(1)"},
        "seeders": {"selector": "td:eq(2)"},
        "leechers": {"selector": "td:eq(3)"},
        "date_added": {"selector": "td:eq(5) > span"},
        "downloadvolumefactor": {"case": {'b:contains("Free")': 0, 'b:contains("50%")': 0.5, "*": 1}},
        "uploadvolumefactor": {"case": {'i:contains("2X")': 2, "*": 1}},
    }
    return [
        {"name": "jquery_eq_first_last_contains", "indexer": indexer("table.list tr.row", base_fields),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_list_gt", "indexer": indexer("table.list tr:gt(0)", base_fields),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_list_lt", "indexer": indexer("table.list tr.row:lt(2)", base_fields),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_list_even_odd", "indexer": indexer("table.list tr.row:odd", {
            "title": {"selector": "a.t:first"}, "size": {"selector": "td:eq(1)"}}),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_list_eq", "indexer": indexer("table.list tr.row:eq(1)", {
            "title": {"selector": "a.t:last"}, "size": {"selector": "td:nth-child(2)"}}),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_remove_eq", "indexer": indexer("table.list tr.row", {
            "title": {"selector": "td:first", "remove": "a:eq(1)"}}),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_nexus_rows", "indexer": _nexus_indexer(torrents={
            "list": {"selector": "table.torrents > tr:gt(0)"},
            "fields": {
                "title": {"selector": "a[href*='details.php']:first"},
                "description": {"selector": "td.embedded:eq(1)", "contents": -1},
                "details": {"selector": "a[href*='details.php']", "attribute": "href"},
                "download": {"selector": "td.embedded:last a", "attribute": "href"},
                "size": {"selector": "td.rowfollow:eq(4)"},
                "seeders": {"selector": "td.rowfollow:eq(5)"},
                "leechers": {"selector": "td.rowfollow:eq(6)"},
                "grabs": {"selector": "td.rowfollow:eq(7)"},
                "date_added": {"selector": "td.rowfollow:eq(3) > span", "attribute": "title"},
                "downloadvolumefactor": {"case": {"img.pro_free:first": 0, "img[class^='pro_50']": 0.5,
                                                  "img.pro_30pct": 0.3, "*": 1}},
                "uploadvolumefactor": {"case": {"img.pro_free2up, img.pro_2up:eq(0)": 2, "*": 1}},
                "labels": {"selector": "span.tags:not(.tzz)"},
                "hr": {"selector": "img.hitandrun:first"},
                "category": {"selector": "td:first a", "attribute": "href",
                             "filters": [{"name": "querystring", "args": "cat"}]},
            }}), "request": {"keyword": "Movie"}, "html": _nexus_page([
                _nexus_row(2001, "Movie.A", promo=PROMOS["free"], subtitle="副标题 A", hr=True,
                           tags='<span class="tags tgf">官方</span><span class="tags tzz">中字</span>'),
                _nexus_row(2002, "Show.B", promo=PROMOS["50"], subtitle="副标题 B", cat=402),
                _nexus_row(2003, "Show.C", promo=PROMOS["2up"], cat=403, size="3.5 TB"),
                _nexus_row(2004, "Movie.D", promo=PROMOS["30"], subtitle="第一行<br/>第二行"),
            ])},
        {"name": "jquery_contents_and_remove", "indexer": indexer("table.list tr.row:first", {
            "title": {"selector": "td:eq(0)", "remove": "a:last"},
            "description": {"selector": "td:lt(2)", "index": 1},
            "imdbid": {"selector": "td:eq(4)", "contents": 0}}),
         "request": {"keyword": "t"}, "html": html},
        {"name": "jquery_has_unquoted_with_eq", "indexer": indexer("table.list tr:has(a.t)", {
            "title": {"selector": "td:eq(0) > a:eq(0)"}, "grabs": {"selector": "td:eq(3)"}}),
         "request": {"keyword": "t"}, "html": html},
    ]


def _field_feature_cases() -> list[dict[str, Any]]:
    """过滤器、索引、属性、移除、默认值与模板。"""
    html = (
        '<html><body><div class="list">'
        '<div class="item" data-id="11">'
        '<h3><a href="//cdn.feat.example/t/11?x=1">  Feature-Title-One  </a><em>NEW</em></h3>'
        '<p class="sub">第一行<br/>第二行<br/>第三行</p>'
        '<span class="size">1,536 MB</span><span class="peers">12 / 34</span>'
        '<span class="date">2026/12/06 07:08</span><span class="free">Free until 2026-12-24 12:00:00</span>'
        '<a class="dl" href="feat.example/download/11">下载</a>'
        '<a class="mag" href="magnet:?xt=urn:btih:abcdef">磁力</a>'
        '<span class="label">中字</span><span class="label"></span><span class="label">国语</span>'
        '<span class="cat" data-cat="movie">电影</span>'
        '</div>'
        '<div class="item" data-id="12">'
        '<h3><a href="/t/12">Feature Title Two</a></h3>'
        '<span class="size">0.5 TiB</span><span class="peers">n/a</span>'
        '<span class="date">06-12-2026 09:10:11</span>'
        '<a class="dl" href="https://feat.example/download/12">下载</a>'
        '</div>'
        '</div></body></html>'
    )
    fields = {
        "title": {"selector": "h3 > a", "filters": [
            {"name": "strip"}, {"name": "replace", "args": ["-", " "]}]},
        "description": {"selector": "p.sub", "contents": 1},
        "details": {"selector": "h3 > a", "attribute": "href"},
        "download": {"selector": "a.dl", "attribute": "href"},
        "size": {"selector": "span.size"},
        "seeders": {"selector": "span.peers", "filters": [{"name": "split", "args": ["/", 0]}, {"name": "strip"}]},
        "leechers": {"selector": "span.peers", "filters": [{"name": "split", "args": ["/", -1]}]},
        "grabs": {"selector": "span.grabs", "default_value": "0"},
        "date_added": {"selector": "span.date", "filters": [{"name": "dateparse", "args": "%Y/%m/%d %H:%M"}]},
        "freedate": {"selector": "span.free", "filters": [
            {"name": "re_search", "args": ["(\\d{4}-\\d{2}-\\d{2}) (\\d{2}:\\d{2}:\\d{2})", 1]}]},
        "imdbid": {"selector": "h3 > a", "attribute": "href", "filters": [{"name": "querystring", "args": "x"},
                                                                          {"name": "appendleft", "args": "tt000000"}]},
        "labels": {"selector": "span.label"},
        "hr": {"selector": "span.hr"},
        "category": {"selector": "span.cat", "attribute": "data-cat"},
    }
    indexer = {
        "id": "synthetic_feat",
        "name": "字段特性",
        "domain": "https://feat.example",
        "search": {"paths": [{"path": "list?kw={keyword}&p={page}"}]},
        "category": {"movie": [{"id": "movie"}], "tv": [{"id": "tv"}]},
        "torrents": {"list": {"selector": "div.list > div.item"}, "fields": fields},
    }
    remove_fields = {
        "title": {"selector": "h3", "remove": "em"},
        "description": {"selector": "p.sub", "remove": "br"},
        "details": {"selector": "h3 > a", "attribute": "href", "filters": [{"name": "lstrip", "args": ["/"]}]},
        "download": {"selector": "a.mag", "attribute": "href", "default_value": "magnet:?xt=urn:btih:default"},
        "grabs": {"selector": "span.peers", "index": 0},
        "size": {"selector": "span", "index": -6},
        "date": {"selector": "span.date", "filters": [{"name": "dateparse", "args": "%d-%m-%Y %H:%M:%S"}]},
    }
    template_fields = {
        "tags": {"selector": "span.label", "index": 1},
        "subject": {"selector": "p.sub"},
        "title_default": {"selector": "h3 > a"},
        "title": {"text": "{{ fields['title_default'] | trim }} [{{ fields.tags }}]"},
        "description": {"text": "{% if fields['subject'] %}{{ fields['subject'] }}{% else %}无副标题{% endif %}"},
        "download": {"selector": "a.dl", "attribute": "href",
                     "filters": [{"name": "re_search", "args": ["download/(\\d+)", 1]},
                                 {"name": "appendleft", "args": "dl.php?id="}]},
    }
    return [
        {"name": "fields_filters_and_links", "indexer": indexer, "request": {"keyword": "f", "page": 2}, "html": html},
        {"name": "fields_remove_index_default", "indexer": dict(indexer, torrents={
            "list": {"selector": "div.list > div.item"}, "fields": remove_fields}),
         "request": {"keyword": "f"}, "html": html},
        {"name": "fields_templates", "indexer": dict(indexer, torrents={
            "list": {"selector": "div.list > div.item"}, "fields": template_fields}),
         "request": {"keyword": "f"}, "html": html},
        {"name": "fields_selectors_key", "indexer": dict(indexer, torrents={
            "list": {"selectors": "div.item"}, "fields": {"title": {"selector": "h3 > a"},
                                                          "description": {"selectors": "span.size"}}}),
         "request": {"keyword": "f"}, "html": html},
        {"name": "numeric_factor_fields", "indexer": dict(indexer, torrents={
            "list": {"selector": "div.list > div.item"},
            "fields": {"title": {"selector": "h3 > a"},
                       "downloadvolumefactor": {"selector": "span.size"},
                       "uploadvolumefactor": {"selector": "span.peers"}}}),
         "request": {"keyword": "f"}, "html": html},
    ]


def _upstream_cases() -> list[dict[str, Any]]:
    """上游 moviepilot-rust tests/indexer 的通用解析样例（套上合成站点配置）。"""
    def indexer(list_selector: str, fields: dict[str, Any], category: Any = None,
                domain: str = "https://example.com/") -> dict[str, Any]:
        return {"id": "upstream", "name": "上游样例", "domain": domain,
                "search": {"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}"}},
                "category": category, "torrents": {"list": {"selector": list_selector}, "fields": fields}}

    full_html = """
        <table class="torrents">
          <tr>
            <td><a href="?cat=402">TV</a></td>
            <td>
              <table class="torrentname">
                <tr>
                  <td class="embedded">
                    <a href="details.php?id=100" title="Optional.Title">Default.Title</a>
                    <a href="download.php?id=100">DL</a>
                    <a href="https://www.imdb.com/title/tt1234567/">IMDb</a>
                    <font class="subtitle">Main description <span>remove</span><a>link</a></font>
                    <span class="label">FREE</span>
                    <img class="hitandrun" />
                  </td>
                </tr>
              </table>
            </td>
            <td></td>
            <td><span title="2025-05-01 12:13:14">1 hour ago</span></td>
            <td>1.5 GB</td>
            <td>1,234</td>
            <td>5/7</td>
            <td>9</td>
          </tr>
        </table>
    """
    full_fields = {
        "title_default": {"selector": 'a[href*="details.php?id="]'},
        "title_optional": {"selector": 'a[title][href*="details.php?id="]', "attribute": "title"},
        "title": {"text": "{% if fields['title_optional'] %}{{ fields['title_optional'] }}{% else %}"
                          "{{ fields['title_default'] }}{% endif %}"},
        "details": {"selector": 'a[href*="details.php?id="]', "attribute": "href"},
        "download": {"selector": 'a[href*="download.php?id="]', "attribute": "href"},
        "imdbid": {"selector": 'a[href*="imdb.com/title/tt"]', "attribute": "href",
                   "filters": [{"name": "re_search", "args": ["tt\\d+", 0]}]},
        "date_elapsed": {"selector": "td:nth-child(4) > span"},
        "date_added": {"selector": "td:nth-child(4) > span", "attribute": "title"},
        "date": {"text": "{% if fields['date_elapsed'] or fields['date_added'] %}"
                         "{{ fields['date_added'] if fields['date_added'] else fields['date_elapsed'] }}"
                         "{% else %}now{% endif %}",
                 "filters": [{"name": "dateparse", "args": "%Y-%m-%d %H:%M:%S"}]},
        "size": {"selector": "td:nth-child(5)"},
        "seeders": {"selector": "td:nth-child(6)"},
        "leechers": {"selector": "td:nth-child(7)"},
        "grabs": {"selector": "td:nth-child(8)"},
        "downloadvolumefactor": {"case": {"img.free": 0, "*": 1}},
        "uploadvolumefactor": {"case": {"*": 1}},
        "description": {"selector": "font.subtitle", "remove": "span,a"},
        "labels": {"selector": "span.label"},
        "hr": {"selector": "img.hitandrun"},
        "category": {"selector": 'a[href*="?cat="]', "attribute": "href",
                     "filters": [{"name": "querystring", "args": "cat"}]},
    }
    arithmetic_html = '<table class="torrents"><tr><td><a href="details.php?id=200">Default.Title</a></td></tr></table>'
    occurrence_html = """
        <table class="torrents"><tr><td></td>
        <td><table class="torrentname"><tr><td><a href="details.php?id=1">Movie.Title</a></td></tr></table></td>
        <td></td><td class="rowfollow nowrap">2025-05-01<br/>12:13:14</td></tr></table>
    """
    relative_html = '<table class="torrents"><tr><td><a>Movie.Title</a><span class="elapsed">1小时</span></td></tr></table>'
    invalid_html = ('<table class="torrents"><tr><td><a>Movie.Title</a></td><td></td><td></td><td>0</td></tr>'
                    '</table>')
    prefer_html = ('<table class="torrents"><tr><td><span title="2025-06-02 03:04:05">1 hour ago</span>'
                   '</td></tr></table>')
    return [
        {"name": "upstream_full_row", "indexer": indexer('table.torrents > tr:has("table.torrentname")', full_fields,
                                                        {"movie": [{"id": "401"}], "tv": [{"id": "402"}]}),
         "request": {"keyword": "x"}, "html": full_html},
        {"name": "upstream_template_arithmetic", "indexer": indexer("table.torrents > tr", {
            "title_default": {"selector": 'a[href*="details.php?id="]'},
            "missing_days": {"default_value": "2", "selector": "span.missing"},
            "title": {"text": "{{ fields['title_default'] }} {{ (fields['missing_days']|int)*86400 }}"}}),
         "request": {"keyword": "x"}, "html": arithmetic_html},
        {"name": "upstream_occurrence_time_cell", "indexer": indexer('table.torrents > tr:has("table.torrentname")', {
            "title": {"selector": 'a[href*="details.php?id="]'},
            "date_elapsed": {"selector": "td:nth-child(4) > span", "optional": True},
            "date_added": {"selector": "td:nth-child(4) > span", "attribute": "title", "optional": True},
            "date": NEXUS_DATE}), "request": {"keyword": "x"}, "html": occurrence_html},
        {"name": "upstream_relative_not_pubdate", "indexer": indexer("table.torrents > tr", {
            "title": {"selector": "a"}, "date_elapsed": {"selector": "span.elapsed"}, "date": NEXUS_DATE}),
         "request": {"keyword": "x"}, "html": relative_html},
        {"name": "upstream_invalid_not_pubdate", "indexer": indexer("table.torrents > tr", {
            "title": {"selector": "a"},
            "date_added": {"selector": "td:nth-child(4) > span", "attribute": "title"},
            "date_elapsed": {"selector": "td:nth-child(4) > span"}, "date": NEXUS_DATE}),
         "request": {"keyword": "x"}, "html": invalid_html},
        {"name": "upstream_prefer_date_added", "indexer": indexer("table.torrents > tr", {
            "date_elapsed": {"selector": "span"}, "date_added": {"selector": "span", "attribute": "title"},
            "date": NEXUS_DATE}), "request": {"keyword": "x"}, "html": prefer_html},
    ]


def _mikan_indexer(**overrides: Any) -> dict[str, Any]:
    indexer: dict[str, Any] = {
        "id": "mikanani",
        "name": "MiKan",
        "domain": "https://mikan.example/",
        "search": {"paths": [{"path": "Home/Search?searchstr={keyword}"}]},
        "torrents": {
            "list": {"selector": "div.episode-table > table > tbody > tr.js-search-results-row"},
            "fields": {
                "title": {"selector": "td:nth-child(2) > a.magnet-link-wrap"},
                "download": {"selector": "td:nth-child(2) > a.js-magnet", "attribute": "data-clipboard-text"},
                "size": {"selector": "td:nth-child(3)"},
            },
        },
    }
    indexer.update(overrides)
    return indexer


def _mikan_page(count: int) -> str:
    rows = "".join(
        f'<tr class="js-search-results-row"><td>{i}</td><td>'
        f'<a class="magnet-link-wrap">番剧 {i:03d}</a>'
        f'<a class="js-magnet" data-clipboard-text="magnet:?xt=urn:btih:{i:040x}"></a>'
        '</td><td>1 GB</td></tr>'
        for i in range(count)
    )
    return f'<html><title>搜索结果</title><div class="episode-table"><table><tbody>{rows}</tbody></table></div></html>'


def _pagination_cases() -> list[dict[str, Any]]:
    page = _mikan_page(250)
    cases = []
    for number in (0, 1, 2, 3):
        cases.append({"name": f"unpaged_window_page_{number}", "indexer": _mikan_indexer(),
                      "request": {"keyword": "魔女 & SP", "page": number}, "html": page})
    cases.append({"name": "unpaged_window_result_num_50", "indexer": _mikan_indexer(result_num=50),
                  "request": {"keyword": "魔女", "page": 2}, "html": page})
    cases.append({"name": "server_paged_placeholder", "indexer": _mikan_indexer(
        search={"paths": [{"path": "search?q={keyword}&page={page}"}]}),
        "request": {"keyword": "魔女", "page": 2}, "html": page})
    cases.append({"name": "server_paged_params", "indexer": _mikan_indexer(
        search={"paths": [{"path": "search"}], "params": {"q": "{keyword}"}}),
        "request": {"keyword": "魔女", "page": 2}, "html": page})
    cases.append({"name": "browse_server_page", "indexer": _mikan_indexer(
        browse={"path": "Home/Classic/{page}", "start": 1}),
        "request": {"page": 2}, "html": page})
    return cases


RSS_BODY = """<rss version="2.0"><channel><title>索引</title>
<item><title>示例番剧 01 &amp; SP [1080p]</title>
<pubDate>Sat, 03 Oct 2026 10:20:30 +0800</pubDate>
<link>https://example.com/details/1</link>
<description><![CDATA[<p>详情介绍</p>]]></description>
<torrent xmlns="https://example.com/torrent"><pubDate>2026-10-03T10:20:30+08:00</pubDate></torrent>
<enclosure url="https://example.com/one.torrent" length="123456789" type="application/x-bittorrent" />
</item><item><title>示例番剧 02 [1080p]</title>
<torrent xmlns="https://example.com/torrent"><pubDate>2026-10-03T11:20:30+08:00</pubDate></torrent>
<enclosure url="https://example.com/two.torrent" length="987654321" type="application/x-bittorrent" />
</item></channel></rss>"""


def _rss_cases() -> list[dict[str, Any]]:
    indexer = {
        "id": "rss-example",
        "name": "RSS 示例",
        "domain": "https://example.com/",
        "search": {"paths": [{"path": "rss.xml"}], "params": {"q": "{keyword}"}},
        "torrents": {
            "list": {"selector": "item"},
            "fields": {
                "title": {"selector": "title"},
                "download": {"selector": "enclosure", "attribute": "url"},
                "size": {"selector": "enclosure", "attribute": "length"},
                "date_added": {
                    "selector": "torrent pubdate",
                    "filters": [
                        {"name": "re_search", "args": [r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}", 0]},
                        {"name": "replace", "args": ["T", " "]},
                    ],
                },
                "description": {"selector": "description"},
            },
        },
    }
    return [
        {"name": "rss_plain", "indexer": indexer, "request": {}, "html": RSS_BODY},
        {"name": "rss_xml_declaration", "indexer": indexer, "request": {},
         "html": '<?xml version="1.0" encoding="UTF-8"?>' + RSS_BODY},
        {"name": "rss_bom_declaration", "indexer": indexer, "request": {},
         "html": "\ufeff  <?xml version='1.0' encoding='GBK'?>" + RSS_BODY},
        {"name": "rss_empty_channel", "indexer": indexer, "request": {},
         "html": '<?xml version="1.0" encoding="UTF-8"?><rss><channel /></rss>'},
    ]


def _parse_cases() -> list[dict[str, Any]]:
    return (_nexus_cases() + _upstream_cases() + _field_feature_cases() + _jquery_cases()
            + _pagination_cases() + _rss_cases())


def _search_base(**kwargs: Any) -> dict[str, Any]:
    indexer: dict[str, Any] = {
        "id": "test",
        "name": "测试站点",
        "domain": "https://example.com/",
        "search": {"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}"}},
        "torrents": {"list": {}, "fields": {}},
    }
    indexer.update(kwargs)
    return indexer


def _search_cases() -> list[dict[str, Any]]:
    ttg = dict(
        id="ttg", domain="https://totheglory.im/",
        search={"paths": [{"path": "browse.php?c=M"}], "params": {"search_field": "{keyword}", "c": "M"},
                "imdbid_format": "imdb{imdbid_num}"},
        category={"field": "search_field", "delimiter": " 分类:",
                  "movie": [{"id": "电影DVDRip", "cat": "Movies/SD"}, {"id": "电影720p", "cat": "Movies/HD"}],
                  "tv": [{"id": "欧美剧720p", "cat": "TV/HD"}]},
    )
    eastgame = dict(id="eastgame", domain="https://pt.eastgame.org/",
                    search={"paths": [{"path": "torrents.php"}], "params": {"search_area": 4, "search": "{keyword}"}})
    nexus_cat = dict(category={"movie": [{"id": 401}, {"id": 404}], "tv": [{"id": 402}, {"id": 403}]})
    ipt = dict(domain="https://iptorrents.com/",
               search={"paths": [{"path": "t?q={keyword}", "type": "all"},
                                 {"path": "t?72&q={keyword}", "type": "movie"},
                                 {"path": "t?73&q={keyword}", "type": "tv"}]},
               category={"movie": [{"id": 72, "cat": "Movies"}], "tv": [{"id": 73, "cat": "TV"}]})
    typed = dict(search={"paths": [{"path": "torrents.php", "type": "all"}, {"path": "special.php", "type": "tv"}],
                         "params": {"search": "{keyword}"}})
    cases: list[dict[str, Any]] = [
        {"name": "keyword_basic", "indexer": _search_base(), "request": {"keyword": "Movie", "page": 1}},
        {"name": "keyword_passkey_param", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}", "passkey": "secret-value"}}),
         "request": {"keyword": "Movie", "page": 1}},
        {"name": "keyword_unicode_space_amp", "indexer": _search_base(), "request": {"keyword": "魔女 & 宅急便 2026"}},
        {"name": "imdb_area_kept", "indexer": _search_base(**eastgame), "request": {"keyword": "tt16311594"}},
        {"name": "imdb_area_dropped_for_title", "indexer": _search_base(**eastgame), "request": {"keyword": "普通标题"}},
        {"name": "imdb_area_dropped_for_batch", "indexer": _search_base(**eastgame),
         "request": {"keyword": ["tt1234567", "tt7654321"]}},
        {"name": "ttg_imdb_format", "indexer": _search_base(**ttg), "request": {"keyword": "tt0049406", "mtype": "movie"}},
        {"name": "ttg_title_category_field", "indexer": _search_base(**ttg),
         "request": {"keyword": "The Movie", "mtype": "movie"}},
        {"name": "ttg_title_all_categories", "indexer": _search_base(**ttg), "request": {"keyword": "The Movie"}},
        {"name": "ttg_cat_filter", "indexer": _search_base(**ttg),
         "request": {"keyword": "The Movie", "cat": "电影720p,欧美剧720p"}},
        {"name": "nexus_category_movie", "indexer": _search_base(**nexus_cat), "request": {"keyword": "M", "mtype": "movie"}},
        {"name": "nexus_category_tv", "indexer": _search_base(**nexus_cat), "request": {"keyword": "M", "mtype": "tv"}},
        {"name": "nexus_category_all", "indexer": _search_base(**nexus_cat), "request": {"keyword": "M"}},
        {"name": "nexus_category_unknown", "indexer": _search_base(**nexus_cat), "request": {"keyword": "M", "mtype": "unknown"}},
        {"name": "nexus_category_cat_filter", "indexer": _search_base(**nexus_cat),
         "request": {"keyword": "M", "cat": "402,404"}},
        {"name": "typed_path_fallback_all", "indexer": _search_base(**typed), "request": {"keyword": "电影", "mtype": "movie"}},
        {"name": "typed_path_tv", "indexer": _search_base(**typed), "request": {"keyword": "剧", "mtype": "tv"}},
        {"name": "ipt_movie_path", "indexer": _search_base(**ipt), "request": {"keyword": "Movie 2026", "mtype": "movie"}},
        {"name": "ipt_tv_path", "indexer": _search_base(**ipt), "request": {"keyword": "Series S01", "mtype": "tv"}},
        {"name": "ipt_all_path_page", "indexer": _search_base(**ipt), "request": {"keyword": "a/b?c", "page": 2}},
        {"name": "browse_typed_tv", "indexer": _search_base(id="hhanclub", domain="https://hhanclub.net/", **typed),
         "request": {"mtype": "tv"}},
        {"name": "browse_default", "indexer": _search_base(**typed), "request": {}},
        {"name": "browse_config_overridden_by_type", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php", "type": "all"}, {"path": "tv.php", "type": "tv"}],
                    "params": {"search": "{keyword}"}}, browse={"path": "browse.php"}), "request": {"mtype": "tv"}},
        {"name": "browse_config_path", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php", "type": "all"}, {"path": "tv.php", "type": "tv"}],
                    "params": {"search": "{keyword}"}}, browse={"path": "browse.php"}), "request": {}},
        {"name": "browse_page_existing_query", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php?action=advanced&searchstr={keyword}"}]}), "request": {"page": 1}},
        {"name": "browse_page_plain_path", "indexer": _search_base(), "request": {"page": 3}},
        {"name": "browse_page_placeholder", "indexer": _search_base(
            search={"paths": [{"path": "list/{page}?q={keyword}"}]}), "request": {"page": 4}},
        {"name": "browse_start_offset", "indexer": _search_base(browse={"path": "Home/Classic/{page}", "start": 1}),
         "request": {"page": 2}},
        {"name": "browse_list_override_fields", "indexer": _search_base(
            browse={"path": "latest.php", "list": {"selector": "div.latest"}, "fields": {"title": {"selector": "a"}}}),
         "request": {}},
        {"name": "category_param_repeated", "indexer": _search_base(
            search={"paths": [{"path": "forum.php?mod=torrents&cat=1"}], "params": {"search": "{keyword}"}},
            category={"movie": [{"id": 20, "value": 1, "param": "cat_1_18", "cat": "Movies"},
                                {"id": 21, "value": 1, "param": "cat_1_18", "cat": "Movies"}]}),
         "request": {"keyword": "Movie", "mtype": "movie"}},
        {"name": "category_param_global", "indexer": _search_base(
            category={"param": "cat[]", "movie": [{"id": 1}, {"id": 2}], "tv": [{"id": 3}]}),
         "request": {"keyword": "Movie"}},
        {"name": "category_item_params", "indexer": _search_base(
            category={"movie": [{"id": 5, "params": {"mode": "movie_only", "incldead": 0}}]}),
         "request": {"keyword": "Movie", "mtype": "movie"}},
        {"name": "batch_keywords_delimiter", "indexer": _search_base(batch={"delimiter": " | ", "space_replace": "_"}),
         "request": {"keyword": ["Movie One", "Movie Two"]}},
        {"name": "batch_keywords_without_batch", "indexer": _search_base(), "request": {"keyword": ["Movie One", "Two"]}},
        {"name": "params_format_page_placeholder", "indexer": _search_base(
            search={"paths": [{"path": "search.php"}], "params": {"q": "{keyword}", "extra": "kw:{keyword}"}}),
         "request": {"keyword": "a b", "page": 5}},
        {"name": "params_override_defaults", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php?existing=1&page=9"}],
                    "params": {"search": "{keyword}", "notnewword": 0, "search_mode": 2}}),
         "request": {"keyword": "x", "page": 1}},
        {"name": "requested_media_type_typed_path", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php", "type": "all"}, {"path": "movie.php", "type": "movie"}],
                    "params": {"search": "{keyword}"}, "result_media_type": "requested"}),
         "request": {"keyword": "x", "mtype": "movie"}},
        {"name": "requested_media_type_category", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}"},
                    "result_media_type": "requested"}, **nexus_cat),
         "request": {"keyword": "x", "mtype": "tv"}},
        {"name": "requested_media_type_no_filter", "indexer": _search_base(
            search={"paths": [{"path": "torrents.php"}], "params": {"search": "{keyword}"},
                    "result_media_type": "requested"}),
         "request": {"keyword": "x", "mtype": "tv"}},
        {"name": "site_media_type_mismatch", "indexer": _search_base(media_type="movie"),
         "request": {"keyword": "x", "mtype": "tv"}},
        {"name": "site_media_type_match", "indexer": _search_base(media_type="Movie "),
         "request": {"keyword": "x", "mtype": "movie"}},
        {"name": "no_domain", "indexer": _search_base(domain=None), "request": {"keyword": "x"}},
        {"name": "no_search", "indexer": _search_base(search=None), "request": {"keyword": "x"}},
        {"name": "domain_without_slash", "indexer": _search_base(domain="https://noslash.example"),
         "request": {"keyword": "x"}},
        {"name": "path_keyword_quote", "indexer": _search_base(search={"paths": [{"path": "s/{keyword}/"}]}),
         "request": {"keyword": "名字 a+b/c~d"}},
        {"name": "path_unpaged_offset", "indexer": _search_base(search={"paths": [{"path": "s?q={keyword}"}]},
                                                               result_num=40),
         "request": {"keyword": "x", "page": 3}},
        {"name": "path_absolute_leading_slash", "indexer": _search_base(
            search={"paths": [{"path": "/api/search"}], "params": {"q": "{keyword}"}}),
         "request": {"keyword": "x"}},
        {"name": "path_unknown_placeholder", "indexer": _search_base(
            search={"paths": [{"path": "s?q={keyword}&u={user}"}]}), "request": {"keyword": "x"}},
        {"name": "path_escaped_braces", "indexer": _search_base(
            search={"paths": [{"path": "s?q={keyword}&j={{x}}"}]}), "request": {"keyword": "x"}},
        {"name": "params_unknown_placeholder", "indexer": _search_base(
            search={"paths": [{"path": "s.php"}], "params": {"q": "{keyword}", "p": "{page}"}}),
         "request": {"keyword": "x"}},
        {"name": "multi_path_no_all", "indexer": _search_base(
            search={"paths": [{"path": "movie.php", "type": "movie"}, {"path": "tv.php", "type": "tv"}],
                    "params": {"search": "{keyword}"}}), "request": {"keyword": "x"}},
        {"name": "empty_paths", "indexer": _search_base(search={"paths": [], "params": {"search": "{keyword}"}}),
         "request": {"keyword": "x"}},
        {"name": "string_result_num", "indexer": _search_base(result_num="25",
                                                              search={"paths": [{"path": "s?q={keyword}"}]}),
         "request": {"keyword": "x", "page": 1}},
    ]
    return cases


def _hdwing_cases() -> dict[str, Any]:
    page = (
        '<html><head><meta name="x-csrf" content="tok-123_ab"></head><body>'
        '<table class="torrents">'
        '<tr><td><a href="details.php?id=11">A</a><span class="sp_state_placeholder" id="11"></span></td></tr>'
        '<tr><td><a href="details.php?id=12">B</a><span id=\'12\' class=\'x sp_state_placeholder\' data-a="1">  </span></td></tr>'
        '<tr><td><a href="details.php?id=13">C</a><SPAN CLASS="sp_state_placeholder" ID="13"></SPAN ></td></tr>'
        '<tr><td><a href="details.php?id=11">A2</a><span class="sp_state_placeholder" id="11"></span></td></tr>'
        '</table><a href="logout.php?csrf=link-tok">退出</a></body></html>'
    )
    return {
        "csrf": [
            page,
            '<a href="logout.php?a=1&csrf=only-link_9">退出</a>',
            "<meta content='rev-order' name='x-csrf'>",
            '<meta name="x-csrf">',
            "<html><body>no token</body></html>",
        ],
        "turnstile": [
            '<div id="turnstile_gate" class="g"></div>',
            "<div id='turnstile_gate'></div>",
            '<script>fetch("ajax_turnstile.php").then(r=>r)</script>',
            '<script src="a.js"></script><p>ajax_turnstile.php</p>',
            page,
        ],
        "placeholders": [page, "<span class=\"sp_state_placeholder_other\" id=\"5\"></span>", "无占位符"],
        "fragments": [
            ['<img class="pro_free" src="pic/trans.gif" alt="Free" title="免费" />',
             '<span title="2026-12-24 10:00:00">3天</span>'],
            ['<img class="pro_free" src="pic/trans.gif" style="display:none" />', ""],
            ['<img class="pro_free" style="display: none !important" alt="x"><img class="pro_50pct" alt="50%">', ""],
            ['<span hidden><img class="pro_free"></span><b>可见</b>', ""],
            ['<img class="pro_free" style="opacity:0" />', '<script>alert(1)</script><span>剩余 1 天</span>'],
            ['<img class="pro_free" style="visibility:collapse" /> 尾巴文字', ""],
            ['<img class="pro_free" style="display:none', ""],
            ["", ""],
            ["   ", "<!-- 注释 -->"],
            ['前缀文字<img class="pro_2up" alt="2X">', ""],
            ['<img class="pro_free" style="opacity:0.5;color:red" />', ""],
        ],
        "payloads": [
            {"status": 200, "message": {"11": {"sp_state": '<img class="pro_free" alt="Free" />',
                                               "timeout": '<span title="2026-12-24 10:00:00">3天</span>'},
                                        "12": {"sp_state": '<img class="pro_free" style="display:none" />',
                                               "timeout": ""},
                                        "13": None}},
            {"status": 403, "message": "denied"},
            {"status": 200, "message": ["not", "dict"]},
            {"status": 200, "message": {"11": "bad"}},
            ["not", "dict"],
            {"status": 200, "message": {}},
            {"status": "200", "message": {"11": {"sp_state": "x"}}},
        ],
        "inject": [
            {"html": page, "promotion": {"11": '<p><img class="pro_free" alt="Free"></p>', "13": "<p>半价</p>"}},
            {"html": page, "promotion": {}},
            {"html": "<p>无占位符</p>", "promotion": {"1": "x"}},
        ],
        "unusable": [
            {"status_code": None, "text": ""},
            {"status_code": 403, "text": "<html><head><title> Just a moment... </title></head><body>cf</body></html>"},
            {"status_code": 502, "text": ""},
            {"status_code": 200, "text": "<div>  纯文本 <b>内容</b>  很长" + "字" * 100 + "</div>"},
            {"status_code": 500, "text": "<TITLE>Server\nError</TITLE>"},
            {"status_code": 404, "text": "<title></title><p>x</p>"},
        ],
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--python-repo", required=True, type=Path)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args()

    python_repo = args.python_repo.resolve()
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    cases = {"search": _search_cases(), "parse": _parse_cases(), "hdwing": _hdwing_cases()}
    cases_file = output_dir / ".cases.tmp.json"
    cases_file.write_text(json.dumps(cases, ensure_ascii=False), encoding="utf-8")
    try:
        raw = subprocess.check_output(
            [sys.executable, "-I", "-c", WORKER, str(python_repo), str(cases_file)],
            cwd=str(python_repo),
            env={"PATH": "/usr/bin:/bin", "TZ": "Asia/Shanghai", "RUST_ACCEL": "true", "LANG": "C.UTF-8"},
        )
    finally:
        cases_file.unlink(missing_ok=True)
    data = json.loads(raw)

    import moviepilot_rust  # noqa: PLC0415 - 只为记录导出时的扩展版本

    meta_base = {
        "generator": GENERATOR,
        "git": _git_provenance(python_repo),
        "python": sys.version.split()[0],
        "moviepilot_rust": getattr(moviepilot_rust, "__version__", None) or _dist_version("moviepilot-rust"),
        "schema_version": 1,
    }
    # 大页面只存一份，用例按 html_ref 引用，避免同一页面在多个分页用例里重复。
    pages: dict[str, str] = {}
    for case in data["parse"]:
        html = case["html"]
        if len(html) > 4096:
            ref = next((key for key, value in pages.items() if value == html), None)
            if ref is None:
                ref = f"page_{len(pages) + 1}"
                pages[ref] = html
            del case["html"]
            case["html_ref"] = ref
    documents = {
        "search.json": {"cases": data["search"]},
        "parse.json": {"cases": data["parse"], "pages": pages},
        "hdwing.json": data["hdwing"],
    }
    for name, document in documents.items():
        counts = {key: len(value) for key, value in document.items() if isinstance(value, (list, dict))}
        document["meta"] = dict(meta_base, corpus=f"indexer_spider/{name[:-5]}", counts=counts)
        (output_dir / name).write_text(
            json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
        )


def _dist_version(name: str) -> str | None:
    from importlib.metadata import PackageNotFoundError, version  # noqa: PLC0415

    try:
        return version(name)
    except PackageNotFoundError:
        return None


if __name__ == "__main__":
    main()
