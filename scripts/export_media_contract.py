#!/usr/bin/env python3
"""
从 Python 版导出 TMDB 与 Fanart 客户端回放契约（工单 #34）。

一个脚本同时生成 ``contracts/tmdb/`` 与 ``contracts/fanart/``：

    /path/to/MoviePilot/.venv/bin/python scripts/export_media_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts

做法：子进程（``-I -B -X utf8``，临时 ``CONFIG_DIR``）里启动一个本地 mock 代理，把系统代理
``PROXY_HOST`` 指向它。Python 的真实客户端代码（``TmdbApi``、``TheMovieDbModule`` 的名称匹配与
身份消歧、tmdbv3api 各接口、``FanartModule``）照常请求 ``https://api.themoviedb.org`` 与
``https://webservice.fanart.tv``，mock 代理接受 CONNECT 后用自签证书终止 TLS（Python 与 Rust
的 HTTP 客户端默认都不校验证书），按场景脚本返回响应，并记录每个请求。每个响应都带
``Connection: close``，所以每个请求各走一条新隧道，连接失败类场景的 CONNECT 次数是确定的。

驱动的是 Python 的异步入口（``async_*``）：Rust 版只有异步客户端，对应 ``AsyncRequestUtils``。

输出：
- ``tmdb/scenarios.json``：TMDB 接口、匹配计划、详情投影、缓存、限流、重试与错误场景；
- ``tmdb/units.json``：不发请求的纯函数样例（搜索名称准备、名称比较、图片语言回退等）；
- ``fanart/scenarios.json``：Fanart 图片选择、季图片、缓存与错误场景。

素材 ``scripts/fixtures/tmdb_fanart_material.json`` 来自公开接口的少量真实响应与 Python 仓
``tests/fixtures/tmdb_recognize_cassette.json``，已裁剪；录制里的 API Key 一律是假值
``00000000000000000000000000000000``。
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_media_contract.py"
FAKE_KEY = "00000000000000000000000000000000"
TIMEZONE = "Asia/Shanghai"
MATERIAL_PATH = Path(__file__).resolve().parent / "fixtures" / "tmdb_fanart_material.json"

MOVIE_APPEND = "images,credits,alternative_titles,translations,release_dates,external_ids"
TV_APPEND = "images,credits,alternative_titles,translations,content_ratings,external_ids,episode_groups"

# ---------------------------------------------------------------------------
# 子进程：mock 代理与场景执行
# ---------------------------------------------------------------------------

CHILD_CODE = r'''
import asyncio
import datetime
import ipaddress
import json
import logging
import os
import socket
import ssl
import sys
import threading
import time
import traceback
from urllib.parse import parse_qsl

payload = json.loads(sys.stdin.read())
python_repo = payload["python_repo"]
tmp = payload["tmp"]
sys.path.insert(0, python_repo)

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID


def _make_cert():
    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "mock")])
    now = datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(1)
        .not_valid_before(now)
        .not_valid_after(now + datetime.timedelta(days=3650))
        .add_extension(x509.SubjectAlternativeName([
            x509.DNSName("api.themoviedb.org"), x509.DNSName("webservice.fanart.tv"),
            x509.DNSName("tmdb.example.org"), x509.IPAddress(ipaddress.ip_address("127.0.0.1")),
        ]), critical=False)
        .sign(key, hashes.SHA256())
    )
    cert_path = os.path.join(tmp, "mock.crt")
    key_path = os.path.join(tmp, "mock.key")
    with open(cert_path, "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))
    with open(key_path, "wb") as f:
        f.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                  serialization.NoEncryption()))
    return cert_path, key_path


REASONS = {200: "OK", 401: "Unauthorized", 404: "Not Found", 429: "Too Many Requests",
           500: "Internal Server Error", 502: "Bad Gateway", 503: "Service Unavailable"}
RECORDED_HEADERS = ("user-agent", "content-type", "accept")


def _read_head(sock):
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = sock.recv(4096)
        if not chunk:
            return None, b""
        data += chunk
    head, _, rest = data.partition(b"\r\n\r\n")
    return head.decode("latin-1"), rest


class MockProxy:
    """
    CONNECT 代理 + TLS 终止的脚本化 mock 服务。
    """

    def __init__(self, material):
        cert_path, key_path = _make_cert()
        self.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.ctx.load_cert_chain(cert_path, key_path)
        self.ctx.set_alpn_protocols(["http/1.1"])
        self.material = material
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(64)
        self.port = self.sock.getsockname()[1]
        self.lock = threading.Lock()
        self.configure([], 0)
        threading.Thread(target=self._serve, daemon=True).start()

    def configure(self, routes, drop_connects):
        with self.lock:
            self.routes = routes
            self.cursor = [0] * len(routes)
            self.drop_budget = drop_connects
            self.log = []
            self.unmatched = []

    def _serve(self):
        while True:
            conn, _ = self.sock.accept()
            threading.Thread(target=self._handle, args=(conn,), daemon=True).start()

    def _handle(self, conn):
        try:
            self._handle_inner(conn)
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except Exception:
                pass

    def _handle_inner(self, conn):
        head, _ = _read_head(conn)
        if head is None:
            return
        target = head.split("\r\n")[0].split(" ")[1]
        with self.lock:
            drop = self.drop_budget > 0
            if drop:
                self.drop_budget -= 1
                self.log.append({"connect": target, "dropped": True})
        conn.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
        if drop:
            # 读到 ClientHello 后直接断开：TLS 握手失败。
            conn.settimeout(5)
            try:
                conn.recv(4096)
            except Exception:
                pass
            return
        tls = self.ctx.wrap_socket(conn, server_side=True)
        head, rest = _read_head(tls)
        if head is None:
            return
        lines = head.split("\r\n")
        method, raw_target, _ = lines[0].split(" ", 2)
        headers = {}
        for line in lines[1:]:
            name, _, value = line.partition(":")
            headers[name.strip().lower()] = value.strip()
        length = int(headers.get("content-length") or 0)
        body = rest
        while len(body) < length:
            body += tls.recv(4096)
        path, sep, query = raw_target.partition("?")
        entry = {
            "connect": target,
            "method": method,
            "path": path,
            "query": query if sep else None,
            "headers": {k: headers[k] for k in RECORDED_HEADERS if k in headers},
        }
        if body:
            entry["body"] = body.decode("utf-8", "replace")
        response = self._route(target, path, query, entry)
        with self.lock:
            self.log.append(entry)
        self._send(tls, response)
        try:
            tls.unwrap()
        except Exception:
            pass

    def _route(self, target, path, query, entry):
        params = dict(parse_qsl(query, keep_blank_values=True))
        with self.lock:
            for index, route in enumerate(self.routes):
                if route.get("host") and not target.startswith(route["host"] + ":"):
                    continue
                if route["path"] != path:
                    continue
                if any(params.get(k) != v for k, v in (route.get("params") or {}).items()):
                    continue
                responses = route["responses"]
                position = min(self.cursor[index], len(responses) - 1)
                self.cursor[index] += 1
                entry["route"] = index
                entry["response"] = position
                return responses[position]
            self.unmatched.append(f"{target} {path}?{query}")
        entry["route"] = None
        return {"status": 404, "material": "tmdb/not_found"}

    def _send(self, tls, spec):
        status = spec.get("status", 200)
        if "material" in spec:
            group, name = spec["material"].split("/", 1)
            body = json.dumps(self.material[group][name], ensure_ascii=False).encode("utf-8")
            content_type = "application/json;charset=utf-8"
        elif "json" in spec:
            body = json.dumps(spec["json"], ensure_ascii=False).encode("utf-8")
            content_type = "application/json;charset=utf-8"
        else:
            body = spec.get("text", "").encode("utf-8")
            content_type = spec.get("content_type", "text/plain; charset=utf-8")
        head = [f"HTTP/1.1 {status} {REASONS.get(status, 'Status')}",
                f"Content-Type: {content_type}", f"Content-Length: {len(body)}", "Connection: close"]
        for name, value in (spec.get("headers") or {}).items():
            if isinstance(value, dict):
                value = str(int(time.time()) + value["relative"])
            head.append(f"{name}: {value}")
        tls.sendall(("\r\n".join(head) + "\r\n\r\n").encode("latin-1") + body)


proxy = MockProxy(payload["material"])
os.environ["PROXY_HOST"] = f"http://127.0.0.1:{proxy.port}"
os.environ["TMDB_API_KEY"] = payload["fake_key"]
os.environ["FANART_API_KEY"] = payload["fake_key"]

from app.runtime.config import settings  # noqa: E402
from app.runtime.cache import MemoryBackend  # noqa: E402
from app.schemas.types import MediaType  # noqa: E402
from app.domain.context import MediaInfo  # noqa: E402
from app.domain.meta.metabase import MetaBase  # noqa: E402
from app.modules.themoviedb import TheMovieDbModule  # noqa: E402
from app.modules.themoviedb import tmdbapi as tmdbapi_module  # noqa: E402
from app.modules.themoviedb.tmdbapi import TmdbApi  # noqa: E402
from app.modules.themoviedb.tmdbv3api import tmdb as tmdb_base  # noqa: E402
from app.modules.fanart import FanartModule  # noqa: E402

from app.modules import themoviedb as themoviedb_package  # noqa: E402

# 记录匹配链路里每一次简繁转换的输入与输出（调用真实实现，不改变行为），
# 供 Rust 侧在未接入转换库时以查表方式回放。
ZHCONV_CALLS = {}
_real_convert = tmdbapi_module.zhconv_convert


def _recording_convert(text, target):
    value = _real_convert(text, target)
    ZHCONV_CALLS[(text, target)] = value
    return value


tmdbapi_module.zhconv_convert = _recording_convert
themoviedb_package.zhconv_convert = _recording_convert

logging.disable(logging.CRITICAL)
DEFAULTS = {key: getattr(settings, key) for key in (
    "TMDB_API_KEY", "TMDB_LOCALE", "TMDB_API_DOMAIN", "FANART_ENABLE", "FANART_LANG", "FANART_API_KEY",
    "SCRAP_4K_BACKGROUND",
)}


def plain(value):
    """
    把 Python 结果转成可比较的 JSON：枚举取值，元组转列表。
    """
    if isinstance(value, MediaType):
        return value.value
    if isinstance(value, dict):
        return {str(k): plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [plain(v) for v in value]
    return value


def media_type(value):
    return None if value is None else MediaType(value)


def make_meta(spec):
    meta = MetaBase("")
    meta.type = MediaType(spec.get("type", "未知"))
    meta.cn_name = spec.get("cn_name")
    meta.en_name = spec.get("en_name")
    meta.year = spec.get("year")
    meta.begin_season = spec.get("begin_season")
    return meta


def make_mediainfo(spec):
    info = MediaInfo()
    info.type = MediaType(spec["type"]) if spec.get("type") else None
    info.title = spec.get("title")
    info.year = spec.get("year")
    info.tmdb_id = spec.get("tmdb_id")
    info.tvdb_id = spec.get("tvdb_id")
    for attr in ("poster_path", "backdrop_path", "logo_path"):
        if spec.get(attr):
            setattr(info, attr, spec[attr])
    return info


def mediainfo_images(info):
    return {attr: getattr(info, attr) for attr in ("poster_path", "backdrop_path", "logo_path", "logo_language")}


def apply_settings(overrides):
    for key, value in DEFAULTS.items():
        setattr(settings, key, value)
    for key, value in (overrides or {}).items():
        setattr(settings, key, value)


async def run_call(call, apis):
    kind = call["target"]
    kwargs = dict(call.get("kwargs") or {})
    for key in ("mtype",):
        if key in kwargs:
            kwargs[key] = media_type(kwargs[key])
    if kind == "api":
        api = apis.setdefault(call.get("language"), TmdbApi(language=call.get("language")))
        return await getattr(api, call["method"])(**kwargs)
    if kind == "raw":
        api = apis.setdefault(call.get("language"), TmdbApi(language=call.get("language")))
        return await getattr(getattr(api, call["object"]), call["method"])(*call.get("args", []), **kwargs)
    if kind == "module":
        module = TheMovieDbModule()
        module.tmdb = apis.setdefault(call.get("language"), TmdbApi(language=call.get("language")))
        if kwargs.get("meta") is not None:
            kwargs["meta"] = make_meta(kwargs["meta"])
        return await getattr(module, call["method"])(**kwargs)
    if kind == "fanart_settings":
        for key, value in call["settings"].items():
            setattr(settings, key, value)
        return None
    if kind == "fanart":
        module = FanartModule()
        info = make_mediainfo(call["media"])
        if call["method"] == "async_obtain_images":
            result = await module.async_obtain_images(info)
            return None if result is None else mediainfo_images(result)
        languages = {}
        images = await module._FanartModule__async_obtain_fanart_images(
            mediainfo=info, season=call.get("season"), image_languages=languages)
        return {"images": images, "languages": languages}
    raise ValueError(kind)


async def run_scenario(scenario):
    apply_settings(scenario.get("settings"))
    MemoryBackend._region_caches.clear()
    proxy.configure(scenario.get("routes") or [], scenario.get("drop_connects", 0))
    apis = {}
    results = []
    for call in scenario["calls"]:
        try:
            value = await run_call(call, apis)
            results.append({"value": plain(value)})
        except Exception as err:
            results.append({"raises": type(err).__name__, "message": str(err)})
    with proxy.lock:
        log = list(proxy.log)
        unmatched = list(proxy.unmatched)
    if unmatched and not scenario.get("allow_unmatched"):
        raise SystemExit(f"场景 {scenario['name']} 有未匹配的请求：{unmatched}")
    return {"requests": log, "results": results}


def run_units(units):
    out = {}
    out["prepare_search_names"] = [
        {"meta": spec, "names": TheMovieDbModule._prepare_search_names(make_meta(spec))}
        for spec in units["prepare_search_names"]
    ]
    compare = TmdbApi._TmdbApi__compare_names
    out["compare_names"] = [
        {"file_name": a, "tmdb_names": b, "matched": compare(a, b)} for a, b in units["compare_names"]
    ]
    out["include_image_language"] = [
        {"tmdb_locale": locale, "original_language": original,
         "value": (setattr(settings, "TMDB_LOCALE", locale), TmdbApi._build_include_image_language(original))[1]}
        for locale, original in units["include_image_language"]
    ]
    apply_settings({})
    out["normalize_imdb_id"] = [
        {"input": value, "value": TmdbApi._normalize_imdb_id(value)} for value in units["normalize_imdb_id"]
    ]
    out["year_range"] = [
        {"year": year, "value": TmdbApi._generate_year_range(year)} for year in units["year_range"]
    ]
    out["match_plan"] = [
        {"input": spec, "steps": [{"target": step.target.value, "year": step.year} for step in
                                  TmdbApi._build_match_plan(MediaType(spec["mtype"]), spec.get("year"),
                                                            spec.get("season_year"), spec.get("season_number"))]}
        for spec in units["match_plan"]
    ]
    out["module_match_plan"] = []
    for spec in units["module_match_plan"]:
        steps = TheMovieDbModule._build_match_plan(spec["name"], make_meta(spec["meta"]))
        out["module_match_plan"].append({
            "input": spec,
            "steps": [plain(TheMovieDbModule._match_kwargs(step, [{"order": 1}])) | {"multi": step.multi}
                      for step in steps],
        })
    out["invalid_json_message"] = []
    for spec in units["invalid_json_message"]:
        class _Resp:
            status_code = spec.get("status")
            headers = spec.get("headers") or {}
            text = spec.get("text")
        err = UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid") if spec.get("encoding_error") else ValueError("x")
        out["invalid_json_message"].append(
            {"input": spec, "message": tmdb_base.TMDb._build_invalid_json_message(_Resp(), err)})
    out["validate_json_message"] = []
    for value in units["validate_json_message"]:
        try:
            tmdb_base.TMDb._validate_json_response(value)
            message = None
        except Exception as err:
            message = str(err)
        out["validate_json_message"].append({"input": value, "message": message})
    for text in units["zhconv_samples"]:
        _recording_convert(text, "zh-hans")
    out["zhconv"] = [{"text": text, "target": target, "value": value}
                     for (text, target), value in sorted(ZHCONV_CALLS.items())]
    out["constants"] = {
        "retry_backoff_seconds": tmdb_base.RETRY_BACKOFF_SECONDS,
        "request_timeout_seconds": TmdbApi().tmdb._timeout,
        "cache_maxsize": settings.CONF.tmdb,
        "cache_ttl": settings.CONF.meta,
        "empty_result_cache_ttl": settings.EMPTY_RESULT_CACHE_TTL,
        "fanart_cache_maxsize": settings.CONF.fanart,
        "normal_user_agent": settings.NORMAL_USER_AGENT,
    }
    return out


async def main():
    out = {"tmdb": [], "fanart": []}
    for group in ("tmdb", "fanart"):
        for scenario in payload["scenarios"][group]:
            out[group].append(await run_scenario(scenario))
    out["units"] = run_units(payload["units"])
    out["python"] = ".".join(map(str, sys.version_info[:3]))
    return out


result = asyncio.run(main())
sys.stdout = sys.__stdout__
print(json.dumps(result, ensure_ascii=True))
'''

# ---------------------------------------------------------------------------
# 场景构造辅助
# ---------------------------------------------------------------------------


def _material() -> dict[str, Any]:
    return json.loads(MATERIAL_PATH.read_text(encoding="utf-8"))


MATERIAL = _material()
TM = MATERIAL["tmdb"]


def ok(name: str, **extra: Any) -> dict[str, Any]:
    """引用素材的 200 响应。"""
    return {"status": 200, "material": f"tmdb/{name}", **extra}


def js(body: Any, status: int = 200, **extra: Any) -> dict[str, Any]:
    """内联 JSON 响应。"""
    return {"status": status, "json": body, **extra}


NOT_FOUND = {"status": 404, "material": "tmdb/not_found"}
INVALID_KEY = {"status": 401, "material": "tmdb/invalid_api_key"}
HTML_502 = {"status": 502, "text": "<html><head><title>502 Bad Gateway</title></head><body>bad gateway</body></html>",
            "content_type": "text/html"}


def page(results: list[dict[str, Any]]) -> dict[str, Any]:
    return {"page": 1, "results": results, "total_pages": 1 if results else 0, "total_results": len(results)}


EMPTY_PAGE = js(page([]))


def route(path: str, *responses: dict[str, Any], params: dict[str, str] | None = None,
          host: str | None = None) -> dict[str, Any]:
    entry: dict[str, Any] = {"path": path, "responses": list(responses)}
    if params:
        entry["params"] = params
    if host:
        entry["host"] = host
    return entry


def movie_details(tmdbid: int, *responses: dict[str, Any]) -> dict[str, Any]:
    return route(f"/3/movie/{tmdbid}", *responses, params={"append_to_response": MOVIE_APPEND})


def tv_details(tmdbid: int, *responses: dict[str, Any]) -> dict[str, Any]:
    return route(f"/3/tv/{tmdbid}", *responses, params={"append_to_response": TV_APPEND})


def api(method: str, language: str | None = None, **kwargs: Any) -> dict[str, Any]:
    call: dict[str, Any] = {"target": "api", "method": method, "kwargs": kwargs}
    if language:
        call["language"] = language
    return call


def raw(obj: str, method: str, *args: Any, **kwargs: Any) -> dict[str, Any]:
    return {"target": "raw", "object": obj, "method": method, "args": list(args), "kwargs": kwargs}


def module(method: str, **kwargs: Any) -> dict[str, Any]:
    return {"target": "module", "method": method, "kwargs": kwargs}


def scenario(name: str, description: str, calls: list[dict[str, Any]], routes: list[dict[str, Any]] | None = None,
             **extra: Any) -> dict[str, Any]:
    return {"name": name, "description": description, "calls": calls, "routes": routes or [], **extra}


def search_item(source: str, index: int, **overrides: Any) -> dict[str, Any]:
    item = copy.deepcopy(TM[source]["results"][index])
    item.update(overrides)
    return item


def without(source: dict[str, Any], *keys: str) -> dict[str, Any]:
    item = copy.deepcopy(source)
    for key in keys:
        item.pop(key, None)
    return item


FIGHT_CLUB = TM["search_movie_fight_club"]["results"]
SHINGEKI = TM["search_tv_shingeki"]["results"]
MOVIE = "电影"
TV = "电视剧"

# ---------------------------------------------------------------------------
# TMDB 场景
# ---------------------------------------------------------------------------


def tmdb_match_scenarios() -> list[dict[str, Any]]:
    out = []
    search_movie = "/3/search/movie"
    search_tv = "/3/search/tv"
    no_1999 = [r for r in FIGHT_CLUB if not (r.get("release_date") or "").startswith("1999")]
    out.append(scenario(
        "match_movie_direct_title_with_year",
        "电影带年份：首轮按年份搜索，按年份过滤后原标题直达命中，不查详情。",
        [api("async_match", name="Fight Club", mtype=MOVIE, year="1999")],
        [route(search_movie, ok("search_movie_fight_club"), params={"query": "Fight Club", "year": "1999"})],
    ))
    out.append(scenario(
        "match_movie_year_tolerance",
        "电影年份容差：按 年份、年份+1、年份-1 顺序搜索，前两轮过滤后无候选（确认空），第三轮命中。",
        [api("async_match", name="Fight Club", mtype=MOVIE, year="2000")],
        [route(search_movie, js(page(no_1999)), params={"year": "2000"}),
         route(search_movie, EMPTY_PAGE, params={"year": "2001"}),
         route(search_movie, ok("search_movie_fight_club"), params={"year": "1999"})],
    ))
    out.append(scenario(
        "match_movie_no_year_prefers_latest",
        "电影无年份：只搜一轮；候选按上映日期倒序，取第一个标题相符的（2023 年同名作品排在 1999 年之前）。",
        [api("async_match", name="fight club", mtype=MOVIE)],
        [route(search_movie, ok("search_movie_fight_club"), params={"query": "fight club"})],
    ))
    out.append(scenario(
        "match_movie_alias_via_details",
        "标题不直达：对年份相符的候选逐个查详情，用别名/译名（alternative_titles、translations）匹配，返回投影后的详情。",
        [api("async_match", name="搏击会", mtype=MOVIE, year="1999")],
        [route(search_movie, ok("search_movie_fight_club"), params={"year": "1999"}),
         movie_details(550, ok("movie_550"))],
    ))
    out.append(scenario(
        "match_movie_alias_miss_all_years",
        "别名也不匹配：三轮年份都确认无结果，返回空字典。",
        [api("async_match", name="不存在的片名", mtype=MOVIE, year="1999")],
        [route(search_movie, ok("search_movie_fight_club"), params={"year": "1999"}),
         route(search_movie, EMPTY_PAGE, params={"year": "2000"}),
         route(search_movie, EMPTY_PAGE, params={"year": "1998"}),
         movie_details(550, ok("movie_550"))],
    ))
    alias_candidates = [
        search_item("search_movie_fight_club", 0, id=990001, title="候选甲", original_title="Candidate A",
                    release_date="1999-12-01"),
        search_item("search_movie_fight_club", 0, title="候选乙", original_title="Candidate B"),
    ]
    out.append(scenario(
        "match_movie_alias_detail_error_skips_candidate",
        "别名候选详情返回 404（业务失败，详情为空）：跳过该候选，继续下一个候选并命中。",
        [api("async_match", name="搏击会", mtype=MOVIE, year="1999")],
        [route(search_movie, js(page(alias_candidates)), params={"year": "1999"}),
         movie_details(990001, NOT_FOUND),
         movie_details(550, ok("movie_550"))],
    ))
    no_id = without(search_item("search_movie_fight_club", 0, title="无标识", original_title="No Id"), "id")
    out.append(scenario(
        "match_movie_candidate_without_id_skipped",
        "候选缺少整数 id 时不能查详情，直接跳过；其他候选都不匹配时本轮确认空。",
        [api("async_match", name="搏击会", mtype=MOVIE)],
        [route(search_movie, js(page([no_id, search_item("search_movie_fight_club", 0, id="550")])),
               params={"query": "搏击会"})],
    ))
    out.append(scenario(
        "match_movie_last_step_empty_wins",
        "首轮搜索出错（返回 None）不会短路，后续轮次继续；最终结果取最后一轮的值（确认空 → {}）。",
        [api("async_match", name="Fight Club", mtype=MOVIE, year="2000")],
        [route(search_movie, INVALID_KEY, params={"year": "2000"}),
         route(search_movie, EMPTY_PAGE, params={"year": "2001"}),
         route(search_movie, EMPTY_PAGE, params={"year": "1999"})],
    ))
    out.append(scenario(
        "match_movie_last_step_error_wins",
        "最后一轮搜索出错时结果为 None（即使前面轮次确认空）。",
        [api("async_match", name="Fight Club", mtype=MOVIE, year="2000")],
        [route(search_movie, EMPTY_PAGE, params={"year": "2000"}),
         route(search_movie, EMPTY_PAGE, params={"year": "2001"}),
         route(search_movie, HTML_502, params={"year": "1999"})],
    ))
    zero = [search_item("search_movie_fight_club", 1, id=990002, title="Fight Club Zero",
                        original_title="Fight Club Zero", release_date=""),
            search_item("search_movie_fight_club", 1)]
    out.append(scenario(
        "match_movie_empty_date_excluded_by_year",
        "按年份过滤时上映日期为空的候选被排除（三轮都确认空）；不带年份时同一候选可直达。",
        [api("async_match", name="Fight Club Zero", mtype=MOVIE, year="1999"),
         api("async_match", name="Fight Club Zero", mtype=MOVIE)],
        [route(search_movie, js(page(zero)))],
    ))
    spider = [
        search_item("search_movie_fight_club", 0, id=634649, title="蜘蛛侠：英雄无归", original_title="Spider-Man: No Way Home",
                    release_date="2021-12-15"),
    ]
    out.append(scenario(
        "match_movie_name_normalization",
        "名称比较忽略大小写、标点、空白和零宽字符（Spider-Man: No Way Home ≈ spider man no​way home）。",
        [api("async_match", name="spider man no​way  home", mtype=MOVIE, year="2021")],
        [route(search_movie, js(page(spider)), params={"year": "2021"})],
    ))
    out.append(scenario(
        "match_empty_name",
        "名称为空直接返回 None，不发请求。",
        [api("async_match", name="", mtype=MOVIE, year="2021")],
    ))
    # 剧集：季年份
    out.append(scenario(
        "match_tv_season_direct",
        "剧集带季年份与季号：先不带年份搜索剧集，标题相符且首播年份等于季年份的候选直达。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2013", season_year="2013", season_number=1)],
        [route(search_tv, ok("search_tv_shingeki"), params={"query": "进击的巨人"})],
    ))
    out.append(scenario(
        "match_tv_season_year_via_seasons",
        "季年份不等于首播年份：按首播日期倒序逐个查详情，标题或别名相符且详情中目标季的播出年份相符时命中。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2017", season_year="2017", season_number=2)],
        [route(search_tv, ok("search_tv_shingeki")),
         tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND), tv_details(65242, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, ok("tv_1429"))],
    ))
    groups_2018 = copy.deepcopy(TM["episode_group_645589ac"]["groups"])
    for group in groups_2018:
        if group["order"] == 2:
            group["episodes"][0]["air_date"] = "2018-07-23"
    out.append(scenario(
        "match_tv_season_group_seasons_override",
        "提供剧集组季集时以剧集组首集播出年份判断季年份（忽略详情里的 seasons）：剧集组第 2 季为 2018 年时按 2018 命中。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2018", season_year="2018", season_number=2,
             group_seasons=groups_2018)],
        [route(search_tv, ok("search_tv_shingeki"), params={"query": "进击的巨人"}),
         tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND), tv_details(65242, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, ok("tv_1429"))],
    ))
    out.append(scenario(
        "match_tv_season_group_mismatch_falls_back_to_name",
        "剧集组季年份不符时季匹配失败，转入按名称与年份范围的剧集搜索（2017、2018、2016），均确认空。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2017", season_year="2017", season_number=2,
             group_seasons=groups_2018)],
        [route(search_tv, EMPTY_PAGE, params={"first_air_date_year": "2017"}),
         route(search_tv, EMPTY_PAGE, params={"first_air_date_year": "2018"}),
         route(search_tv, EMPTY_PAGE, params={"first_air_date_year": "2016"}),
         route(search_tv, ok("search_tv_shingeki"), params={"query": "进击的巨人"}),
         tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND), tv_details(65242, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, ok("tv_1429"))],
    ))
    out.append(scenario(
        "match_tv_season_then_name_year",
        "季匹配无候选（搜索确认空）后按名称+年份搜索剧集，按首播年份过滤后标题直达。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2013", season_year="2013", season_number=1)],
        [route(search_tv, ok("search_tv_shingeki"), params={"first_air_date_year": "2013"}),
         route(search_tv, EMPTY_PAGE, params={"query": "进击的巨人"})],
    ))
    out.append(scenario(
        "match_tv_season_number_without_season_year",
        "只有季号没有季年份时不走季匹配，直接按名称+年份搜索。",
        [api("async_match", name="进击的巨人", mtype=TV, year="2013", season_number=1)],
        [route(search_tv, ok("search_tv_shingeki"), params={"first_air_date_year": "2013"})],
    ))
    out.append(scenario(
        "match_tv_soft_year_direct",
        "软年份：不按年份过滤搜索结果，年份相符的候选排前，从中标题直达。",
        [api("async_match", name="进击的巨人", mtype=TV, soft_year="2013")],
        [route(search_tv, ok("search_tv_shingeki"), params={"query": "进击的巨人"})],
    ))
    nameless_1429 = copy.deepcopy(TM["tv_1429"])
    nameless_1429["alternative_titles"] = {"results": []}
    nameless_1429["translations"] = {"translations": []}
    out.append(scenario(
        "match_tv_soft_year_demoted",
        "软年份不符的标题直达候选降级：先对软年份排序后的候选逐个查详情找别名，都不匹配时才返回降级候选。",
        [api("async_match", name="进击的巨人", mtype=TV, soft_year="2015")],
        [route(search_tv, ok("search_tv_shingeki"), params={"query": "进击的巨人"}),
         tv_details(65242, NOT_FOUND), tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, js(nameless_1429))],
    ))
    out.append(scenario(
        "match_tv_soft_year_alias_beats_demoted",
        "软年份不符但候选详情的别名相符时按别名命中（返回详情），优先于降级候选。",
        [api("async_match", name="Attack on Titan", mtype=TV, soft_year="2015")],
        [route(search_tv, ok("search_tv_shingeki")),
         tv_details(65242, NOT_FOUND), tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, ok("tv_1429"))],
    ))
    # 多类型
    multi_mixed = [
        {"adult": False, "gender": 2, "id": 4146920, "known_for": [], "known_for_department": "Acting",
         "media_type": "person", "name": "Attack Person", "original_name": "Attack Person", "popularity": 0.1,
         "profile_path": None},
        search_item("search_tv_shingeki", 0, media_type="tv"),
        dict(copy.deepcopy(TM["search_movie_fight_club"]["results"][0]), media_type="movie"),
    ]
    out.append(scenario(
        "match_multi_direct_movie_first",
        "混合搜索：电影排在剧集前、同类按日期倒序，取第一个标题相符的候选，媒体类型转为枚举。",
        [api("async_match_multi", name="沙丘")],
        [route("/3/search/multi", ok("search_multi_dune"), params={"query": "沙丘"})],
    ))
    out.append(scenario(
        "match_multi_alias_skips_person",
        "混合搜索无直达：人物候选跳过，电影与剧集候选按类型查详情，别名相符的剧集命中。",
        [api("async_match_multi", name="Attack on Titan")],
        [route("/3/search/multi", js(page(multi_mixed))),
         movie_details(550, ok("movie_550")), tv_details(1429, ok("tv_1429"))],
    ))
    out.append(scenario(
        "match_multi_empty",
        "混合搜索无结果：返回空字典。",
        [api("async_match_multi", name="无结果")],
        [route("/3/search/multi", EMPTY_PAGE)],
    ))
    out.append(scenario(
        "match_multi_error",
        "混合搜索返回非 JSON：返回 None。",
        [api("async_match_multi", name="出错")],
        [route("/3/search/multi", HTML_502)],
    ))
    # IMDb
    find = "/3/find/tt0137523"
    out.append(scenario(
        "imdb_movie",
        "限定电影：只采信 movie_results，按 TMDB 标识查电影详情。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523", mtype=MOVIE)],
        [route(find, ok("find_imdb_tt0137523"), params={"external_source": "imdb_id"}),
         movie_details(550, ok("movie_550"))],
    ))
    out.append(scenario(
        "imdb_ambiguous_without_season",
        "未限定类型且电影、剧集同时命中、没有季号：无法判断，返回 None，不查详情。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523")],
        [route(find, ok("find_imdb_tt0137523"))],
    ))
    both = {"movie_results": [{"id": 550, "media_type": "movie"}], "person_results": [],
            "tv_results": [{"id": 1396, "media_type": "tv"}], "tv_episode_results": [], "tv_season_results": []}
    out.append(scenario(
        "imdb_ambiguous_with_season_prefers_tv",
        "未限定类型且同时命中，提供季号时偏向剧集，详情附加季号（新字典）。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523", season_number=1)],
        [route(find, js(both)), tv_details(1396, ok("tv_1396"))],
    ))
    season_only = {"movie_results": [], "person_results": [], "tv_results": [],
                   "tv_episode_results": [], "tv_season_results": [{"id": 3572, "show_id": 1396, "season_number": 2}]}
    out.append(scenario(
        "imdb_tv_season_results",
        "限定剧集：tv_results 为空时回退 tv_season_results，取 show_id 与条目季号。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523", mtype=TV)],
        [route(find, js(season_only)), tv_details(1396, ok("tv_1396"))],
    ))
    episode_only = {"movie_results": [], "person_results": [], "tv_results": [], "tv_season_results": [],
                    "tv_episode_results": [{"id": 62085, "show_id": 1396, "season_number": 1, "episode_number": 1}]}
    out.append(scenario(
        "imdb_tv_episode_results_explicit_season",
        "回退 tv_episode_results；调用方显式季号 0（特别篇）优先于条目季号。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523", season_number=0)],
        [route(find, js(episode_only)), tv_details(1396, ok("tv_1396"))],
    ))
    out.append(scenario(
        "imdb_normalized_tv_only",
        "IMDb 标识去空白并转小写；只有剧集命中时取剧集。",
        [api("async_match_by_imdb_id", imdb_id="  TT0903747 ")],
        [route("/3/find/tt0903747", ok("find_imdb_tt0903747")), tv_details(1396, ok("tv_1396"))],
    ))
    out.append(scenario(
        "imdb_invalid_or_unsupported",
        "格式无效的标识、合集类型都直接返回 None，不发请求。",
        [api("async_match_by_imdb_id", imdb_id="nm0000093"),
         api("async_match_by_imdb_id", imdb_id="tt0137523", mtype="系列")],
    ))
    out.append(scenario(
        "imdb_find_error",
        "外部标识查询失败（无效 Key）：返回 None。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523", mtype=MOVIE)],
        [route(find, INVALID_KEY)],
    ))
    bad_ids = {"movie_results": [{"id": 0}, {"id": True}, {"id": "550"}, "x", {"id": 550}],
               "person_results": [], "tv_results": [], "tv_episode_results": [], "tv_season_results": []}
    out.append(scenario(
        "imdb_skips_invalid_ids",
        "结果分组中 0、布尔值、字符串与非对象条目都不算有效标识，取第一个正整数标识。",
        [api("async_match_by_imdb_id", imdb_id="tt0137523")],
        [route(find, js(bad_ids)), movie_details(550, ok("movie_550"))],
    ))
    return out


def tmdb_info_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "info_movie_projection",
        "电影详情投影：genre_ids、names（别名与译名去重）、content_rating（CN 优先其次 US）、en/hk/tw/sg 标题。",
        [api("async_get_info", mtype=MOVIE, tmdbid=550)],
        [movie_details(550, ok("movie_550"))],
    ))
    out.append(scenario(
        "info_movie_original_language_not_en",
        "原始语言不是英语：en_title 取 US 译名。",
        [api("async_get_info", mtype=MOVIE, tmdbid=23155)],
        [movie_details(23155, ok("movie_23155"))],
    ))
    english_550 = copy.deepcopy(TM["movie_550"])
    english_550["title"] = "Fight Club"
    english_550["alternative_titles"]["titles"].insert(0, {"iso_3166_1": "CN", "title": "鬥陣俱樂部", "type": ""})
    out.append(scenario(
        "info_cn_title_from_alternative",
        "中文语言下标题不含中文：取第一个已是简体的 CN 别名替换标题（繁体别名跳过）。",
        [api("async_get_info", mtype=MOVIE, tmdbid=550)],
        [movie_details(550, js(english_550))],
    ))
    english_1396 = copy.deepcopy(TM["tv_1396"])
    english_1396["name"] = "Breaking Bad"
    out.append(scenario(
        "info_cn_title_from_sg_translation",
        "没有可用 CN 别名时，取新加坡译名（含中文）替换剧集名称。",
        [api("async_get_info", mtype=TV, tmdbid=1396)],
        [tv_details(1396, js(english_1396))],
    ))
    out.append(scenario(
        "info_language_en_us",
        "指定 en-US 语言：请求带 language=en-US，且不做中文标题替换。",
        [api("async_get_info", language="en-US", mtype=TV, tmdbid=1396)],
        [route("/3/tv/1396", js(english_1396), params={"append_to_response": TV_APPEND, "language": "en-US"})],
    ))
    out.append(scenario(
        "info_unknown_type_ambiguous",
        "未指定类型：先查剧集再查电影，两者都存在时无法判断，返回 None。",
        [api("async_get_info", mtype=None, tmdbid=23155)],
        [tv_details(23155, ok("tv_23155")), movie_details(23155, ok("movie_23155"))],
    ))
    out.append(scenario(
        "info_unknown_type_movie_only",
        "未指定类型：剧集 404、电影存在时返回电影。",
        [api("async_get_info", mtype=None, tmdbid=496891)],
        [tv_details(496891, NOT_FOUND), movie_details(496891, ok("movie_496891"))],
    ))
    out.append(scenario(
        "info_unknown_type_none",
        "未指定类型：两者都 404 时返回 None。",
        [api("async_get_info", mtype=None, tmdbid=938416)],
        [tv_details(938416, NOT_FOUND), movie_details(938416, NOT_FOUND)],
    ))
    out.append(scenario(
        "info_tv_content_rating",
        "剧集详情投影：content_ratings 评级、names 取 alternative_titles.results 与译名 name。",
        [api("async_get_info", mtype=TV, tmdbid=1429)],
        [tv_details(1429, ok("tv_1429"))],
    ))
    out.append(scenario(
        "info_connection_error_swallowed",
        "连接失败（隧道内 TLS 握手被断开，含 TLS 1.2 回退与 2 秒后的一次重试）：默认返回 None。",
        [api("async_get_info", mtype=MOVIE, tmdbid=550)],
        drop_connects=99,
    ))
    out.append(scenario(
        "info_connection_error_raised",
        "连接失败且 raise_on_connection_error=True：抛出 TMDbConnectionError。",
        [api("async_get_info", mtype=MOVIE, tmdbid=550, raise_on_connection_error=True)],
        drop_connects=99,
    ))
    return out


def tmdb_endpoint_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "search_multiis_filters_person",
        "混合搜索列表：去掉人物，media_type 转为枚举。",
        [api("async_search_multiis", title="沙丘")],
        [route("/3/search/multi", ok("search_multi_dune"))],
    ))
    out.append(scenario(
        "search_movies_and_tvs_with_year",
        "电影搜索带 year，剧集搜索带 first_air_date_year；空标题不发请求。",
        [api("async_search_movies", title="Fight Club", year="1999"),
         api("async_search_tvs", title="进击的巨人", year="2013"),
         api("async_search_movies", title="", year="1999")],
        [route("/3/search/movie", ok("search_movie_fight_club")), route("/3/search/tv", ok("search_tv_shingeki"))],
    ))
    out.append(scenario(
        "search_persons_and_collections",
        "人物搜索原样返回；合集搜索补 media_type=合集 与 collection_id。",
        [api("async_search_persons", name="Brad Pitt"), api("async_search_collections", name="沙丘")],
        [route("/3/search/person", ok("search_person_brad_pitt")),
         route("/3/search/collection", ok("search_collection_dune"))],
    ))
    out.append(scenario(
        "search_quotes_term",
        "关键词按 urllib.parse.quote（safe='/'）编码。",
        [api("async_search_movies", title="Tom & Jerry/阿凡达 ~x+y?", year=None)],
        [route("/3/search/movie", EMPTY_PAGE)],
    ))
    out.append(scenario(
        "search_error_invalid_key",
        "搜索列表接口不吞异常：401 业务失败抛 TMDbException(status_message)。",
        [api("async_search_movies", title="Fight Club", year="1999")],
        [route("/3/search/movie", INVALID_KEY)],
    ))
    out.append(scenario(
        "search_error_non_json",
        "响应不是 JSON：异常信息含状态码、Content-Type 与正文预览。",
        [api("async_search_tvs", title="进击的巨人", year=None)],
        [route("/3/search/tv", HTML_502)],
    ))
    out.append(scenario(
        "search_error_scalar_json",
        "响应是 JSON 标量：异常信息说明期望对象或数组。",
        [api("async_search_persons", name="x")],
        [route("/3/search/person", {"status": 200, "json": "maintenance"})],
    ))
    out.append(scenario(
        "search_error_errors_field",
        "响应含 errors 字段：以其原值构造异常。",
        [api("async_search_collections", name="x")],
        [route("/3/search/collection", js({"errors": ["query must be provided"]}, status=422))],
    ))
    out.append(scenario(
        "search_results_missing",
        "响应缺少 results 字段：按空列表处理。",
        [api("async_search_multiis", title="x")],
        [route("/3/search/multi", js({"page": 1}))],
    ))
    out.append(scenario(
        "collection_details",
        "合集详情返回 parts；出错时返回空列表；标识为 0 不发请求。",
        [api("async_get_collection", collection_id=10), api("async_get_collection", collection_id=11),
         api("async_get_collection", collection_id=0)],
        [route("/3/collection/10", ok("collection_10")), route("/3/collection/11", NOT_FOUND)],
    ))
    out.append(scenario(
        "season_and_episode_details",
        "季详情与集详情（各自默认 append_to_response）；出错时返回空字典。",
        [api("async_get_tv_season_detail", tmdbid=1396, season=1),
         api("async_get_tv_episode_detail", tmdbid=1396, season=1, episode=1),
         api("async_get_tv_season_detail", tmdbid=1396, season=9),
         api("async_get_tv_episode_detail", tmdbid=1396, season=1, episode=99)],
        [route("/3/tv/1396/season/1", ok("tv_1396_season_1")),
         route("/3/tv/1396/season/1/episode/1", ok("tv_1396_s1e1")),
         route("/3/tv/1396/season/9", NOT_FOUND), route("/3/tv/1396/season/1/episode/99", NOT_FOUND)],
    ))
    out.append(scenario(
        "images_language_fallback",
        "图片接口：include_image_language 为 TMDB_LOCALE 与界面语言的基础语言、en、null、原始语言去重。",
        [api("async_get_movie_images", tmdbid=550, original_language="en"),
         api("async_get_tv_images", tmdbid=1429, original_language="ja"),
         api("async_get_movie_images", tmdbid=551)],
        [route("/3/movie/550/images", ok("movie_550_images")), route("/3/tv/1429/images", js({"backdrops": [], "id": 1429, "logos": [], "posters": []})),
         route("/3/movie/551/images", NOT_FOUND)],
    ))
    out.append(scenario(
        "similar_and_recommendations",
        "相似与推荐（page=1，取 results）；出错时返回空列表。",
        [api("async_get_movie_similar", tmdbid=550), api("async_get_tv_recommend", tmdbid=1396),
         api("async_get_tv_similar", tmdbid=1396), api("async_get_movie_recommend", tmdbid=550)],
        [route("/3/movie/550/similar", ok("movie_550_similar")),
         route("/3/tv/1396/recommendations", ok("tv_1396_recommendations")),
         route("/3/tv/1396/similar", NOT_FOUND), route("/3/movie/550/recommendations", HTML_502)],
    ))
    out.append(scenario(
        "credits_local_paging",
        "演员表只取 cast，在本地按 page/count 切片；空 cast 返回空列表。",
        [api("async_get_movie_credits", tmdbid=550), api("async_get_movie_credits", tmdbid=550, page=2, count=2),
         api("async_get_tv_credits", tmdbid=1396, page=1, count=1), api("async_get_tv_credits", tmdbid=1397)],
        [route("/3/movie/550/credits", js(TM["movie_550"]["credits"] | {"id": 550})),
         route("/3/tv/1396/credits", js(TM["tv_1396"]["credits"] | {"id": 1396})),
         route("/3/tv/1397/credits", js({"cast": [], "crew": [], "id": 1397}))],
    ))
    out.append(scenario(
        "episode_group_seasons",
        "剧集组：保留分组顺序，每组集号从 1 重新编号；按 order 取某季，找不到返回空字典。",
        [api("async_get_tv_group_seasons", group_id="645589ac5b4fed0185ce7d2b"),
         api("async_get_tv_group_detail", group_id="645589ac5b4fed0185ce7d2b", season=0),
         api("async_get_tv_group_detail", group_id="645589ac5b4fed0185ce7d2b", season=9),
         api("async_get_tv_group_seasons", group_id="missing")],
        [route("/3/tv/episode_group/645589ac5b4fed0185ce7d2b", ok("episode_group_645589ac")),
         route("/3/tv/episode_group/missing", NOT_FOUND)],
    ))
    out.append(scenario(
        "person_detail_and_credits",
        "人物详情；参演作品合并电影与剧集 cast，按日期倒序后本地分页。",
        [api("async_get_person_detail", person_id=287), api("async_get_person_credits", person_id=287),
         api("async_get_person_credits", person_id=287, page=2, count=3), api("async_get_person_detail", person_id=288)],
        [route("/3/person/287", ok("person_287"), params={"append_to_response": "videos,images"}),
         route("/3/person/287/movie_credits", ok("person_287_movie_credits")),
         route("/3/person/287/tv_credits", ok("person_287_tv_credits")),
         route("/3/person/288", NOT_FOUND)],
    ))
    out.append(scenario(
        "raw_endpoints",
        "tmdbv3api 原始接口：关键词（取 keywords）、别名（取 titles/results）、译名、外部标识、发行日期、按 TVDB 标识查找（含 / 转义）。",
        [raw("movie", "async_keywords", 550), raw("movie", "async_alternative_titles", 550),
         raw("movie", "async_alternative_titles", 550, country="CN"), raw("tv", "async_translations", 1396),
         raw("movie", "async_external_ids", 550), raw("tv", "async_external_ids", 1396),
         raw("movie", "async_release_dates", 550), raw("tv", "async_content_ratings", 1396),
         raw("tv", "async_episode_groups", 1396), raw("tv", "async_keywords", 1396),
         raw("find", "async_find_by_tvdb_id", 81189), raw("find", "async_find", "a/b", "tvdb_id")],
        [route("/3/movie/550/keywords", ok("movie_550_keywords")),
         route("/3/movie/550/alternative_titles", js(TM["movie_550"]["alternative_titles"] | {"id": 550})),
         route("/3/tv/1396/translations", js(TM["tv_1396"]["translations"] | {"id": 1396})),
         route("/3/movie/550/external_ids", js(TM["movie_550"]["external_ids"] | {"id": 550})),
         route("/3/tv/1396/external_ids", js(TM["tv_1396"]["external_ids"] | {"id": 1396})),
         route("/3/movie/550/release_dates", js(TM["movie_550"]["release_dates"] | {"id": 550})),
         route("/3/tv/1396/content_ratings", js(TM["tv_1396"]["content_ratings"] | {"id": 1396})),
         route("/3/tv/1396/episode_groups", js(TM["tv_1396"]["episode_groups"] | {"id": 1396})),
         route("/3/tv/1396/keywords", js({"id": 1396, "results": [{"id": 1, "name": "drug"}]})),
         route("/3/find/81189", ok("find_tvdb_81189")),
         route("/3/find/a%2Fb", js({"movie_results": [], "person_results": [], "tv_results": [],
                                    "tv_episode_results": [], "tv_season_results": []}))],
    ))
    return out


def tmdb_transport_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "cache_hit",
        "同一请求第二次命中响应缓存（不再请求），缓存快照深拷贝，调用方的修改不污染缓存。",
        [api("async_search_multiis", title="沙丘"), api("async_search_multiis", title="沙丘")],
        [route("/3/search/multi", ok("search_multi_dune"))],
    ))
    out.append(scenario(
        "cache_business_failure_not_cached",
        "success=false 的业务失败不进缓存：重复调用重新请求。",
        [api("async_get_tv_season_detail", tmdbid=1396, season=9),
         api("async_get_tv_season_detail", tmdbid=1396, season=9)],
        [route("/3/tv/1396/season/9", NOT_FOUND, ok("tv_1396_season_1"))],
    ))
    out.append(scenario(
        "cache_empty_results_cached",
        "空结果（results 为空、/find 各分组为空）也缓存（较短 TTL）：重复调用不再请求。",
        [api("async_search_movies", title="空", year=None), api("async_search_movies", title="空", year=None),
         raw("find", "async_find_by_imdb_id", "tt0000001"), raw("find", "async_find_by_imdb_id", "tt0000001")],
        [route("/3/search/movie", EMPTY_PAGE),
         route("/3/find/tt0000001", js({"movie_results": [], "person_results": [], "tv_results": [],
                                         "tv_episode_results": [], "tv_season_results": []}))],
    ))
    out.append(scenario(
        "cache_key_includes_language",
        "缓存键是完整 URL（含 language 与 api_key）：不同语言各自请求。",
        [api("async_search_persons", name="Brad Pitt"), api("async_search_persons", language="en-US", name="Brad Pitt")],
        [route("/3/search/person", ok("search_person_brad_pitt"))],
    ))
    out.append(scenario(
        "rate_limit_without_reset",
        "x-ratelimit-remaining 为 0 且没有重置时间：直接抛限流异常。",
        [api("async_search_persons", name="限流")],
        [route("/3/search/person", ok("search_person_brad_pitt", headers={"X-RateLimit-Remaining": "0"}))],
    ))
    out.append(scenario(
        "rate_limit_reset_in_past",
        "剩余配额为 0 但重置时间已过：等待时间为 0，按正常响应处理。",
        [api("async_search_persons", name="限流")],
        [route("/3/search/person", ok("search_person_brad_pitt", headers={"X-RateLimit-Remaining": "0",
                                                                         "X-RateLimit-Reset": "1"}))],
    ))
    out.append(scenario(
        "rate_limit_wait_and_retry",
        # 重置时间取 2 秒后：跨秒边界时等待时长为 1 或 2 秒，都大于 0，结果确定。
        "限流且重置时间在 2 秒后：等待后绕过缓存重试一次并成功。",
        [api("async_search_persons", name="限流")],
        [route("/3/search/person",
               ok("search_person_brad_pitt", headers={"x-ratelimit-remaining": "0", "x-ratelimit-reset": {"relative": 2}}),
               ok("search_person_brad_pitt", headers={"x-ratelimit-remaining": "39"}))],
    ))
    out.append(scenario(
        "rate_limit_twice",
        # 第二次响应的重置时间放到 1 小时后，避免跨秒边界导致等待时长算成 0。
        "重试后仍限流：抛限流异常。",
        [api("async_search_persons", name="限流")],
        [route("/3/search/person",
               ok("search_person_brad_pitt", headers={"x-ratelimit-remaining": "0", "x-ratelimit-reset": {"relative": 2}}),
               ok("search_person_brad_pitt", headers={"x-ratelimit-remaining": "0", "x-ratelimit-reset": {"relative": 3600}}))],
    ))
    out.append(scenario(
        "connection_retry_then_success",
        "首次连接失败（TLS 握手被断开，回退 TLS 1.2 也失败）：等待 2 秒后重试一次成功。",
        [api("async_search_persons", name="Brad Pitt")],
        [route("/3/search/person", ok("search_person_brad_pitt"))],
        drop_connects=2,
    ))
    out.append(scenario(
        "connection_failure",
        "连接一直失败：重试一次后抛 TMDbConnectionError。",
        [api("async_search_persons", name="Brad Pitt")],
        drop_connects=99,
    ))
    out.append(scenario(
        "api_key_missing",
        "API Key 为空：不发请求，抛 TMDbException。",
        [api("async_search_persons", name="Brad Pitt")],
        settings={"TMDB_API_KEY": ""},
    ))
    out.append(scenario(
        "custom_api_domain",
        "TMDB_API_DOMAIN 自定义：请求发往该域名。",
        [api("async_search_persons", name="Brad Pitt")],
        [route("/3/search/person", ok("search_person_brad_pitt"), host="tmdb.example.org")],
        settings={"TMDB_API_DOMAIN": "tmdb.example.org"},
    ))
    out.append(scenario(
        "locale_default_language",
        "未指定语言时用 TMDB_LOCALE；TMDB_LOCALE 为空时回退 en-US。",
        [api("async_search_persons", name="Brad Pitt")],
        [route("/3/search/person", ok("search_person_brad_pitt"))],
        settings={"TMDB_LOCALE": ""},
    ))
    return out


def tmdb_module_scenarios() -> list[dict[str, Any]]:
    out = []
    movie_meta = {"type": MOVIE, "en_name": "Fight Club", "year": "1999"}
    out.append(scenario(
        "module_search_movie_meta",
        "模块名称识别：电影元数据先按电影+年份匹配，命中即返回。",
        [module("_async_search_by_name", name="Fight Club", meta=movie_meta, group_seasons=[])],
        [route("/3/search/movie", ok("search_movie_fight_club"), params={"year": "1999"})],
    ))
    unknown_meta = {"type": "未知", "cn_name": "进击的巨人", "year": "2013"}
    out.append(scenario(
        "module_search_unknown_with_year",
        "类型未知但有年份：电影（三轮年份）都确认空后，按剧集+年份匹配命中。",
        [module("_async_search_by_name", name="进击的巨人", meta=unknown_meta, group_seasons=[])],
        [route("/3/search/movie", EMPTY_PAGE), route("/3/search/tv", ok("search_tv_shingeki"),
                                                     params={"first_air_date_year": "2013"})],
    ))
    out.append(scenario(
        "module_search_unknown_without_year",
        "类型未知且无年份：只走混合搜索。",
        [module("_async_search_by_name", name="沙丘", meta={"type": "未知", "cn_name": "沙丘"}, group_seasons=[])],
        [route("/3/search/multi", ok("search_multi_dune"))],
    ))
    tv_meta = {"type": TV, "cn_name": "进击的巨人", "year": "2017", "begin_season": 2}
    out.append(scenario(
        "module_search_tv_season",
        "剧集元数据：首轮以元数据年份作季年份、起始季为季号做季匹配。",
        [module("_async_search_by_name", name="进击的巨人", meta=tv_meta, group_seasons=[])],
        [route("/3/search/tv", ok("search_tv_shingeki"), params={"query": "进击的巨人"}),
         tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND), tv_details(65242, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, ok("tv_1429"))],
    ))
    nameless_1429_module = copy.deepcopy(TM["tv_1429"])
    nameless_1429_module["alternative_titles"] = {"results": []}
    nameless_1429_module["translations"] = {"translations": []}
    soft_meta = {"type": TV, "cn_name": "进击的巨人", "year": "2015"}
    out.append(scenario(
        "module_search_tv_soft_year_deferred",
        "剧集首轮（年份 2015/2016/2014）都确认空；软年份回退命中 2013 年条目，年份不符先暂存，全部步骤结束后返回暂存结果。",
        [module("_async_search_by_name", name="进击的巨人", meta=soft_meta, group_seasons=[])],
        [route("/3/search/tv", EMPTY_PAGE, params={"first_air_date_year": "2015"}),
         route("/3/search/tv", EMPTY_PAGE, params={"first_air_date_year": "2016"}),
         route("/3/search/tv", EMPTY_PAGE, params={"first_air_date_year": "2014"}),
         route("/3/search/tv", ok("search_tv_shingeki"), params={"query": "进击的巨人"}),
         tv_details(65242, NOT_FOUND), tv_details(313028, NOT_FOUND), tv_details(313024, NOT_FOUND),
         tv_details(224499, NOT_FOUND), tv_details(1429, js(nameless_1429_module))],
    ))
    out.append(scenario(
        "module_search_all_empty",
        "电影、剧集、混合搜索全部确认空：返回空字典（供识别缓存记短期未命中）。",
        [module("_async_search_by_name", name="无结果", meta={"type": MOVIE, "cn_name": "无结果", "year": "2020"},
                group_seasons=[])],
        [route("/3/search/movie", EMPTY_PAGE), route("/3/search/tv", EMPTY_PAGE), route("/3/search/multi", EMPTY_PAGE)],
    ))
    out.append(scenario(
        "module_search_network_error",
        "任一步骤出错（None）：全部未命中时返回 None。",
        [module("_async_search_by_name", name="无结果", meta={"type": MOVIE, "cn_name": "无结果", "year": "2020"},
                group_seasons=[])],
        [route("/3/search/movie", EMPTY_PAGE), route("/3/search/tv", EMPTY_PAGE), route("/3/search/multi", HTML_502)],
    ))
    out.append(scenario(
        "module_match_tmdbinfo_imdb",
        "match_tmdbinfo：提供 IMDb 标识时优先按外部标识精确查找。",
        [module("async_match_tmdbinfo", name="Fight Club", mtype=MOVIE, imdbid="tt0137523")],
        [route("/3/find/tt0137523", ok("find_imdb_tt0137523")), movie_details(550, ok("movie_550"))],
    ))
    out.append(scenario(
        "module_match_tmdbinfo_imdb_miss_fallback_name",
        "IMDb 查找未命中且有名称：回退名称匹配，命中的搜索结果没有 genres 时补查详情。",
        [module("async_match_tmdbinfo", name="Fight Club", mtype=MOVIE, year="1999", imdbid="tt9999999"),
         module("async_match_tmdbinfo", name="", imdbid="tt9999999")],
        [route("/3/find/tt9999999", js({"movie_results": [], "person_results": [], "tv_results": [],
                                         "tv_episode_results": [], "tv_season_results": []})),
         route("/3/search/movie", ok("search_movie_fight_club"), params={"year": "1999"}),
         movie_details(550, ok("movie_550"))],
    ))
    out.append(scenario(
        "module_match_tmdbinfo_default_movie",
        "未指定类型按电影匹配，季号与年份同时作为季参数传入（电影计划忽略）。",
        [module("async_match_tmdbinfo", name="Fight Club", year="1999", season=1)],
        [route("/3/search/movie", ok("search_movie_fight_club"), params={"year": "1999"}),
         movie_details(550, ok("movie_550"))],
    ))
    meta_23155 = {"type": "未知", "cn_name": "空之境界 第五章 矛盾螺旋", "year": "2008"}
    out.append(scenario(
        "module_info_by_tmdbid_disambiguate",
        "按 tmdbid 识别且类型未知：电影与剧集都存在时用元数据标题与年份评分消歧。",
        [module("_async_get_info_by_tmdbid", tmdbid=23155, mtype=None, meta=meta_23155)],
        [tv_details(23155, ok("tv_23155")), movie_details(23155, ok("movie_23155"))],
    ))
    out.append(scenario(
        "module_info_by_tmdbid_type_hint",
        "评分相同时参考元数据类型提示（剧集）。",
        [module("_async_get_info_by_tmdbid", tmdbid=23155, mtype=None,
                meta={"type": TV, "cn_name": "毫不相干", "year": "1990"})],
        [tv_details(23155, ok("tv_23155")), movie_details(23155, ok("movie_23155"))],
    ))
    out.append(scenario(
        "module_info_by_tmdbid_unresolved",
        "评分相同且类型未知：无法判断返回 None；显式类型直接查该类型。",
        [module("_async_get_info_by_tmdbid", tmdbid=23155, mtype=None,
                meta={"type": "未知", "cn_name": "毫不相干"}),
         module("_async_get_info_by_tmdbid", tmdbid=23155, mtype=TV, meta=None)],
        [tv_details(23155, ok("tv_23155")), movie_details(23155, ok("movie_23155"))],
    ))
    out.append(scenario(
        "module_info_by_tmdbid_connection_error",
        "两路都连接失败：抛 TMDbConnectionError，与「确认不存在」区分。",
        [module("_async_get_info_by_tmdbid", tmdbid=550, mtype=None, meta=None)],
        drop_connects=99,
    ))
    out.append(scenario(
        "module_info_by_tmdbid_tv_connection_error_movie_found",
        "剧集一路连接失败（4 次 CONNECT 被断开）、电影一路存在：取电影结果。",
        [module("_async_get_info_by_tmdbid", tmdbid=496891, mtype=None, meta=None)],
        [movie_details(496891, ok("movie_496891"))],
        drop_connects=4,
    ))
    out.append(scenario(
        "module_info_by_tmdbid_tv_connection_error_movie_missing",
        "剧集一路连接失败、电影一路 404：不能断言不存在，抛 TMDbConnectionError。",
        [module("_async_get_info_by_tmdbid", tmdbid=938416, mtype=None, meta=None)],
        [movie_details(938416, NOT_FOUND)],
        drop_connects=4,
    ))
    out.append(scenario(
        "module_info_by_tmdbid_one_side_found",
        "一路 404、一路存在：取存在的一路（不因另一路失败报错）。",
        [module("_async_get_info_by_tmdbid", tmdbid=496891, mtype=None, meta=None)],
        [tv_details(496891, NOT_FOUND), movie_details(496891, ok("movie_496891"))],
    ))
    return out


# ---------------------------------------------------------------------------
# Fanart 场景
# ---------------------------------------------------------------------------


def fanart(method: str, media: dict[str, Any], season: int | None = None) -> dict[str, Any]:
    call: dict[str, Any] = {"target": "fanart", "method": method, "media": media}
    if season is not None:
        call["season"] = season
    return call


FANART_HOST = "webservice.fanart.tv"


def fanart_route(path: str, *responses: dict[str, Any], params: dict[str, str] | None = None) -> dict[str, Any]:
    return route(path, *responses, params=params, host=FANART_HOST)


def fanart_scenarios() -> list[dict[str, Any]]:
    fm = MATERIAL["fanart"]
    out = []
    movie = {"type": MOVIE, "title": "Fight Club", "year": "1999", "tmdb_id": 550}
    tv = {"type": TV, "title": "Breaking Bad", "year": "2008", "tmdb_id": 1396, "tvdb_id": 81189}
    out.append(scenario(
        "fanart_movie_backfill",
        "电影用 TMDB 标识查询；按语言偏好（界面语言 zh、FANART_LANG、zh、en）与点赞数选图，回填海报、背景、标志与标志语言。",
        [fanart("async_obtain_images", movie)],
        [fanart_route("/v3/movies/550", {"status": 200, "material": "fanart/movie_550"})],
    ))
    out.append(scenario(
        "fanart_movie_all_images",
        "完整图片清单：图片名映射、后缀归一、媒体级图片与语言记录。",
        [fanart("obtain", movie)],
        [fanart_route("/v3/movies/550", {"status": 200, "material": "fanart/movie_550"})],
    ))
    out.append(scenario(
        "fanart_movie_keep_existing",
        "已有的海报不覆盖，只回填缺失字段。",
        [fanart("async_obtain_images", movie | {"poster_path": "https://image.tmdb.org/t/p/original/p.jpg"})],
        [fanart_route("/v3/movies/550", {"status": 200, "material": "fanart/movie_550"})],
    ))
    tv_material = copy.deepcopy(fm["tv_81189"])
    tv_material["seasonposter"].extend([
        {"id": "900001", "url": "https://assets.fanart.tv/fanart/breaking-bad-sp0.JPEG", "lang": "en", "likes": "3",
         "season": "0"},
        {"id": "900002", "url": "https://assets.fanart.tv/fanart/breaking-bad-all.png?x=1", "lang": "en", "likes": "1",
         "season": "all"},
        {"id": "900003", "url": "https://assets.fanart.tv/fanart/breaking-bad-noext", "lang": "en", "likes": "1",
         "season": "3"},
    ])
    tv_material["show4kbackground"] = [
        {"id": "900004", "url": "https://assets.fanart.tv/fanart/breaking-bad-4k.webp", "lang": "", "likes": "2"}]
    out.append(scenario(
        "fanart_tv_all_seasons",
        "剧集优先用 TVDB 标识；未指定季时同时返回媒体级与全部季图片（同名季图片保留首次出现的地址，季 0 为 specials）。",
        [fanart("obtain", tv)],
        [fanart_route("/v3/tv/81189", js(tv_material))],
    ))
    out.append(scenario(
        "fanart_tv_single_season",
        "指定季号时只保留该季图片，不含媒体级图片；季 0 对应 season-specials。",
        [fanart("obtain", tv, season=2), fanart("obtain", tv, season=0)],
        [fanart_route("/v3/tv/81189", js(tv_material))],
    ))
    out.append(scenario(
        "fanart_4k_background_switch",
        "关闭 SCRAP_4K_BACKGROUND 时跳过 4K 背景。",
        [fanart("obtain", tv)],
        [fanart_route("/v3/tv/81189", js(tv_material))],
        settings={"SCRAP_4K_BACKGROUND": False},
    ))
    out.append(scenario(
        "fanart_tv_tmdb_fallback",
        "剧集没有 TVDB 标识：用 TMDB 标识并附带 source=tmdb。",
        [fanart("async_obtain_images", {"type": TV, "title": "Breaking Bad", "tmdb_id": 1396})],
        [fanart_route("/v3/tv/1396", {"status": 200, "material": "fanart/tv_81189"}, params={"source": "tmdb"})],
    ))
    out.append(scenario(
        "fanart_movie_with_only_tvdb",
        "电影没有 TMDB 标识但有 TVDB 标识：按剧集端点查询（与 Python 一致）。",
        [fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tvdb_id": 81189})],
        [fanart_route("/v3/tv/81189", {"status": 200, "material": "fanart/tv_81189"})],
    ))
    out.append(scenario(
        "fanart_skip_without_ids_or_disabled",
        "缺少标识或 FANART_ENABLE 关闭：返回 None，不发请求。",
        [fanart("async_obtain_images", {"type": TV, "title": "X"}),
         fanart("async_obtain_images", {"type": "未知", "title": "X", "tmdb_id": 5})],
    ))
    out.append(scenario(
        "fanart_disabled",
        "FANART_ENABLE 关闭：返回 None，不发请求。",
        [fanart("async_obtain_images", movie)],
        settings={"FANART_ENABLE": False},
    ))
    lang_material = {"name": "X", "movieposter": [
        {"id": "1", "url": "https://assets.fanart.tv/a.jpg", "lang": "ja", "likes": "1"},
        {"id": "2", "url": "https://assets.fanart.tv/b.jpg", "lang": "de", "likes": "9"},
        {"id": "3", "url": "https://assets.fanart.tv/c.jpg", "lang": "ja", "likes": "5"}],
        "hdmovielogo": [
        {"id": "4", "url": "https://assets.fanart.tv/d.png", "lang": "en", "likes": "2"},
        {"id": "5", "url": "https://assets.fanart.tv/e.png", "lang": "ja", "likes": "1"},
        {"id": "6", "url": "https://assets.fanart.tv/f.png", "lang": "en", "likes": "2"}],
        "moviebackground": [
        {"id": "7", "url": "https://assets.fanart.tv/g.jpg", "lang": "", "likes": "0"},
        {"id": "8", "url": "https://assets.fanart.tv/h.jpg", "lang": "fr", "likes": "4"}],
        "moviethumb": [], "moviebanner": "not-a-list"}
    out.append(scenario(
        "fanart_language_preference",
        "FANART_LANG=ja,en：偏好 zh（界面语言）、ja、en；都没有时按点赞数在全部图片中选；点赞相同保持原顺序。",
        [fanart("obtain", {"type": MOVIE, "title": "X", "tmdb_id": 7})],
        [fanart_route("/v3/movies/7", js(lang_material))],
        settings={"FANART_LANG": "ja,en"},
    ))
    out.append(scenario(
        "fanart_error_status",
        "服务端返回 status=error：返回 None。",
        [fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 8})],
        [fanart_route("/v3/movies/8", js({"status": "error", "error message": "Not found"}, status=404))],
    ))
    out.append(scenario(
        "fanart_non_json_cached_empty",
        "响应不是 JSON：按空图集处理（返回 None），且空图集进缓存，重复调用不再请求。",
        [fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 9}),
         fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 9})],
        [fanart_route("/v3/movies/9", HTML_502)],
    ))
    out.append(scenario(
        "fanart_connection_failure_cached_empty",
        "连接失败：异步客户端返回空图集（None 结果），同样进缓存。",
        [fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 10}),
         fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 10})],
        drop_connects=99,
    ))
    out.append(scenario(
        "fanart_cache_key_follows_api_key",
        "同一媒体在 API Key 不变时命中缓存；更换 Key 后缓存键变化，重新请求。",
        [fanart("async_obtain_images", movie), fanart("async_obtain_images", movie),
         {"target": "fanart_settings", "settings": {"FANART_API_KEY": "11111111111111111111111111111111"}},
         fanart("async_obtain_images", movie)],
        [fanart_route("/v3/movies/550", {"status": 200, "material": "fanart/movie_550"})],
    ))
    out.append(scenario(
        "fanart_non_dict_json",
        "响应是 JSON 数组：按空图集处理。",
        [fanart("async_obtain_images", {"type": MOVIE, "title": "X", "tmdb_id": 11})],
        [fanart_route("/v3/movies/11", js([1, 2]))],
    ))
    return out


# ---------------------------------------------------------------------------
# 纯函数样例
# ---------------------------------------------------------------------------

UNITS = {
    "prepare_search_names": [
        {"type": MOVIE, "cn_name": "沙丘", "en_name": "Dune"},
        {"type": MOVIE, "cn_name": "鬥陣俱樂部", "en_name": "Fight Club"},
        {"type": TV, "cn_name": "进击的巨人"},
        {"type": TV, "en_name": "Breaking Bad"},
        {"type": MOVIE, "cn_name": "蝙蝠侠the", "en_name": "Dark Knight"},
        {"type": MOVIE, "cn_name": "復仇者聯盟an", "en_name": "Avengers Assemble"},
        {"type": MOVIE, "cn_name": "蝙蝠侠the", "en_name": "Batman"},
        {"type": MOVIE, "cn_name": "theory", "en_name": "Big Bang Theory"},
        {"type": MOVIE},
    ],
    "compare_names": [
        ["Spider-Man: No Way Home", "spider man no way home"],
        ["进击的巨人", ["Shingeki", "進撃の巨人", "进击的巨人 "]],
        ["A.B.C", "abc"],
        ["Tom & Jerry", "Tom and Jerry"],
        ["", "x"],
        ["x", []],
        ["x", None],
        ["名侦探柯南：绯色的子弹", "名侦探柯南 绯色的子弹"],
        ["zero​width", "zerowidth"],
        ["Ⅱ", "ⅱ"],
        ["ÉCOLE", "école"],
        ["a_b-c+d|e\\f/g&h#i～j~k", "abcdefghijk"],
    ],
    "include_image_language": [["zh", None], ["zh", "zh"], ["en-US", "ja"], ["", "en"], ["pt_BR", "pt"], ["ZH-cn", None]],
    "normalize_imdb_id": ["tt0137523", " TT0137523 ", "tt", "nm0000093", "tt12a", None, "", "tt0137523\n"],
    "year_range": [None, "", "2013", "0001"],
    "match_plan": [
        {"mtype": MOVIE, "year": "2020"},
        {"mtype": MOVIE},
        {"mtype": TV, "year": "2013", "season_year": "2014", "season_number": 2},
        {"mtype": TV, "year": "2013", "season_number": 2},
        {"mtype": TV, "season_year": "2014", "season_number": 0},
        {"mtype": "未知", "year": "2001"},
    ],
    "module_match_plan": [
        {"name": "沙丘", "meta": {"type": "未知"}},
        {"name": "沙丘", "meta": {"type": "未知", "year": "2021"}},
        {"name": "沙丘", "meta": {"type": MOVIE, "year": "2021"}},
        {"name": "进击的巨人", "meta": {"type": TV, "year": "2013", "begin_season": 2}},
        {"name": "进击的巨人", "meta": {"type": TV}},
    ],
    "invalid_json_message": [
        {"status": 502, "headers": {"Content-Type": "text/html"}, "text": "  <html>bad</html>  "},
        {"status": 200, "headers": {"content-type": "application/json"}, "text": ""},
        {"status": 200, "headers": {"Content-Type": "application/json", "Content-Encoding": "br"}, "text": "xx"},
        {"status": 200, "headers": {}, "text": "x" * 250},
        {"status": 200, "headers": {"Content-Type": "text/plain"}, "text": "it's \"quoted\"\n中文", "encoding_error": False},
        {"status": 200, "headers": {"Content-Type": "text/plain"}, "text": "abc", "encoding_error": True},
        {"headers": {}, "text": None},
    ],
    "zhconv_samples": ["鬥陣俱樂部", "絕命毒師", "进击的巨人", "進擊的巨人", "Breaking Bad", ""],
    "validate_json_message": [{"a": 1}, [1], "text", 12, 1.5, True, None, "x" * 300],
}


def build_payload() -> dict[str, Any]:
    tmdb = tmdb_match_scenarios() + tmdb_info_scenarios() + tmdb_endpoint_scenarios() + \
        tmdb_transport_scenarios() + tmdb_module_scenarios()
    names = [s["name"] for s in tmdb] + [s["name"] for s in fanart_scenarios()]
    if len(set(names)) != len(names):
        raise SystemExit("场景名重复")
    return {"tmdb": tmdb, "fanart": fanart_scenarios()}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, python_version: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": python_version,
        "packages": {name: metadata.version(name) for name in ("httpx2", "requests", "cachetools", "moviepilot-rust")},
        **extra,
    }


def _run_child(python_repo: str, scenarios: dict[str, Any]) -> dict[str, Any]:
    tmp = tempfile.mkdtemp(prefix="mpmedia-")
    try:
        os.mkdir(os.path.join(tmp, "config"))
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": os.path.join(tmp, "config"),
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        payload = {"python_repo": python_repo, "tmp": tmp, "material": MATERIAL, "fake_key": FAKE_KEY,
                   "scenarios": scenarios, "units": UNITS}
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", "-c", CHILD_CODE],
            input=json.dumps(payload, ensure_ascii=False), env=env, cwd=tmp, capture_output=True, text=True,
            check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败：\n{process.stderr[-5000:]}\n{process.stdout[-2000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def _used_materials(scenarios: list[dict[str, Any]], group: str) -> dict[str, Any]:
    used: set[str] = set()
    for item in scenarios:
        for entry in item["routes"]:
            for response in entry["responses"]:
                if "material" in response:
                    used.add(response["material"])
    # 未匹配请求的兜底响应
    used.add("tmdb/not_found")
    out: dict[str, Any] = {}
    for ref in sorted(used):
        material_group, name = ref.split("/", 1)
        if material_group == group or (group == "fanart" and ref == "tmdb/not_found"):
            out[ref] = MATERIAL[material_group][name]
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir", required=True)
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    output = Path(args.output_dir)

    scenarios = build_payload()
    recorded = _run_child(python_repo, scenarios)
    common = {"fake_api_key": FAKE_KEY, "timezone": TIMEZONE, "material": "scripts/fixtures/tmdb_fanart_material.json"}

    for group in ("tmdb", "fanart"):
        cases = []
        for item, record in zip(scenarios[group], recorded[group], strict=True):
            cases.append({**item, **record})
        _write(output / group / "scenarios.json", {
            "meta": _meta(python_repo, recorded["python"], {**common, "count": len(cases)}),
            "materials": _used_materials(scenarios[group], group),
            "scenarios": cases,
        })
    _write(output / "tmdb" / "units.json", {
        "meta": _meta(python_repo, recorded["python"], {**common, "count": sum(
            len(v) for k, v in recorded["units"].items() if isinstance(v, list))}),
        **recorded["units"],
    })
    print(f"TMDB 场景 {len(scenarios['tmdb'])} 个，Fanart 场景 {len(scenarios['fanart'])} 个，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
