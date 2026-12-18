#!/usr/bin/env python3
"""
从 Python 版导出种子获取与解析契约（工单 #53）。

在隔离的 Python 环境中运行，只读 Python 仓，不连数据库、不发真实网络请求：

    /path/to/venv/bin/python scripts/export_torrent_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/torrent

输出：
- ``rules.json``：种子样本解析（``get_fileinfo_from_torrent_content``）与 ``download_hashes``、磁力识别、
  ``resource_identity``、``is_expiring_download_url``、``rate_limit_cooldown``、``torrent_rate_limit_error``、
  首次下载确认页识别与表单解析、站点 UA 优先级、凭据来源、换票缓存键，以及
  ``app/domain/torrent.py`` 的选集（``episode_selection_for_context``、``select_torrent_files``、
  ``select_episode_files``）、确认记录（``ConfirmedSelection``）与已有任务决策
  （``decide_existing_task``、``confirmed_target_files``）样例。
- ``download.json``：用脚本化的本地模拟站点驱动真实 ``TorrentHelper.download_torrent``，记录每次请求、
  退避、限流记录、无效地址记忆、缓存写入与返回值（重定向、重试、确认页、磁力、限流、缓存命中等场景）。

样本里的地址、Cookie 与 UA 都是固定测试值，不含真实凭据。
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_torrent_contract.py"


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
    dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())
    return {"sha": sha, "dirty": dirty}


WORKER = r'''
import ast
import base64
import hashlib
import importlib.util
import json
import sys
from types import SimpleNamespace

python_repo = sys.argv[1]
sys.path.insert(0, python_repo)

import app.application.torrent.download as dl
from app.domain import torrent as tr
from app.domain.metainfo import MetaInfo
from app.domain.site import resolve_site_user_agent
from app.schemas.exception import RateLimitExceededException

# 索引模块包的 __init__ 依赖未开源的站点模块，这里只按文件加载确认页协议。
_spec = importlib.util.spec_from_file_location(
    "mp_indexer_download", python_repo + "/app/modules/indexer/download.py")
idl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(idl)


def b64(data):
    return base64.b64encode(data).decode("ascii")


# ------------------------------------------------------------------ bencode 样本
def benc(value):
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, str):
        value = value.encode("utf-8")
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    if isinstance(value, list):
        return b"l" + b"".join(benc(v) for v in value) + b"e"
    if isinstance(value, dict):
        items = sorted((k.encode("utf-8") if isinstance(k, str) else k, v) for k, v in value.items())
        return b"d" + b"".join(benc(k) + benc(v) for k, v in items) + b"e"
    raise TypeError(type(value))


PIECES = bytes(range(20))
ROOT = bytes(range(32))


def torrent(info, **extra):
    meta = {"announce": "https://tracker.example/announce", "info": info}
    meta.update(extra)
    return benc(meta)


samples = [
    ("single-file", torrent({"name": "Movie.2024.1080p.mkv", "length": 1024, "piece length": 16384, "pieces": PIECES})),
    ("multi-file", torrent({"name": "Show.S01.1080p", "piece length": 16384, "pieces": PIECES, "files": [
        {"length": 10, "path": ["Show.S01E01.1080p.mkv"]},
        {"length": 11, "path": ["Show.S01E02.1080p.mkv"]},
        {"length": 2, "path": ["Subs", "Show.S01E01.chs.ass"]},
    ]})),
    ("multi-file-single-entry", torrent({"name": "Pack", "piece length": 16384, "pieces": PIECES, "files": [
        {"length": 10, "path": ["Movie.mkv"]},
    ]})),
    ("multi-file-root-repeated", torrent({"name": "Pack", "piece length": 16384, "pieces": PIECES, "files": [
        {"length": 10, "path": ["Pack", "a.mkv"]},
        {"length": 10, "path": ["b.mkv"]},
    ]})),
    ("padding-files", torrent({"name": "Pad", "piece length": 16384, "pieces": PIECES, "files": [
        {"length": 10, "path": ["a.mkv"]},
        {"length": 5, "path": [".pad", "5"], "attr": "p"},
        {"length": 10, "path": ["b.mkv"]},
    ]})),
    ("unicode-names", torrent({"name": "剧集 第一季", "piece length": 16384, "pieces": PIECES, "files": [
        {"length": 10, "path": ["第01集.mkv"]},
        {"length": 10, "path": ["字幕", "第01集.简体.ass"]},
    ]})),
    ("hybrid-v1-v2", torrent({"name": "Hybrid.mkv", "length": 1024, "piece length": 16384, "pieces": PIECES,
                              "meta version": 2,
                              "file tree": {"Hybrid.mkv": {"": {"length": 1024, "pieces root": ROOT}}}},
                             **{"piece layers": {}})),
    ("v2-only", torrent({"name": "V2Only", "piece length": 16384, "meta version": 2,
                         "file tree": {"a.mkv": {"": {"length": 1024, "pieces root": ROOT}}}},
                        **{"piece layers": {}})),
    ("trailing-garbage", torrent({"name": "Movie.mkv", "length": 1, "piece length": 16384, "pieces": PIECES}) + b"xyz"),
    ("truncated", torrent({"name": "Movie.mkv", "length": 1, "piece length": 16384, "pieces": PIECES})[:-7]),
    ("no-info", benc({"announce": "https://tracker.example/announce"})),
    ("empty-dict", b"de"),
    ("html-page", "<html><body>请先下载种子文件</body></html>".encode("utf-8")),
    ("empty", b""),
    ("magnet-bytes", b"magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=x"),
    ("leading-zero-int", b"d4:infod6:lengthi01e4:name1:a12:piece lengthi1e6:pieces20:" + PIECES + b"ee"),
    ("list-info", benc({"info": [1, 2]})),
]

helper = dl.TorrentHelper()
parse_cases = []
for name, content in samples:
    folder, files = helper.get_fileinfo_from_torrent_content(content)
    parse_cases.append({
        "name": name,
        "content": b64(content),
        "folder": folder,
        "files": files,
        "hashes": sorted(tr.download_hashes(content)),
        "magnet": tr.is_magnet_link(content),
    })

magnet_texts = [
    "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=Movie",
    "magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567",
    "magnet:?xt=urn:btmh:1220" + "ab" * 32,
    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&xt=urn:btmh:1220" + "CD" * 32,
    "magnet:?xt=urn:btih:short",
    "magnet:?dn=only-name",
    "https://pt.example/download.php?id=1",
    "",
]
hash_text_cases = [{"text": t, "hashes": sorted(tr.download_hashes(t)), "magnet": tr.is_magnet_link(t)}
                   for t in magnet_texts]

# ------------------------------------------------------------------ 资源身份与地址
identity_inputs = [
    {"site": 3, "site_name": "PT", "page_url": "https://pt.example/details.php?id=42", "enclosure": None},
    {"site": None, "site_name": "PT", "page_url": None, "enclosure": "https://pt.example/download.php?id=7&passkey=k"},
    {"site": None, "site_name": None, "page_url": None, "enclosure": "https://pt.example:8443/dl?torrentid=9&id=1"},
    {"site": 5, "site_name": None, "page_url": "https://g.example/torrents.php?id=1&torrentid=55", "enclosure": None},
    {"site": 5, "site_name": None, "page_url": "https://pt.example/d?id=1&id=2", "enclosure": "https://pt.example/x?hash=abc"},
    {"site": 5, "site_name": None, "page_url": None, "enclosure": "[eyJ9]https://api.example/x"},
    {"site": 0, "site_name": "", "page_url": "ftp://pt.example/?id=1", "enclosure": None},
    {"site": 7, "site_name": None, "torrent_id": 99, "page_url": None, "enclosure": None},
    {"site": 7, "site_name": None, "torrent_id": "", "info_hash": "ABC", "page_url": None, "enclosure": None},
    {"site": None, "site_name": None, "torrent_id": 99, "page_url": None, "enclosure": None},
    {"site": 7, "site_name": None, "page_url": "https://pt.example/d?tid=&id=3", "enclosure": None},
    {"site": 7, "site_name": None, "page_url": "https://[::1/x?id=1", "enclosure": "https://pt.example/?id=8"},
]
identity_cases = []
for item in identity_inputs:
    ns = SimpleNamespace(**item)
    result = tr.resource_identity(ns)
    identity_cases.append({"torrent": item, "identity": list(result) if result else None})

expiring_urls = [
    "https://pt.example/download.php?id=1&t=1700000000&sign=abc",
    "https://pt.example/download.php?id=1&t=1700000000",
    "https://pt.example/download.php?id=1&t=&sign=abc",
    "http://pt.example/dl?sign=x&t=1",
    "magnet:?xt=urn:btih:00",
    "[e30=]https://pt.example/?t=1&sign=2",
    None,
    "",
]
expiring_cases = [{"url": u, "expiring": tr.is_expiring_download_url(u)} for u in expiring_urls]

cooldown_messages = [
    None, "", "站点限流：请求过于频繁，请 30 秒后再试", "Too Many Requests", "rate limit, retry in 2 minutes",
    "今日下载次数已达上限", "Daily download quota exceeded", "Request frequency limit, please try in 0 seconds",
    "Request frequency limit please try in 15 seconds.", "限流，请 2 小时后再试", "流控 5 分钟", "普通错误",
    "请求太多 ٣ 秒", "rate limit 10 hours",
]
cooldown_cases = [{"message": m, "seconds": tr.rate_limit_cooldown(m)} for m in cooldown_messages]


class Resp:
    def __init__(self, status, content, headers=None, text=None, reason=""):
        self.status_code = status
        self.content = content
        self.headers = headers or {}
        self.text = text if text is not None else content.decode("utf-8", "replace")
        self.reason = reason


rate_limit_inputs = [
    (200, b'{"message": "Request frequency limit, please try in 20 seconds"}'),
    (200, b'  {"msg": "\\u4eca\\u65e5\\u4e0b\\u8f7d\\u6b21\\u6570\\u5df2\\u8fbe\\u4e0a\\u9650"}'),
    (200, b'{"message": "ok"}'),
    (200, b'{"message": 5}'),
    (200, b'[1, 2]'),
    (200, b'{broken'),
    (429, b''),
    (403, b'<html><b>Request frequency limit,</b> please   try in 60 seconds.</html>'),
    (200, b'<p>request frequency limit please try in 7 second</p>'),
    (200, b'd4:infode'),
    (500, b'<html>error</html>'),
]
rate_limit_cases = []
for status, content in rate_limit_inputs:
    response = Resp(status, content)
    rate_limit_cases.append({"status": status, "content": b64(content), "text": response.text,
                             "error": dl.torrent_rate_limit_error(response)})

# ------------------------------------------------------------------ 首次下载确认页
confirm_pages = [
    ("basic", "https://pt.example/download.php?id=1",
     '<html><body><p>下载种子文件</p><form method="post" action="download.php?id=1">'
     '<input type="hidden" name="id" value="1"><input type="checkbox" name="agree" checked>'
     '<input type="checkbox" name="skip"><input type="radio" name="r" value="a">'
     '<input type="radio" name="r" value="b" checked><textarea name="t"> x </textarea>'
     '<select name="s"><option>a</option><option selected value="b">B</option></select>'
     '<input type="SUBMIT" name="go" value="确认"></form></body></html>'),
    ("empty-action", "https://pt.example/download.php?id=2",
     '<form method="POST"><input name="id" value="2"><button name="ok">下载</button></form>'),
    ("question-action", "https://pt.example/download.php?id=3",
     '<form action=" ? "><input name="a" value="1"><input name="a" value="2"></form>'),
    ("other-path", "https://pt.example/download.php?id=4",
     '<form method="post" action="/takelogin.php"><input name="u" value="x"></form>'),
    ("other-host", "https://pt.example/download.php?id=5",
     '<form method="post" action="https://evil.example/download.php"><input name="u" value="x"></form>'),
    ("get-method", "https://pt.example/download.php?id=6",
     '<form method="get"><input name="u" value="x"></form>'),
    ("second-form", "https://pt.example/download.php?id=7",
     '<form method="post" action="/other"><input name="a" value="1"></form>'
     '<form method="post" action="download.php?id=7&amp;letdown=1"><input name="b" value="2"></form>'),
    ("disabled-and-buttons", "https://pt.example/download.php?id=8",
     '<form method="post"><input name="d" value="1" disabled><input type="submit" name="s1" value="v1" disabled>'
     '<button type="button" name="b0">x</button><button name="b1" value="go">x</button>'
     '<input type="submit" name="s2" value="v2"><input type="image" name="img"><input type="file" name="f">'
     '<input type="reset" name="rs" value="r"><input name="plain"></form>'),
    ("select-multiple", "https://pt.example/download.php?id=9",
     '<form method="post"><select name="m" multiple><option value="1" selected>1</option>'
     '<option value="2" selected>2</option></select><select name="e"></select>'
     '<select name="d"><option disabled>x</option><option>  y  z </option></select></form>'),
    ("empty-form", "https://pt.example/download.php?id=10", '<form method="post"></form>'),
    ("no-form", "https://pt.example/download.php?id=11", '<p>下载种子文件</p>'),
    ("traditional", "https://pt.example/download.php?id=12",
     '<p>下載種子檔案</p><form method="post"><input type="hidden" name="letdown" value="1"></form>'),
    ("fragment-differs", "https://pt.example/download.php?id=13#top",
     '<form method="post" action="download.php?id=13&amp;x=1#f"><input name="a" value="1"></form>'),
    ("empty-text", "https://pt.example/download.php?id=14", ''),
]
confirmation_cases = []
for name, url, text in confirm_pages:
    result = idl.parse_download_confirmation(text, url)
    confirmation_cases.append({
        "name": name, "url": url, "text": text,
        "detected": idl.is_download_confirmation(text.encode("utf-8")),
        "result": None if result is None else {"action": result[0], "data": [[k, v] for k, v in result[1].items()]},
    })

# ------------------------------------------------------------------ 站点 UA、凭据来源与换票缓存键
ua_inputs = [
    (" site ", "conf", "def", None), ("def", "conf", "def", None), ("def", None, "def", None),
    (None, " ", " def ", None), ("host", None, "def", "host"), ("", "", "def", None),
    ("site", "", "def", "other"), ("\u3000x\u3000", None, "def", None),
]
ua_cases = [{"site_ua": s, "configured_ua": c, "default_ua": d, "host_default_ua": h,
             "result": resolve_site_user_agent(s, c, d, host_default_ua=h)} for s, c, d, h in ua_inputs]

# 只执行 submission.py 中这两个静态方法的源码：所在模块的导入链依赖未开源模块。
_source = open(python_repo + "/app/chain/download/submission.py", encoding="utf-8").read()
_tree = ast.parse(_source)
_owner = next(n for n in _tree.body if isinstance(n, ast.ClassDef) and n.name == "_DownloadResourceOwner")
_ns = {}
exec("from typing import Optional\nfrom urllib.parse import urlparse\nimport json, hashlib\n", _ns)
_ns["TorrentInfo"] = object
_ns["torrent_resource_identity"] = tr.resource_identity
for node in _owner.body:
    if isinstance(node, ast.FunctionDef) and node.name in ("_credential_origin", "_indirect_torrent_cache_key"):
        node.decorator_list = []
        exec(compile(ast.Module(body=[node], type_ignores=[]), "submission.py", "exec"), _ns)
credential_origin = _ns["_credential_origin"]
indirect_key = _ns["_indirect_torrent_cache_key"]

origin_urls = [
    "https://Pt.Example.com/dl?id=1", "http://a.b:8080/", "http://u@a.b/", "http://@a.b/", "http://:p@a.b/",
    "ftp://a.b/", "http://a.b:99999/", "http://a.b:x/", "https://[::1]:8443/x", "https:///x", "", None,
    "HTTP://A.B/", "http://a.b:/",
]
origin_cases = [{"url": u, "origin": (list(r) if (r := credential_origin(u)) else None)} for u in origin_urls]

key_inputs = [
    {"site": 3, "site_name": None, "page_url": "https://pt.example/details.php?id=42",
     "enclosure": "[eyJtZXRob2QiOiAiZ2V0In0=]https://api.example/x", "site_cookie": "uid=1; pass=abc"},
    {"site": 3, "site_name": None, "page_url": "https://pt.example/details.php?id=42",
     "enclosure": "[eyJ9]https://api.example/x", "site_cookie": None},
    {"site": None, "site_name": "站点\u4e2d\"\\", "page_url": "https://pt.example/details.php?id=\U0001F600",
     "enclosure": "[x]\n\t", "site_cookie": "c=\u00e9"},
    {"site": 3, "site_name": None, "page_url": "https://pt.example/details.php?id=42",
     "enclosure": "https://pt.example/download.php?id=42", "site_cookie": None},
    {"site": 3, "site_name": None, "page_url": None, "enclosure": "[abc]https://api.example/x", "site_cookie": None},
]
key_cases = []
for item in key_inputs:
    ns = SimpleNamespace(torrent_id=None, info_hash=None, **item)
    key_cases.append({"torrent": item, "key": indirect_key(ns)})

# ------------------------------------------------------------------ 选集与已有任务决策
selection_inputs = [
    ("Show S02E01-E02", None, "Show.S01E05-E06.1080p", None),
    ("Show S01E01", None, "Show.S01E01.1080p", None),
    ("Show S02", None, "Show.S01.Complete", None),
    ("Movie 2024", None, "Movie.2024.1080p", None),
    ("Show S01E03", None, None, None),
    ("Show S01E01-E03", None, "Show.E01-E02", None),
    ("Show S01-S02", None, "Show.S01-S02", None),
    ("Show S01E01", None, "Show S01E01", "副标题 第2集"),
]
selection_cases = []
for meta_title, meta_subtitle, torrent_title, torrent_description in selection_inputs:
    meta = MetaInfo(meta_title, meta_subtitle)
    torrent_info = None if torrent_title is None else SimpleNamespace(title=torrent_title, description=torrent_description)
    context = SimpleNamespace(meta_info=meta, torrent_info=torrent_info)
    result = tr.episode_selection_for_context(context)
    selection_cases.append({
        "meta_title": meta_title, "meta_subtitle": meta_subtitle,
        "torrent_title": torrent_title, "torrent_description": torrent_description,
        "result": None if result is None else {
            "season": result.season, "source_season": result.source_season,
            "episode_map": [list(pair) for pair in result.episode_map]},
    })


def es(spec):
    if spec is None:
        return None
    return tr.EpisodeSelection(spec["season"], spec.get("source_season"),
                               tuple(tuple(p) for p in spec.get("episode_map", [])))


EXT = [".mkv", ".mp4", ".MP4", ".ts"]
season_pack = [[0, "Show.S01/Show.S01E01.1080p.mkv"], [1, "Show.S01/Show.S01E02.1080p.mkv"],
               [2, "Show.S01/Show.S01E03.1080p.mkv"], [3, "Show.S01/Subs/Show.S01E01.chs.ass"],
               [4, "Show.S01/Subs/Show.S01E02.chs.ass"], [5, "Show.S01/poster.jpg"], [6, "Show.S01/Show.S01.nfo"]]
select_inputs = [
    ("pack-e02", season_pack, [2], None, None, True),
    ("pack-e01-e03", season_pack, [1, 3], None, None, True),
    ("pack-missing", season_pack, [9], None, None, True),
    ("single-fallback", [[0, "Movie.Name.1080p.mkv"], [1, "sample.txt"]], [5], None, None, True),
    ("single-fallback-disabled", [[0, "Movie.Name.1080p.mkv"]], [5], None, None, False),
    ("multi-episode-file", [[0, "Show.S01E01-E02.mkv"], [1, "Show.S01E03.mkv"]], [2], None, None, True),
    ("mapped", [[0, "Show.S01E05.mkv"], [1, "Show.S01E06.mkv"], [2, "Show.S01E07.mkv"]], [1, 2], None,
     {"season": 2, "source_season": 1, "episode_map": [[5, 1], [6, 2]]}, True),
    ("season-conflict", [[0, "Show.S02E01.mkv"], [1, "Show.S01E01.mkv"], [2, "readme.txt"]], [1], None,
     {"season": 1, "source_season": 1, "episode_map": []}, True),
    ("custom-words", [[0, "[Group] Show - 01 [1080p].mkv"], [1, "[Group] Show - 02 [1080p].mkv"]], [2],
     "Show - 02 => Show - 12\nShow - 01 => Show - 11", None, True),
    ("upper-ext", [[0, "A.S01E01.MP4"], [1, "A.S01E02.Mp4"]], [2], None, None, True),
    ("no-extension", [[0, "Show.S01E01"], [1, "Show.S01E02.mkv"]], [1], None, None, True),
    ("dot-suffix", [[0, "Show.S01E01."], [1, ".mkv"]], [1], None, None, True),
]
select_cases = []
for name, files, episodes, words, selection, fallback in select_inputs:
    wanted, unwanted, matched = tr.select_torrent_files(
        [tuple(f) for f in files], set(episodes), EXT, words, es(selection), allow_single_fallback=fallback)
    select_cases.append({"name": name, "files": files, "episodes": episodes, "media_extensions": EXT,
                         "custom_words": words, "episode_selection": selection, "allow_single_fallback": fallback,
                         "wanted": wanted, "unwanted": unwanted, "matched": sorted(matched)})

episode_file_inputs = [
    ("basic", [[0, [1], True], [1, [2], True], [2, [], False], [3, [1], False]], [1], None, True),
    ("excluded-single", [[0, [], True]], [3], [0], True),
    ("multi-no-overlap", [[0, [1, 2], True]], [3], None, True),
    ("two-videos", [[0, [], True], [1, [], True]], [1], None, True),
    ("all-matched", [[0, [1, 2], True], [1, [], False]], [1, 2], None, True),
]
episode_file_cases = []
for name, files, episodes, excluded, fallback in episode_file_inputs:
    wanted, unwanted, matched = tr.select_episode_files(
        [(f[0], set(f[1]), f[2]) for f in files], set(episodes),
        excluded=set(excluded) if excluded is not None else None, allow_single_fallback=fallback)
    episode_file_cases.append({"name": name, "files": files, "episodes": episodes, "excluded": excluded,
                               "allow_single_fallback": fallback, "wanted": wanted, "unwanted": unwanted,
                               "matched": sorted(matched)})

payloads = [
    {"version": 3, "downloaders": {"qb": [[0, 3], [7, 7]], "tr": [[2, 4]]}},
    {"version": 3.0, "downloaders": {"qb": [[0, 1]]}},
    {"version": 2, "downloaders": {"qb": [[0, 1]]}},
    {"version": True, "downloaders": {"qb": [[0, 1]]}},
    {"version": 3, "downloaders": {"qb": [[3, 1]], "bad": "x", "neg": [[-1, 2]], "": [[0, 0]], "f": [[0.5, 1]],
                                   "b": [[True, 1]], "big": [[0, 2000000]], "s": [[0]]}},
    {"version": 3, "downloaders": []},
    {"version": 3, "downloaders": {"qb": []}},
    None, "x", [], {},
]
notes = [{tr.CONFIRMED_SELECTION_NOTE_KEY: payload} for payload in payloads] + [
    None, "x", [], {}, {"other": 1},
]
note_cases = []
for note in notes:
    record = tr.ConfirmedSelection.from_note(note)
    note_cases.append({"note": note, "downloaders": [[name, sorted(files)] for name, files in record.downloaders],
                       "to_note": record.to_note()})
record_ops = []
record = tr.ConfirmedSelection()
for downloader, files, replace in [("qb", [5, 1, 2, 3], False), ("qb", [9], False), ("tr", [0], False),
                                   ("qb", [4], True), ("tr", [], True)]:
    record = record.record(downloader, frozenset(files), replace=replace)
    record_ops.append({"downloader": downloader, "files": files, "replace": replace, "to_note": record.to_note(),
                       "qb": sorted(record.files_for("qb")), "tr": sorted(record.files_for("tr"))})


def snap(files, state):
    return tr.ExistingTaskSnapshot(tuple(tr.ExistingTaskFile(*f) for f in files), tr.ExistingTaskState(state))


pack_files = [[0, "S/Show.S01E01.mkv", True, True], [1, "S/Show.S01E02.mkv", False, False],
              [2, "S/Show.S01E01.ass", False, False], [3, "S/Show.S01E02.ass", True, False],
              [4, "S/cover.jpg", False, False]]
decision_inputs = [
    ("files-unavailable", [], "running", [1], None, False, None),
    ("task-error", pack_files, "error", [1], None, False, None),
    ("episodes-missing", pack_files, "running", [5], None, False, None),
    ("append-running", pack_files, "running", [2], frozenset({0}), False, None),
    ("cancelled-primary", [[0, "S/Show.S01E01.mkv", False, False], [1, "S/Show.S01E02.mkv", True, False]],
     "running", [1], frozenset({0, 1}), False, None),
    ("cancelled-primary-user", [[0, "S/Show.S01E01.mkv", False, False], [1, "S/Show.S01E02.mkv", True, False]],
     "paused", [1], frozenset({0, 1}), True, None),
    ("cancelled-subtitle-skipped", pack_files, "running", [1], frozenset({2}), False, None),
    ("completed-paused", [[0, "Movie.mkv", True, True], [1, "Movie.nfo", True, True]], "paused", None, None, False, None),
    ("paused-auto", pack_files, "paused", [2], None, False, None),
    ("paused-user-reuse", [[0, "Movie.mkv", True, False]], "paused", None, None, True, None),
    ("unknown-state", pack_files, "unknown", [2], None, False, None),
    ("whole-no-video", [[0, "a.flac", False, False], [1, "b.flac", True, False]], "running", None,
     frozenset({0}), False, None),
    ("whole-videos", pack_files, "running", [], None, False, None),
    ("mapped", [[0, "Show.S01E05.mkv", False, False], [1, "Show.S01E06.mkv", False, False]], "running", [2], None,
     False, {"season": 2, "source_season": 1, "episode_map": [[5, 1], [6, 2]]}),
]
decision_cases = []
for name, files, state, episodes, confirmed, user, selection in decision_inputs:
    decision = tr.decide_existing_task(
        snap(files, state), episodes=set(episodes) if episodes is not None else None, confirmed=confirmed,
        media_extensions=EXT, episode_selection=es(selection), user_specified=user)
    decision_cases.append({
        "name": name, "files": files, "state": state, "episodes": episodes,
        "confirmed": sorted(confirmed) if confirmed is not None else None, "user_specified": user,
        "episode_selection": selection, "media_extensions": EXT,
        "action": decision.action.value if decision.action else None,
        "rejection": decision.rejection.value if decision.rejection else None,
        "detail": decision.detail, "enable": list(decision.enable), "required": list(decision.required),
        "resume": decision.resume,
    })

target_inputs = [
    ("new-whole", [[0, "S/a.mkv"], [1, "S/a.ass"], [2, "S/c.jpg"]], None, True),
    ("new-episode", [[0, "Show.S01E01.mkv"], [1, "Show.S01E02.mkv"], [2, "Show.S01E02.ass"], [3, "c.jpg"]], [2], True),
    ("existing-whole", [[0, "S/a.mkv"], [1, "S/a.ass"], [2, "S/c.jpg"]], None, False),
    ("existing-missing", [[0, "Show.S01E01.mkv"]], [4], False),
    ("existing-no-video", [[0, "a.flac"], [1, "b.flac"]], [], False),
    ("empty", [], None, True),
]
target_cases = []
for name, files, episodes, new_task in target_inputs:
    result = tr.confirmed_target_files([tuple(f) for f in files], episodes=set(episodes) if episodes is not None else None,
                                       media_extensions=EXT, new_task=new_task)
    target_cases.append({"name": name, "files": files, "episodes": episodes, "new_task": new_task,
                         "media_extensions": EXT, "result": sorted(result)})

# ------------------------------------------------------------------ 下载场景
ONE = torrent({"name": "Movie.2024.mkv", "length": 1024, "piece length": 16384, "pieces": PIECES})
PACK = samples[1][1]
CONFIRM_HTML = ('<html><body><p>下载种子文件</p><form method="post" action="download.php?id=1">'
                '<input type="hidden" name="id" value="1"><input type="submit" name="letdown" value="确认下载">'
                '</form></body></html>')


def r(status, content=b"", headers=None, text=None):
    if isinstance(content, str):
        content = content.encode("utf-8")
    return {"status": status, "content": b64(content), "headers": headers or {},
            "text": text if text is not None else content.decode("utf-8", "replace")}


BASE = {"url": "https://pt.example/download.php?id=1", "cookie": "uid=1; pass=test", "ua": "TestUA/1.0",
        "referer": "https://pt.example/details.php?id=1", "proxy": False, "cache_invalid": True, "site_id": 3}


def req(**kw):
    item = dict(BASE)
    item.update(kw)
    return item


scenarios = [
    {"name": "magnet-url", "request": req(url="magnet:?xt=urn:btih:00"), "script": []},
    {"name": "direct-ok", "request": req(), "script": [r(200, ONE)]},
    {"name": "cache-hit", "request": req(), "cache": {"key": "same", "content": b64(PACK)}, "script": []},
    {"name": "cache-corrupt", "request": req(), "cache": {"key": "same", "content": b64(b"<html>")},
     "script": [r(200, ONE)]},
    {"name": "proxy-and-no-site", "request": req(proxy=True, site_id=None, cookie=None, referer=None, ua=None),
     "script": [r(200, ONE)]},
    {"name": "same-origin-redirect", "request": req(),
     "script": [r(302, headers={"Location": "/dl/real.torrent?x=1"}), r(200, ONE)]},
    {"name": "cross-origin-redirect", "request": req(),
     "script": [r(301, headers={"location": "https://cdn.example/t/1.torrent"}),
                r(307, headers={"Location": "//cdn2.example/t/1.torrent"}), r(200, ONE)]},
    {"name": "redirect-to-magnet", "request": req(),
     "script": [r(302, headers={"Location": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"})]},
    {"name": "redirect-missing-location", "request": req(), "script": [r(302)]},
    {"name": "redirect-loop", "request": req(),
     "script": [r(302, headers={"Location": "/a"}), r(302, headers={"Location": "/download.php?id=1"})]},
    {"name": "redirect-invalid-target", "request": req(),
     "script": [r(302, headers={"Location": "ftp://pt.example/x"})]},
    {"name": "redirect-userinfo-target", "request": req(),
     "script": [r(302, headers={"Location": "https://u:p@pt.example/x"})]},
    {"name": "redirect-limit", "request": req(),
     "script": [r(302, headers={"Location": f"/hop{i}"}) for i in range(9)]},
    {"name": "magnet-body", "request": req(), "script": [r(200, "magnet:?xt=urn:btih:abc")]},
    {"name": "json-rate-limit", "request": req(),
     "script": [r(200, '{"message": "Request frequency limit, please try in 30 seconds"}')]},
    {"name": "status-429", "request": req(), "script": [r(429)]},
    {"name": "empty-body", "request": req(), "script": [r(200)] * 3},
    {"name": "not-found-invalid", "request": req(), "script": [r(404, "nope")]},
    {"name": "not-found-no-cache-invalid", "request": req(cache_invalid=False), "script": [r(404, "nope")]},
    {"name": "transient-retry-then-ok", "request": req(),
     "script": [r(503, "busy"), {"error": "无法打开链接：请求超时"}, r(200, ONE)]},
    {"name": "transient-exhausted", "request": req(), "script": [r(502), r(403), r(500, "x")]},
    {"name": "transport-error-exhausted", "request": req(),
     "script": [{"error": "无法打开链接：网络连接失败"}] * 3},
    {"name": "no-response-retry", "request": req(), "script": [{"none": True}, {"none": True}, {"none": True}]},
    {"name": "no-retry-when-not-cache-invalid", "request": req(cache_invalid=False),
     "script": [{"error": "无法打开链接：请求超时"}]},
    {"name": "expiring-no-retry", "request": req(url="https://pt.example/download.php?id=1&t=1&sign=2"),
     "script": [r(503)]},
    {"name": "html-retry-then-invalid", "request": req(),
     "script": [r(200, "<html>login</html>"), r(200, "<html>login</html>"), r(200, "<html>login</html>")]},
    {"name": "confirmation-ok", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(200, ONE)]},
    {"name": "confirmation-redirect", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(303, headers={"Location": "/dl/1.torrent"}), r(200, PACK)]},
    {"name": "confirmation-307-cross-origin", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(307, headers={"Location": "https://cdn.example/dl"})]},
    {"name": "confirmation-no-form", "request": req(),
     "script": [r(200, "<p>下载种子文件</p>")]},
    {"name": "confirmation-post-error", "request": req(),
     "script": [r(200, CONFIRM_HTML), {"error": "无法打开链接：请求超时"}]},
    {"name": "confirmation-post-status", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(500, "x")]},
    {"name": "confirmation-post-none", "request": req(),
     "script": [r(200, CONFIRM_HTML), {"none": True}]},
    {"name": "confirmation-post-empty", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(200)]},
    {"name": "confirmation-post-html", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(200, "<html>still</html>")]},
    {"name": "confirmation-post-magnet", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(200, "magnet:?xt=urn:btih:def")]},
    {"name": "confirmation-post-rate-limit", "request": req(),
     "script": [r(200, CONFIRM_HTML), r(429)]},
    {"name": "throttle-cooldown", "request": req(), "throttle_error": "站点限流：请 30 秒后再试", "script": []},
]


class Port:
    def __init__(self, name, script, log):
        self.name = name
        self.script = list(script)
        self.log = log

    def request(self, *, method, url, cookie, ua, referer, proxies, allow_redirects=True, data=None):
        self.log.append({"method": method, "url": url, "cookie": cookie, "ua": ua, "referer": referer,
                         "proxy": bool(proxies), "follow_redirects": allow_redirects,
                         "data": None if data is None else [[k, v] for k, v in data.items()]})
        if not self.script:
            raise AssertionError(f"{self.name} 脚本响应不足：{self.log}")
        step = self.script.pop(0)
        if "error" in step:
            raise dl.TorrentRequestError(step["error"])
        if step.get("none"):
            return None
        return Resp(step["status"], base64.b64decode(step["content"]), step["headers"], step["text"])


class Cache:
    def __init__(self, store, sets):
        self.store = store
        self.sets = sets

    def get(self, key, region=None):
        assert region == "torrents"
        return self.store.get(key)

    def set(self, key, value, region=None):
        assert region == "torrents"
        self.sets.append(key)
        self.store[key] = value


class Protocol:
    def is_expiring_download_url(self, url):
        return tr.is_expiring_download_url(url)

    def is_torrent_download_confirmation(self, content):
        return idl.is_download_confirmation(content)

    def parse_torrent_download_confirmation(self, text, url):
        return idl.parse_download_confirmation(text, url)


download_cases = []
for scenario in scenarios:
    log, sleeps, waits, defers, invalid, sets = [], [], [], [], [], []
    request = scenario["request"]
    store = {}
    cache = scenario.get("cache")
    if cache:
        key = str(dl.Path(dl.HashUtils.md5(request["url"])).with_suffix(".torrent").as_posix())
        store[key] = base64.b64decode(cache["content"])
    port = Port(scenario["name"], scenario["script"], log)
    dl.configure_torrent_port(port)
    dl.FileCache = lambda store=store, sets=sets: Cache(store, sets)
    dl.get_chain_runtime_config_snapshot = lambda: SimpleNamespace(proxy={"http": "http://proxy.test:3128"})
    dl.get_site_protocol_port = lambda: Protocol()
    dl.is_expiring_download_url = tr.is_expiring_download_url
    dl.site_request_config = lambda url, site_id: {"url": url, "site_id": site_id}

    def wait(site, error=scenario.get("throttle_error")):
        waits.append([site["url"], site["site_id"]])
        if error:
            raise RateLimitExceededException(error)

    dl.wait_for_site_request = wait
    dl.defer_site_request = lambda site, error: defers.append([site["url"], site["site_id"], error])
    dl.time.sleep = lambda seconds: sleeps.append(seconds)
    dl.TorrentHelper.add_invalid = lambda self, url: invalid.append(url)
    cache_path, content, folder, files, error = dl.TorrentHelper().download_torrent(**request)
    if scenario["script"] and port.script:
        raise AssertionError(f"{scenario['name']} 未用完脚本响应")
    download_cases.append({
        "name": scenario["name"], "request": request, "script": scenario["script"],
        "cache": cache, "throttle_error": scenario.get("throttle_error"),
        "requests": log, "sleeps": sleeps, "waits": waits, "defers": defers, "invalid": invalid,
        "cache_sets": sets,
        "result": {
            "cache_path": None if cache_path is None else str(cache_path.as_posix()),
            "magnet": content if isinstance(content, str) else None,
            "content": b64(content) if isinstance(content, bytes) else None,
            "folder": folder, "files": files, "error": error,
        },
    })

print(json.dumps({
    "python_version": ".".join(str(x) for x in sys.version_info[:3]),
    "rules": {
        "parse_cases": parse_cases, "hash_text_cases": hash_text_cases, "identity_cases": identity_cases,
        "expiring_cases": expiring_cases, "cooldown_cases": cooldown_cases, "rate_limit_cases": rate_limit_cases,
        "confirmation_cases": confirmation_cases, "user_agent_cases": ua_cases, "origin_cases": origin_cases,
        "indirect_key_cases": key_cases, "episode_selection_cases": selection_cases, "select_cases": select_cases,
        "episode_file_cases": episode_file_cases, "note_cases": note_cases, "record_ops": record_ops,
        "decision_cases": decision_cases, "target_cases": target_cases,
    },
    "download": {"scenarios": download_cases},
}, ensure_ascii=False, sort_keys=True))
'''


def _export(python_repo: Path) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="mp-torrent-export-") as cfg_dir:
        env = {"PATH": "/usr/bin:/bin", "CONFIG_DIR": cfg_dir, "TZ": "Asia/Shanghai", "PYTHONUTF8": "1"}
        proc = subprocess.run(
            [sys.executable, "-I", "-c", WORKER, str(python_repo)],
            env=env, capture_output=True, text=True, check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"隔离导出失败 (code={proc.returncode}):\nstdout={proc.stdout}\nstderr={proc.stderr}")
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        return json.loads(lines[-1])


def main() -> int:
    parser = argparse.ArgumentParser(description="导出种子获取与解析契约")
    parser.add_argument("--python-repo", required=True, type=Path, help="只读 Python 仓路径")
    parser.add_argument("--output-dir", required=True, type=Path, help="输出目录（如 contracts/torrent）")
    args = parser.parse_args()
    python_repo = args.python_repo.resolve()
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    exported = _export(python_repo)
    git = _git_provenance(python_repo)
    for name, body in (("rules", exported["rules"]), ("download", exported["download"])):
        document = {
            "meta": {
                "corpus": f"torrent/{name}",
                "generator": GENERATOR,
                "schema_version": 1,
                "git": git,
                "python": exported["python_version"],
                "counts": {section: len(items) for section, items in sorted(body.items())},
            },
            **body,
        }
        target = output_dir / f"{name}.json"
        target.write_text(json.dumps(document, ensure_ascii=False, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"已导出 {target}：{document['meta']['counts']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
