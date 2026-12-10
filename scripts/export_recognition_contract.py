#!/usr/bin/env python3
"""
从 Python 版导出识别链回放契约（工单 #36）。

    /path/to/MoviePilot/.venv/bin/python scripts/export_recognition_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/recognition

做法与 ``export_media_contract.py`` / ``export_douban_contract.py`` 相同：子进程（``-I -B -X utf8``，临时
``CONFIG_DIR``）里启动本地 mock 代理（CONNECT + 自签证书终止 TLS），按场景脚本返回响应并记录每个请求。
驱动的是 Python 的真实识别链：``ChainBase.async_recognize_media`` 与 ``MediaChain`` 的
``async_recognize_by_meta`` / ``async_recognize_by_path``，经真实 ``ModuleInvocationDispatcher``
调用真实 ``TheMovieDbModule``（含 ``TmdbCache``）与 ``DoubanModule``，共享识别走真实
``MoviePilotServerHelper``（经启动组合根的 ``_RecognitionShareAdapter``）。标题与路径由真实
``MetaInfo`` / ``MetaInfoPath``（生产用的 moviepilot-rust 加速器）解析。

为让录制可复现、不出网，子进程只做以下测试接线（不改动被测逻辑）：

- **代理**：``PROXY_HOST`` 指向 mock（TMDB 与共享识别请求都用 ``settings.PROXY``）；豆瓣客户端不传代理，
  与 ``export_douban_contract.py`` 一样把 ``apiv2.AsyncRequestUtils`` 换成固定传入代理的同名工厂。
  ``socket.getaddrinfo`` 只解析本机地址，任何漏网请求都会失败而不是出网。
- **共享识别服务**：``MP_SERVER_HOST`` 设为 ``https://mp-server.example``、自定义接口用
  ``https://share.example/...``（保留域名），由 mock 应答，**从不访问真实中心服务**。
  安装实例 UID 固定为假值；``USER_AGENT`` 原样录制在 ``meta.user_agent``。
- **豆瓣**：固定 ``_ts``、轮换 UA、假应用标识、重试等待只记录、限流器每场景复位（同 ``export_douban_contract.py``）。
- **TMDB**：API Key 为假值；每场景清空内存缓存区域与 ``TmdbCache``。
- **装配**：按启动组合根注入识别词、图片地址构造器、识别加速器、共享识别端口；系统配置计数换成记录器；
  Chain 运行配置从 ``settings`` 读取 ``MEDIA_RECOGNIZE_SHARE`` 与 ``RECOGNIZE_PLUGIN_FIRST``；
  插件事件管理器换成按场景脚本应答的替身（没有脚本的事件视为没有处理器）。

输出 ``scenarios.json``：每个场景记录请求（CONNECT 目标、方法、路径、查询、相关请求头、请求体、命中的路由/响应，
含被断开的连接）、每次调用的结果（``MediaInfo.to_dict()``，以及调用后元数据的关键字段）或异常、
模块异常（调度器隔离的）、插件事件、共享命中计数与场景结束时的 TMDB 识别缓存条目。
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

GENERATOR = "scripts/export_recognition_contract.py"
FAKE_KEY = "00000000000000000000000000000000"
FAKE_KEY2 = "11111111111111111111111111111111"
FAKE_UID = "f" * 64
LOAD_TS = "20261209"
CALL_TS = "20261210"
TIMEZONE = "Asia/Shanghai"
MP_SERVER_HOST = "https://mp-server.example"
CUSTOM_SHARE_API = "https://share.example/api/recognize/"
SCRIPTS = Path(__file__).resolve().parent
TMDB_MATERIAL_PATH = SCRIPTS / "fixtures" / "tmdb_fanart_material.json"
DOUBAN_MATERIAL_PATH = SCRIPTS / "fixtures" / "douban_material.json"

# ---------------------------------------------------------------------------
# 子进程：mock 代理与场景执行
# ---------------------------------------------------------------------------

CHILD_CODE = r'''
import asyncio
import datetime
import inspect
import ipaddress
import json
import logging
import os
import re
import socket
import ssl
import sys
import threading
import time
import types
from pathlib import Path
from urllib.parse import parse_qsl

payload = json.loads(sys.stdin.read())
python_repo = payload["python_repo"]
tmp = payload["tmp"]
sys.path.insert(0, python_repo)

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

HOSTS = ("api.themoviedb.org", "frodo.douban.com", "api.douban.com", "movie.douban.com",
         "mp-server.example", "share.example")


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
        .add_extension(x509.SubjectAlternativeName(
            [x509.DNSName(host) for host in HOSTS] + [x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]
        ), critical=False)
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
RECORDED_HEADERS = ("user-agent", "content-type", "accept", "x-moviepilot-user-uid")
UNMATCHED = {"status": 404, "json": {"code": 404, "msg": "not_found"}}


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
    CONNECT 代理 + TLS 终止的脚本化 mock 服务（与 export_media_contract.py 相同，断开连接按主机计数）。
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
        self.configure([], {})
        threading.Thread(target=self._serve, daemon=True).start()

    def configure(self, routes, drop_hosts):
        with self.lock:
            self.routes = routes
            self.cursor = [0] * len(routes)
            self.drop_hosts = dict(drop_hosts)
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
        host = target.rsplit(":", 1)[0]
        with self.lock:
            drop = self.drop_hosts.get(host, 0) > 0
            if drop:
                self.drop_hosts[host] -= 1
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
        return UNMATCHED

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
            head.append(f"{name}: {value}")
        tls.sendall(("\r\n".join(head) + "\r\n\r\n").encode("latin-1") + body)


proxy = MockProxy(payload["material"])
PROXY_URL = f"http://127.0.0.1:{proxy.port}"
os.environ["PROXY_HOST"] = PROXY_URL
os.environ["TMDB_API_KEY"] = payload["fake_key"]

# 安全网：只允许解析本机地址，漏网的直连请求会失败而不是出网。
_real_getaddrinfo = socket.getaddrinfo


def _local_only_getaddrinfo(host, *args, **kwargs):
    if host not in ("127.0.0.1", "localhost", b"127.0.0.1", b"localhost"):
        raise socket.gaierror(socket.EAI_NONAME, f"blocked {host!r}")
    return _real_getaddrinfo(host, *args, **kwargs)


socket.getaddrinfo = _local_only_getaddrinfo

from app.runtime.config import settings  # noqa: E402
from app.startup.composition.cache import configure_cache_composition  # noqa: E402

configure_cache_composition()

from app.runtime.cache import MemoryBackend  # noqa: E402
from app.runtime import execution as execution_module  # noqa: E402
from app.runtime.rate import BaseRateLimiter  # noqa: E402
from app.schemas.types import ChainEventType, MediaSource, MediaType  # noqa: E402
from app.domain.context import MediaInfo  # noqa: E402
from app.domain.media import configure_search_source_provider  # noqa: E402
from app.domain.meta.customization import configure_customization_provider  # noqa: E402
from app.domain.meta.releasegroup import configure_release_groups_provider  # noqa: E402
from app.domain.meta.runtime import configure_recognition_runtime  # noqa: E402
from app.domain.meta.variant import configure_content_variant_provider  # noqa: E402
from app.domain.meta.words import configure_custom_words_provider  # noqa: E402
from app.domain.metainfo import MetaInfo, MetaInfoPath, clear_rust_parse_options_cache  # noqa: E402
from app.domain.projection.tmdb import configure_image_url_builder  # noqa: E402
from app.adapters.system import rust as rust_accelerator  # noqa: E402
from app.adapters.network import http as http_module  # noqa: E402
from app.adapters.external.server import MoviePilotServerHelper  # noqa: E402
from app.application.configuration import configure_runtime_configuration, configure_system_config  # noqa: E402
from app.chain._recognition import configure_recognition_share_port  # noqa: E402
from app.chain.base import ChainBase  # noqa: E402
from app.chain.media import MediaChain  # noqa: E402
from app.runtime.extensions.module.dispatcher import ModuleInvocationDispatcher  # noqa: E402
from app.startup.composition.chain import _RecognitionShareAdapter  # noqa: E402
from app.modules.themoviedb import TheMovieDbModule  # noqa: E402
from app.modules.themoviedb.cache import TmdbCache  # noqa: E402
from app.modules import douban as douban_package  # noqa: E402
from app.modules.douban import DoubanModule  # noqa: E402
from app.modules.douban import apiv2  # noqa: E402
from app.modules.douban.apiv2 import DoubanApi  # noqa: E402

logging.disable(logging.CRITICAL)

# ---- 启动组合根的领域装配（识别词按场景注入）
CUSTOM_WORDS = []
configure_customization_provider(lambda: [])
configure_content_variant_provider(lambda: [])
configure_release_groups_provider(lambda: [])
configure_custom_words_provider(lambda: list(CUSTOM_WORDS))
configure_search_source_provider(lambda: settings.SEARCH_SOURCE)
configure_image_url_builder(settings.TMDB_IMAGE_URL)
configure_recognition_runtime(
    media_extensions_provider=lambda: (*settings.RMT_MEDIAEXT, *settings.RMT_SUBEXT, *settings.RMT_AUDIOEXT),
    accelerator=rust_accelerator,
)
clear_rust_parse_options_cache()
configure_recognition_share_port(_RecognitionShareAdapter())
MoviePilotServerHelper._user_uid = payload["fake_uid"]

SHARE_HITS = []


class _CounterStub:
    """系统配置计数替身：记录每次递增。"""

    def increment(self, key, step=1):
        SHARE_HITS.append({"call": CALL_INDEX[0], "key": key.value, "step": step})
        return len(SHARE_HITS)


configure_system_config(_CounterStub())


class _RuntimeConfiguration:
    """Chain 运行配置替身：只提供识别链读取的字段，取值来自 settings。"""

    def chain(self):
        return types.SimpleNamespace(
            media_recognize_share=settings.MEDIA_RECOGNIZE_SHARE,
            recognize_plugin_first=settings.RECOGNIZE_PLUGIN_FIRST,
        )


configure_runtime_configuration(_RuntimeConfiguration())

# ---- 豆瓣接线（同 export_douban_contract.py）
_RealAsyncRequestUtils = http_module.AsyncRequestUtils


def _proxied_async(*args, **kwargs):
    kwargs.setdefault("proxies", PROXY_URL)
    return _RealAsyncRequestUtils(*args, **kwargs)


apiv2.AsyncRequestUtils = _proxied_async


class _FixedDatetime(datetime.datetime):
    @classmethod
    def now(cls, tz=None):
        return cls(2026, 12, 10, 12, 0, 0)


apiv2.datetime = _FixedDatetime
LOAD_TS = payload["load_ts"]
_ts_pattern = re.compile(r"^\d{8}$")
for _name, _fn in list(vars(DoubanApi).items()):
    if inspect.isfunction(_fn) and _fn.__defaults__:
        _fn.__defaults__ = tuple(LOAD_TS if isinstance(v, str) and _ts_pattern.match(v) else v
                                 for v in _fn.__defaults__)

UA_COUNTER = [0]


def _rotating_choice(seq):
    value = seq[UA_COUNTER[0] % len(seq)]
    UA_COUNTER[0] += 1
    return value


apiv2.choice = _rotating_choice
DoubanApi._api_key = payload["fake_key"]
DoubanApi._api_key2 = payload["fake_key2"]
SLEEPS = []


class _AsyncioProxy(types.ModuleType):
    def __getattr__(self, name):
        return getattr(asyncio, name)

    @staticmethod
    async def sleep(delay, result=None):
        SLEEPS.append(delay)
        return result


execution_module.asyncio = _AsyncioProxy("asyncio")


def _find_limiters(fn, seen=None):
    seen = seen if seen is not None else set()
    if id(fn) in seen:
        return []
    seen.add(id(fn))
    found = []
    for cell in getattr(fn, "__closure__", None) or ():
        try:
            value = cell.cell_contents
        except ValueError:
            continue
        if isinstance(value, BaseRateLimiter):
            found.append(value)
        elif callable(value):
            found.extend(_find_limiters(value, seen))
    wrapped = getattr(fn, "__wrapped__", None)
    if wrapped is not None:
        found.extend(_find_limiters(wrapped, seen))
    return found


LIMITERS = _find_limiters(DoubanModule.async_douban_info) + _find_limiters(DoubanModule.async_match_doubaninfo)
assert len(LIMITERS) == 2, LIMITERS


def reset_limiters():
    for limiter in LIMITERS:
        limiter.next_allowed_time = 0.0
        limiter.current_wait = limiter.base_wait


# ---- 模块目录、插件事件与错误记录
MODULE_ERRORS = []
CALL_INDEX = [0]


class _Catalog:
    """宿主模块目录：TMDB（优先级 1）与豆瓣（优先级 2）。"""

    def __init__(self):
        self.modules = []

    def get_running_modules(self, method):
        return [module for module in self.modules if hasattr(module, method)]


class _PluginCatalog:
    def get_plugin_modules(self):
        return {}


CATALOG = _Catalog()


def _system_error(err, module_id, module_name, method, **kwargs):
    MODULE_ERRORS.append({"call": CALL_INDEX[0], "module": module_id, "method": method,
                          "error": type(err).__name__, "message": str(err)})


def _plugin_error(err, *args, **kwargs):
    raise err


def _rate_limited(err, source_type, source_id, method, **kwargs):
    MODULE_ERRORS.append({"call": CALL_INDEX[0], "module": source_id, "method": method,
                          "error": type(err).__name__, "message": "<rate_limited>"})


EVENTS = []


class _Event:
    def __init__(self, event_data):
        self.event_data = event_data


class _EventManager:
    """插件事件替身：按场景脚本应答链式事件，未配置的事件视为没有处理器。"""

    def __init__(self):
        self.script = {}
        self.cursor = {}

    def configure(self, script):
        self.script = dict(script or {})
        self.cursor = {}

    def check(self, event_type):
        return event_type.value in self.script

    async def async_send_event(self, event_type, data):
        key = event_type.value
        EVENTS.append({"call": CALL_INDEX[0], "event": key, "data": plain(data)})
        responses = self.script.get(key) or [None]
        position = min(self.cursor.get(key, 0), len(responses) - 1)
        self.cursor[key] = self.cursor.get(key, 0) + 1
        response = responses[position]
        if response is None:
            return None
        return _Event({**data, **response})


EVENT_MANAGER = _EventManager()
DISPATCHER = ModuleInvocationDispatcher(
    module_catalog=CATALOG,
    plugin_catalog=_PluginCatalog(),
    plugin_error_handler=_plugin_error,
    system_error_handler=_system_error,
    rate_limit_handler=_rate_limited,
)


def make_chain(kind):
    chain = object.__new__(MediaChain if kind == "media" else ChainBase)
    chain.eventmanager = EVENT_MANAGER
    chain._module_dispatcher = DISPATCHER
    chain._runtime_config_provider = None
    chain._runtime_config = None
    chain.classification_service = None
    return chain


DEFAULTS = {key: getattr(settings, key) for key in (
    "RECOGNIZE_SOURCE", "SEARCH_SOURCE", "MEDIA_RECOGNIZE_SHARE", "MEDIA_RECOGNIZE_SHARE_API", "MP_SERVER_HOST",
    "RECOGNIZE_PLUGIN_FIRST", "TMDB_LOCALE",
)}
BASELINE = payload["baseline"]


def apply_settings(overrides):
    for key, value in {**DEFAULTS, **BASELINE, **(overrides or {})}.items():
        setattr(settings, key, value)


def plain(value):
    """把 Python 结果转成可比较的 JSON：枚举取值、元组转列表、字典键转字符串。"""
    if isinstance(value, (MediaType, MediaSource)):
        return value.value
    if isinstance(value, dict):
        return {str(plain(k)): plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [plain(v) for v in value]
    return value


def media_dict(info):
    return None if info is None else plain(info.to_dict())


META_FIELDS = ("title", "org_string", "subtitle", "type", "cn_name", "en_name", "original_name", "year",
               "total_season", "begin_season", "end_season", "total_episode", "begin_episode", "end_episode",
               "media_source", "media_id", "episode_group", "apply_words")


def meta_state(meta):
    if meta is None:
        return None
    state = {field: plain(getattr(meta, field, None)) for field in META_FIELDS}
    state["name"] = meta.name
    return state


def build_meta(spec):
    if spec is None:
        return None
    if "path" in spec:
        return MetaInfoPath(Path(spec["path"]), custom_words=spec.get("custom_words"))
    return MetaInfo(spec["title"], spec.get("subtitle"), custom_words=spec.get("custom_words"))


def media_type(value):
    return None if value is None else MediaType(value)


def media_source(value):
    return None if value is None else MediaSource(value)


async def run_call(call):
    kind = call["target"]
    if kind == "settings":
        for key, value in call["settings"].items():
            setattr(settings, key, value)
        return None
    if kind == "custom_words":
        CUSTOM_WORDS[:] = call["words"]
        clear_rust_parse_options_cache()
        return None
    if kind == "clear_cache":
        TmdbCache().clear()
        return None
    if kind == "recognize_media":
        chain = make_chain(call.get("chain", "base"))
        meta = build_meta(call.get("meta"))
        share_meta = build_meta(call["share_meta"]) if call.get("share_meta") else None
        result = await chain.async_recognize_media(
            meta=meta, mtype=media_type(call.get("mtype")), media_source=media_source(call.get("media_source")),
            media_id=call.get("media_id"), episode_group=call.get("episode_group"), cache=call.get("cache", True),
            share_meta=share_meta)
        return {"media": media_dict(result), "meta": meta_state(meta)}
    if kind == "recognize_by_meta":
        chain = make_chain("media")
        meta = build_meta(call["meta"])
        result = await chain.async_recognize_by_meta(
            meta, media_source=media_source(call.get("media_source")), episode_group=call.get("episode_group"),
            mtype=media_type(call.get("mtype")), media_id=call.get("media_id"))
        return {"media": media_dict(result), "meta": meta_state(meta)}
    if kind == "recognize_by_path":
        chain = make_chain("media")
        context = await chain.async_recognize_by_path(
            call["path"], media_source=media_source(call.get("media_source")), episode_group=call.get("episode_group"))
        return {"media": media_dict(context.media_info), "meta": meta_state(context.meta_info)}
    raise ValueError(kind)


HTTPX_UA = re.compile(r"^python-httpx2?/")


def normalize_entry(entry):
    """
    User-Agent 规范化：中心服务 UA（含版本与内核信息，随机器变化）写成 <user_agent>，
    httpx 的默认 UA（未显式设置时）写成 <httpx-default>。
    """
    headers = entry.get("headers")
    if headers and "user-agent" in headers:
        if headers["user-agent"] == settings.USER_AGENT:
            headers["user-agent"] = "<user_agent>"
        elif HTTPX_UA.match(headers["user-agent"]):
            headers["user-agent"] = "<httpx-default>"
    return entry


def cache_state():
    cache = TmdbCache()
    items = {key: plain(value) for key, value in cache._cache.items()}
    return [{"key": key, "value": items[key]} for key in sorted(items)]


async def run_scenario(scenario):
    apply_settings(scenario.get("settings"))
    CUSTOM_WORDS[:] = scenario.get("custom_words") or []
    clear_rust_parse_options_cache()
    MemoryBackend._region_caches.clear()
    TmdbCache().clear()
    MoviePilotServerHelper.clear_recognize_share_state()
    reset_limiters()
    UA_COUNTER[0] = 0
    SLEEPS.clear()
    SHARE_HITS.clear()
    MODULE_ERRORS.clear()
    EVENTS.clear()
    EVENT_MANAGER.configure(scenario.get("plugin"))
    tmdb_module = TheMovieDbModule()
    tmdb_module.init_module()
    douban_module = DoubanModule()
    douban_module.init_module()
    CATALOG.modules = [tmdb_module, douban_module]
    proxy.configure(scenario.get("routes") or [], scenario.get("drop_hosts") or {})
    results = []
    for index, call in enumerate(scenario["calls"]):
        CALL_INDEX[0] = index
        try:
            value = await run_call(call)
            results.append({"value": value})
        except Exception as err:
            results.append({"raises": type(err).__name__, "message": str(err)})
    with proxy.lock:
        log = [normalize_entry(entry) for entry in proxy.log]
        unmatched = list(proxy.unmatched)
    if unmatched and not scenario.get("allow_unmatched"):
        raise SystemExit(f"场景 {scenario['name']} 有未匹配的请求：{unmatched}")
    return {"requests": log, "results": results, "module_errors": list(MODULE_ERRORS), "events": list(EVENTS),
            "share_hits": list(SHARE_HITS), "cache": cache_state(), "sleeps": list(SLEEPS)}


async def main():
    out = {"scenarios": []}
    for scenario in payload["scenarios"]:
        out["scenarios"].append(await run_scenario(scenario))
    tmdb_cache = TmdbCache()
    out["constants"] = {
        "user_agent": "<user_agent>",
        "normal_user_agent": settings.NORMAL_USER_AGENT,
        "tmdb_cache_ttl": tmdb_cache.ttl,
        "tmdb_cache_maxsize": tmdb_cache.maxsize,
        "empty_result_cache_ttl": settings.EMPTY_RESULT_CACHE_TTL,
        "tmdb_locale": settings.TMDB_LOCALE,
        "tmdb_image_domain": settings.TMDB_IMAGE_DOMAIN,
        "report_cache_maxsize": MoviePilotServerHelper._RECOGNIZE_REPORT_CACHE_MAXSIZE,
        "report_cache_ttl": MoviePilotServerHelper._RECOGNIZE_REPORT_CACHE_TTL,
        "report_backoff": [MoviePilotServerHelper._RECOGNIZE_REPORT_MIN_BACKOFF,
                           MoviePilotServerHelper._RECOGNIZE_REPORT_DEFAULT_BACKOFF,
                           MoviePilotServerHelper._RECOGNIZE_REPORT_MAX_BACKOFF],
        "report_backoff_statuses": sorted(MoviePilotServerHelper._RECOGNIZE_BACKOFF_STATUSES),
        "share_path": MoviePilotServerHelper._RECOGNIZE_SHARE_PATH,
        "user_uid_header": MoviePilotServerHelper.USER_UID_HEADER,
        "defaults": {key: value for key, value in DEFAULTS.items()},
    }
    out["python"] = ".".join(map(str, sys.version_info[:3]))
    return out


result = asyncio.run(main())
sys.stdout = sys.__stdout__
print(json.dumps(result, ensure_ascii=True))
'''

# ---------------------------------------------------------------------------
# 场景构造辅助
# ---------------------------------------------------------------------------


def _load_douban_exporter() -> Any:
    """复用豆瓣契约脚本里的合成数据（进击的巨人搜索、详情与演职员）。"""
    spec = importlib.util.spec_from_file_location("export_douban_contract", SCRIPTS / "export_douban_contract.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


DOUBAN_EXPORT = _load_douban_exporter()
MATERIAL = {
    "tmdb": json.loads(TMDB_MATERIAL_PATH.read_text(encoding="utf-8"))["tmdb"],
    "douban": json.loads(DOUBAN_MATERIAL_PATH.read_text(encoding="utf-8"))["douban"],
}
TMDB = "api.themoviedb.org"
FRODO = "frodo.douban.com"
SERVER = "mp-server.example"
SHARE = "share.example"
MOVIE = "电影"
TV = "电视剧"
TMDB_SRC = "themoviedb"
DOUBAN_SRC = "douban"
SHARE_PATH = "/recognize/share"
CUSTOM_SHARE_PATH = "/api/recognize"

# 基线设置：默认关闭共享识别，避免无关场景发出共享请求；共享场景显式开启。
BASELINE = {
    "RECOGNIZE_SOURCE": TMDB_SRC,
    "SEARCH_SOURCE": "themoviedb,douban",
    "MEDIA_RECOGNIZE_SHARE": False,
    "MEDIA_RECOGNIZE_SHARE_API": "",
    "MP_SERVER_HOST": MP_SERVER_HOST,
    "RECOGNIZE_PLUGIN_FIRST": False,
    "TMDB_LOCALE": "zh",
}
SHARE_ON = {"MEDIA_RECOGNIZE_SHARE": True}


def ok(group: str, name: str) -> dict[str, Any]:
    """引用素材的 200 响应。"""
    return {"status": 200, "material": f"{group}/{name}"}


def js(body: Any, status: int = 200, **extra: Any) -> dict[str, Any]:
    """内联 JSON 响应。"""
    return {"status": status, "json": body, **extra}


TMDB_NOT_FOUND = {"status": 404, "material": "tmdb/not_found"}
EMPTY_SEARCH = js({"page": 1, "results": [], "total_pages": 0, "total_results": 0})


def route(host: str, path: str, *responses: dict[str, Any], **params: str) -> dict[str, Any]:
    entry: dict[str, Any] = {"host": host, "path": path, "responses": list(responses)}
    if params:
        entry["params"] = params
    return entry


def tmdb(path: str, *responses: dict[str, Any], **params: str) -> dict[str, Any]:
    return route(TMDB, f"/3{path}", *responses, **params)


def frodo(path: str, *responses: dict[str, Any], **params: str) -> dict[str, Any]:
    return route(FRODO, f"/api/v2{path}", *responses, **params)


def server(*responses: dict[str, Any], **params: str) -> dict[str, Any]:
    return route(SERVER, SHARE_PATH, *responses, **params)


def share_item(source: str, media_id: str, mtype: str | None, **extra: Any) -> dict[str, Any]:
    item: dict[str, Any] = {"media_source": source, "media_id": media_id}
    if mtype is not None:
        item["type"] = mtype
    return js({"code": 0, "data": {"item": {**item, **extra}}})


SHARE_MISS = js({"code": 0, "data": {"item": None}})
REPORT_OK = js({"code": 0, "message": "ok"})


def title(text: str, **extra: Any) -> dict[str, Any]:
    return {"title": text, **extra}


def recognize(meta: dict[str, Any] | None = None, **kwargs: Any) -> dict[str, Any]:
    """ChainBase.async_recognize_media（chain="media" 时用 MediaChain 的同名入口）。"""
    return {"target": "recognize_media", "meta": meta, **kwargs}


def by_meta(meta: dict[str, Any], **kwargs: Any) -> dict[str, Any]:
    return {"target": "recognize_by_meta", "meta": meta, **kwargs}


def by_path(path: str, **kwargs: Any) -> dict[str, Any]:
    return {"target": "recognize_by_path", "path": path, **kwargs}


def settings(**values: Any) -> dict[str, Any]:
    return {"target": "settings", "settings": values}


CLEAR = {"target": "clear_cache"}


def scenario(name: str, description: str, calls: list[dict[str, Any]], routes: list[dict[str, Any]] | None = None,
             **extra: Any) -> dict[str, Any]:
    return {"name": name, "description": description, "calls": calls, "routes": routes or [], **extra}


# ---- 常用路由
FIGHT_CLUB_TITLE = "Fight.Club.1999.1080p.BluRay.x264-WiKi"
FIGHT_CLUB = [tmdb("/search/movie", ok("tmdb", "search_movie_fight_club"), query="Fight Club", year="1999"),
              tmdb("/movie/550", ok("tmdb", "movie_550"))]
BREAKING_BAD_SEARCH = js({"page": 1, "results": [{
    "adult": False, "backdrop_path": "/tsRy63Mu5cu8etL1X7ZLyf7UP1M.jpg", "first_air_date": "2008-01-20",
    "genre_ids": [18, 80], "id": 1396, "name": "绝命毒师", "origin_country": ["US"], "original_language": "en",
    "original_name": "Breaking Bad", "overview": "", "popularity": 93.4, "poster_path": "/ztkUQFLlC19CCMYHW9o1zWhJRNq.jpg",
    "vote_average": 8.9, "vote_count": 16000}], "total_pages": 1, "total_results": 1})
BREAKING_BAD = [tmdb("/search/tv", BREAKING_BAD_SEARCH, query="Breaking Bad"), tmdb("/tv/1396", ok("tmdb", "tv_1396"))]
AOT_GROUP = "645589ac5b4fed0185ce7d2b"
AOT_TYPE6_GROUPS = ("61dc7c554da3d400192ee3ff", AOT_GROUP, "650d9fa693db92011bb85cd2", "66cd15ff5b846d32524101ec")
AOT = [tmdb("/search/tv", ok("tmdb", "search_tv_shingeki")), tmdb("/tv/1429", ok("tmdb", "tv_1429")),
       tmdb(f"/tv/episode_group/{AOT_GROUP}", ok("tmdb", "episode_group_645589ac"))] + \
    [tmdb(f"/tv/episode_group/{group}", TMDB_NOT_FOUND) for group in AOT_TYPE6_GROUPS if group != AOT_GROUP]
DUNE_DOUBAN = [frodo("/search/weixin", ok("douban", "search_dune")),
               frodo("/movie/3001114", ok("douban", "movie_3001114")),
               frodo("/movie/3001114/celebrities", ok("douban", "movie_3001114_celebrities"))]
AOT_DOUBAN = [frodo("/search/weixin", js(DOUBAN_EXPORT.AOT_SEARCH)),
              frodo("/tv/26816519", js(DOUBAN_EXPORT.AOT_S2_DETAIL)),
              frodo("/tv/26816519/celebrities", js(DOUBAN_EXPORT.AOT_S2_CELEBRITIES))]


def tmdb_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "tmdb_movie_title",
        "RECOGNIZE_SOURCE=themoviedb：标题解析 → 电影搜索（带年份）→ 搜索结果无 genres 时补查详情 → 投影；"
        "第二次同标题命中识别缓存（详情来自 TMDB 请求缓存，不发请求）；cache=False 跳过两级缓存读取重新请求。",
        [recognize(title(FIGHT_CLUB_TITLE)), recognize(title(FIGHT_CLUB_TITLE)),
         recognize(title(FIGHT_CLUB_TITLE), cache=False)],
        FIGHT_CLUB,
    ))
    out.append(scenario(
        "tmdb_tv_title",
        "剧集标题（S01E02）：剧集搜索 → 详情 → 季集、季年份、剧集组投影；元数据类型保持电视剧。",
        [recognize(title("Breaking.Bad.S01E02.720p.BluRay.x264-DEMAND"))],
        BREAKING_BAD,
    ))
    out.append(scenario(
        "tmdb_tv_type6_group_years",
        "剧集带 type=6 剧集组：逐个查询剧集组并用首集播出年份覆盖季年份（查询失败的组忽略）。",
        [recognize(title("进击的巨人.S01E03.1080p.WEB-DL"))],
        AOT,
    ))
    out.append(scenario(
        "tmdb_tv_explicit_episode_group",
        "指定剧集组：先取剧集组季列表，识别结果的季、集、季年份与剧集组按剧集组填充。",
        [recognize(title("进击的巨人.S01E03.1080p.WEB-DL"), episode_group=AOT_GROUP)],
        AOT,
    ))
    out.append(scenario(
        "tmdb_explicit_id",
        "显式 TMDB 标识（无元数据）：指定类型直接查详情；未指定类型时剧集与电影都查；"
        "非数字标识、只有标识没有来源、只有来源没有标识均不发请求返回 None；详情 404 时识别失败且不写缓存。",
        [recognize(None, media_source=TMDB_SRC, media_id="550", mtype=MOVIE),
         recognize(None, media_source=TMDB_SRC, media_id="550"),
         recognize(None, media_source=TMDB_SRC, media_id="abc"),
         recognize(None, media_id="550"),
         recognize(None, media_source=TMDB_SRC),
         recognize(None, media_source=TMDB_SRC, media_id="990001", mtype=MOVIE)],
        [tmdb("/movie/550", ok("tmdb", "movie_550")), tmdb("/tv/550", TMDB_NOT_FOUND),
         tmdb("/movie/990001", TMDB_NOT_FOUND)],
    ))
    out.append(scenario(
        "tmdb_explicit_id_with_meta",
        "MediaChain.recognize_by_meta 指定 TMDB 标识：元数据被改写为该身份并用身份作缓存键；"
        "类型与结果不符时由入口拒绝；再次识别命中按标识缓存。",
        [by_meta(title(FIGHT_CLUB_TITLE), media_source=TMDB_SRC, media_id="550"),
         by_meta(title(FIGHT_CLUB_TITLE), media_source=TMDB_SRC, media_id="550", mtype=MOVIE),
         by_meta(title("Breaking.Bad.S01E02.720p"), media_source=TMDB_SRC, media_id="550", mtype=TV)],
        [tmdb("/movie/550", ok("tmdb", "movie_550")), tmdb("/tv/550", TMDB_NOT_FOUND)],
    ))
    out.append(scenario(
        "tmdb_not_recognized_negative_cache",
        "搜索全部确认无结果：写入短期负缓存 {id: 0}，返回 None；再次识别命中负缓存不发请求；"
        "cache=False 时重新请求。",
        [recognize(title("Nonexistent.Movie.2001.1080p")), recognize(title("Nonexistent.Movie.2001.1080p")),
         recognize(title("Nonexistent.Movie.2001.1080p"), cache=False)],
        [tmdb("/search/movie", EMPTY_SEARCH), tmdb("/search/tv", EMPTY_SEARCH), tmdb("/search/multi", EMPTY_SEARCH)],
    ))
    out.append(scenario(
        "tmdb_api_error_isolated",
        "TMDB 返回业务错误（无效 Key）：名称匹配的每一步都吞掉错误继续下一步，全部失败按网络错误处理，"
        "识别返回 None，不写负缓存，再次识别重新请求。",
        [recognize(title(FIGHT_CLUB_TITLE)), recognize(title(FIGHT_CLUB_TITLE))],
        [tmdb(path, {"status": 401, "material": "tmdb/invalid_api_key"})
         for path in ("/search/movie", "/search/tv", "/search/multi")],
    ))
    out.append(scenario(
        "tmdb_no_name",
        "元数据没有名称（纯数字/空标题）：TMDB 模块拒绝识别，返回 None，不发请求。",
        [recognize(title("1080p")), recognize(title(""))],
        [],
    ))
    return out


def douban_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "douban_source_title",
        "RECOGNIZE_SOURCE=douban 且 ChainBase 未指定来源：TMDB 模块不处理，豆瓣按名称匹配；元数据类型未知时"
        "豆瓣匹配不到，指定电影类型后命中并查详情，投影为豆瓣身份。",
        [recognize(title("沙丘.Dune.2021.2160p.WEB-DL")), recognize(title("沙丘.Dune.2021.2160p.WEB-DL"), mtype=MOVIE)],
        DUNE_DOUBAN,
        settings={"RECOGNIZE_SOURCE": DOUBAN_SRC},
    ))
    out.append(scenario(
        "douban_explicit_id",
        "显式豆瓣标识：不受识别来源限制直接查详情；MediaChain.recognize_by_meta 指定豆瓣来源按名称识别；"
        "详情响应不是 JSON 时豆瓣模块抛出异常，由调度器隔离，识别返回 None。",
        [recognize(None, media_source=DOUBAN_SRC, media_id="3001114"),
         by_meta(title("沙丘.Dune.2021.2160p.WEB-DL"), media_source=DOUBAN_SRC, mtype=MOVIE),
         recognize(None, media_source=DOUBAN_SRC, media_id="3001115")],
        DUNE_DOUBAN + [frodo("/movie/3001115", {"status": 200, "text": "<html>验证</html>",
                                                "content_type": "text/html; charset=utf-8"})],
    ))
    out.append(scenario(
        "douban_tv_season",
        "豆瓣剧集按季标题匹配（第二季）：季号来自元数据，豆瓣投影补齐季、季年份、类型。",
        [recognize(title("进击的巨人 第二季 第03集"))],
        AOT_DOUBAN,
        settings={"RECOGNIZE_SOURCE": DOUBAN_SRC},
    ))
    out.append(scenario(
        "mediachain_primary_source",
        "MediaChain 未指定来源时固定使用 TMDB 主来源：即使 RECOGNIZE_SOURCE=douban 也走 TMDB。",
        [by_meta(title(FIGHT_CLUB_TITLE)), recognize(title(FIGHT_CLUB_TITLE), chain="media")],
        FIGHT_CLUB,
        settings={"RECOGNIZE_SOURCE": DOUBAN_SRC},
    ))
    return out


def fallback_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "plugin_help_after_native_miss",
        "原生识别未命中后请求辅助识别（NameRecognize）：插件给出新名称与年份，改写元数据后重新识别成功。",
        [by_meta(title("F.C.1999.1080p.BluRay"))],
        [tmdb("/search/movie", EMPTY_SEARCH, query="F C"), tmdb("/search/tv", EMPTY_SEARCH),
         tmdb("/search/multi", EMPTY_SEARCH)] + FIGHT_CLUB,
        plugin={"name.recognize": [{"name": "Fight Club", "year": "1999"}]},
    ))
    out.append(scenario(
        "plugin_first_same_name",
        "RECOGNIZE_PLUGIN_FIRST=True：先请求辅助识别；结果与原始名称、年份一致时不重新识别，回退原生识别。"
        "辅助识别给出 Unknown 或无名称时同样回退。",
        [by_meta(title(FIGHT_CLUB_TITLE)), by_meta(title(FIGHT_CLUB_TITLE))],
        FIGHT_CLUB,
        settings={"RECOGNIZE_PLUGIN_FIRST": True},
        plugin={"name.recognize": [{"name": "Fight Club", "year": "1999"}, {"name": "Unknown"}]},
    ))
    out.append(scenario(
        "plugin_help_season_episode",
        "辅助识别给出季集：元数据改为电视剧并带季集号后重新识别。",
        [by_meta(title("BB.2008.720p"))],
        [tmdb("/search/movie", EMPTY_SEARCH), tmdb("/search/tv", EMPTY_SEARCH, query="Bb"),
         tmdb("/search/multi", EMPTY_SEARCH)] + BREAKING_BAD,
        plugin={"name.recognize": [{"name": "Breaking.Bad", "year": "2008/2009", "season": "1", "episode": 2}]},
    ))
    out.append(scenario(
        "plugin_media_recognize_supplement",
        "原生模块未给出身份时广播 MediaRecognize：插件结果带完整身份时采信（不投影 tmdb_info）；"
        "缺少数据源或类型非法时忽略，返回 None。",
        [recognize(title("Nonexistent.Movie.2001.1080p")),
         recognize(title("Nonexistent.Movie.2001.1080p")),
         recognize(title("Nonexistent.Movie.2001.1080p"))],
        [tmdb("/search/movie", EMPTY_SEARCH), tmdb("/search/tv", EMPTY_SEARCH), tmdb("/search/multi", EMPTY_SEARCH)],
        plugin={"media.recognize": [
            {"mediainfo": {"media_source": "bangumi", "media_id": "1234", "title": "插件条目", "year": "2001",
                           "vote_average": 7.5, "names": ["别名"], "custom_field": 1}},
            {"mediainfo": {"media_id": "1234", "title": "缺来源"}},
            {"mediainfo": {"media_source": "bangumi", "media_id": "1234", "type": "动画"}},
        ]},
    ))
    return out


def path_scenarios() -> list[dict[str, Any]]:
    return [
        scenario(
            "path_movie",
            "MediaChain.recognize_by_path：文件名与上级目录合并解析后识别（电影）。",
            [by_path("/media/movies/Fight Club (1999)/Fight.Club.1999.1080p.BluRay.mkv")],
            FIGHT_CLUB,
        ),
        scenario(
            "path_tv",
            "路径识别电视剧：季目录与剧集目录合并，识别结果带季集投影；未识别的路径返回元数据与 None。",
            [by_path("/media/tv/Breaking Bad/Season 1/Breaking.Bad.S01E01.mkv"),
             by_path("/media/tv/Unknown Show/Season 1/Unknown.Show.S01E01.mkv")],
            BREAKING_BAD + [tmdb("/search/tv", EMPTY_SEARCH, query="Unknown Show")],
        ),
    ]


def custom_words_scenarios() -> list[dict[str, Any]]:
    return [
        scenario(
            "custom_words_global",
            "全局识别词替换片名后再识别；元数据记录 apply_words；调用级识别词（含 @global 引用）覆盖全局规则。",
            [recognize(title("FC.1999.1080p.BluRay")),
             recognize(title("XYZ.Movie.1999.1080p", custom_words=["XYZ\\.Movie => Fight.Club", "@global"]))],
            FIGHT_CLUB,
            custom_words=["FC => Fight Club"],
        ),
    ]


def share_scenarios() -> list[dict[str, Any]]:
    out = []
    # 名称搜索全部为空（不限查询词）；与 FIGHT_CLUB（限定查询词）同用时放在其后
    movie_search = [tmdb(path, EMPTY_SEARCH) for path in ("/search/movie", "/search/tv", "/search/multi")]
    out.append(scenario(
        "share_disabled",
        "MEDIA_RECOGNIZE_SHARE 关闭：识别失败不查询共享服务；识别成功也不上报。",
        [recognize(title("Nonexistent.Movie.2001.1080p"), mtype=MOVIE), recognize(title(FIGHT_CLUB_TITLE))],
        FIGHT_CLUB + movie_search,
    ))
    out.append(scenario(
        "share_report_after_success",
        "本地识别成功后上报（POST JSON，带安装实例 UID 与 User-Agent）；命中识别缓存的结果不上报；"
        "cache=False 再次识别时指纹命中进程内去重，不再发请求；显式标识识别不上报。",
        [recognize(title(FIGHT_CLUB_TITLE)), recognize(title(FIGHT_CLUB_TITLE)),
         recognize(title(FIGHT_CLUB_TITLE), cache=False),
         by_meta(title(FIGHT_CLUB_TITLE), media_source=TMDB_SRC, media_id="550")],
        FIGHT_CLUB + [tmdb("/tv/550", TMDB_NOT_FOUND), server(REPORT_OK)],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_report_tv_season",
        "剧集上报：类型 tv、季号取元数据起始季，元数据没有年份时取识别结果年份。",
        [recognize(title("Breaking.Bad.S01E02.720p.BluRay.x264-DEMAND"))],
        BREAKING_BAD + [server(REPORT_OK)],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_query_hit",
        "本地识别失败（写入负缓存）后查询共享服务命中：按共享身份重新识别，回填正缓存覆盖负缓存，记录一次共享命中；"
        "命中的指纹记入去重表，随后的上报不再发请求；再次识别命中本地缓存，不再查询。",
        [recognize(title("Fight.Klub.1999.1080p"), mtype=MOVIE), recognize(title("Fight.Klub.1999.1080p"), mtype=MOVIE)],
        movie_search + [tmdb("/movie/550", ok("tmdb", "movie_550")),
                        server(share_item(TMDB_SRC, "550", "movie", keyword="Fight Klub", season=None))],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_query_hit_douban",
        "共享结果为豆瓣身份：按豆瓣标识查详情；TMDB 缓存不回填；中文类型取值（电影）也能识别；共享命中计数一次。",
        [recognize(title("Dune.Part.One.2021.2160p"), mtype=MOVIE)],
        movie_search + [server(share_item(DOUBAN_SRC, "3001114", MOVIE))] + DUNE_DOUBAN[1:],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_query_tv_params",
        "剧集查询参数：keyword 取原始名称、type=tv、season 取起始季、无年份时不带 year；共享身份没有类型时沿用请求类型。",
        [recognize(title("Unknown.Show.S02E01.720p"))],
        [tmdb("/search/tv", EMPTY_SEARCH), tmdb("/tv/1396", ok("tmdb", "tv_1396")),
         server(share_item(TMDB_SRC, "1396", None))],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_miss_then_report",
        "元数据类型未知且未指定类型时不查询共享服务；指定类型后查询未命中（item 为空），结果为 None 不计数；"
        "随后另一个标题本地识别成功并上报。",
        [recognize(title("Nonexistent.Movie.2001.1080p")), recognize(title("Nonexistent.Movie.2001.1080p"), mtype=MOVIE),
         recognize(title(FIGHT_CLUB_TITLE))],
        [tmdb("/search/movie", EMPTY_SEARCH, query="Nonexistent Movie"), tmdb("/search/tv", EMPTY_SEARCH),
         tmdb("/search/multi", EMPTY_SEARCH)] + FIGHT_CLUB +
        [server(SHARE_MISS, keyword="Nonexistent Movie"), route(SERVER, SHARE_PATH, REPORT_OK)],
        settings=SHARE_ON,
    ))
    failures = [
        ("Movie.A.2001", js({"code": 500, "message": "服务端错误"}, status=500)),
        ("Movie.B.2001", {"status": 200, "text": "<html>bad gateway</html>", "content_type": "text/html"}),
        ("Movie.C.2001", js({"code": 1, "message": "未找到"})),
        ("Movie.D.2001", js({"code": 0, "data": {"item": ["not", "dict"]}})),
        ("Movie.E.2001", js({"code": 0, "data": None})),
        ("Movie.F.2001", js({"code": 0, "data": {"item": {"media_source": "themoviedb", "media_id": "0"}}})),
        ("Movie.G.2001", js({"code": 0, "data": {"item": {"media_source": "Unknown Source!", "media_id": "1"}}})),
        ("Movie.K.2001", js({"code": 0}, status=404)),
        ("Movie.L.2001", js({"code": "0", "data": {"item": {"media_source": "themoviedb", "media_id": "550"}}})),
    ]
    routes = list(movie_search)
    for name, response in failures:
        routes.append(server(response, keyword=name.replace(".", " ").rsplit(" ", 1)[0]))
    out.append(scenario(
        "share_query_failures",
        "共享查询失败的各种响应：非 200、非 JSON、业务码非 0（含字符串 \"0\"）、item 非对象、data 为空、"
        "身份无效（0/非法来源）都返回 None，不计数。",
        [recognize(title(f"{name}.1080p"), mtype=MOVIE) for name, _ in failures],
        routes,
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_query_raises",
        "共享查询响应 JSON 顶层不是对象（列表）或 data 不是对象：Python 在解析时抛出 AttributeError，异常穿出识别链。",
        [recognize(title("Movie.H.2001.1080p"), mtype=MOVIE), recognize(title("Movie.I.2001.1080p"), mtype=MOVIE)],
        movie_search + [server(js([1, 2]), keyword="Movie H"), server(js({"code": 0, "data": ["x"]}), keyword="Movie I")],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_query_connection_error",
        "共享服务连接失败：查询返回 None，识别结果为 None。",
        [recognize(title("Movie.J.2001.1080p"), mtype=MOVIE)],
        movie_search,
        settings=SHARE_ON,
        drop_hosts={SERVER: 10},
    ))
    out.append(scenario(
        "share_report_failures_and_backoff",
        "上报失败：业务码非 0 与非 200 返回 False 且不记指纹（重复识别会再次上报）；429 带 Retry-After 进入退避，"
        "退避期内的上报直接返回 False 不发请求。",
        [recognize(title(FIGHT_CLUB_TITLE), cache=False), recognize(title(FIGHT_CLUB_TITLE), cache=False),
         recognize(title(FIGHT_CLUB_TITLE), cache=False), recognize(title(FIGHT_CLUB_TITLE), cache=False)],
        FIGHT_CLUB + [server(js({"code": 1, "message": "拒绝"}), js({"message": "失败"}, status=500),
                             js({"code": 429}, status=429, headers={"Retry-After": "5"}))],
        settings=SHARE_ON,
    ))
    out.append(scenario(
        "share_custom_api",
        "MEDIA_RECOGNIZE_SHARE_API 自定义地址（去掉末尾斜杠）：非中心服务地址不带 UID 与中心 User-Agent；"
        "查询与上报都发往该地址。",
        [recognize(title("Nonexistent.Movie.2001.1080p"), mtype=MOVIE), recognize(title(FIGHT_CLUB_TITLE))],
        FIGHT_CLUB + movie_search + [route(SHARE, CUSTOM_SHARE_PATH, SHARE_MISS, REPORT_OK)],
        settings={**SHARE_ON, "MEDIA_RECOGNIZE_SHARE_API": CUSTOM_SHARE_API},
    ))
    out.append(scenario(
        "share_skipped_for_explicit_source",
        "请求指定了来源时不查询共享服务（即使本地未识别）；share_meta 单独提供时用它的名称作关键字上报。",
        [recognize(title("Nonexistent.Movie.2001.1080p"), media_source=TMDB_SRC, mtype=MOVIE),
         recognize(title(FIGHT_CLUB_TITLE), share_meta=title("搏击俱乐部.1999.1080p"))],
        FIGHT_CLUB + movie_search + [server(REPORT_OK)],
        settings=SHARE_ON,
    ))
    return out


def build_payload() -> list[dict[str, Any]]:
    scenarios = tmdb_scenarios() + douban_scenarios() + fallback_scenarios() + path_scenarios() + \
        custom_words_scenarios() + share_scenarios()
    names = [s["name"] for s in scenarios]
    if len(set(names)) != len(names):
        raise SystemExit("场景名重复")
    return scenarios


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
        "packages": {name: metadata.version(name) for name in
                     ("httpx2", "requests", "cachetools", "pydantic", "cn2an", "moviepilot-rust")},
        **extra,
    }


def _run_child(python_repo: str, scenarios: list[dict[str, Any]]) -> dict[str, Any]:
    tmp = tempfile.mkdtemp(prefix="mprecognize-")
    try:
        os.mkdir(os.path.join(tmp, "config"))
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": os.path.join(tmp, "config"),
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        payload = {"python_repo": python_repo, "tmp": tmp, "material": MATERIAL, "fake_key": FAKE_KEY,
                   "fake_key2": FAKE_KEY2, "fake_uid": FAKE_UID, "load_ts": LOAD_TS, "baseline": BASELINE,
                   "scenarios": scenarios}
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


def _used_materials(scenarios: list[dict[str, Any]]) -> dict[str, Any]:
    used: set[str] = set()
    for item in scenarios:
        for entry in item["routes"]:
            for response in entry["responses"]:
                if "material" in response:
                    used.add(response["material"])
    out: dict[str, Any] = {}
    for ref in sorted(used):
        group, name = ref.split("/", 1)
        out[ref] = MATERIAL[group][name]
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
    common = {"fake_api_key": FAKE_KEY, "fake_api_key2": FAKE_KEY2, "fake_user_uid": FAKE_UID,
              "load_ts": LOAD_TS, "call_ts": CALL_TS, "timezone": TIMEZONE, "baseline_settings": BASELINE,
              "materials": ["scripts/fixtures/tmdb_fanart_material.json", "scripts/fixtures/douban_material.json"],
              "constants": recorded["constants"]}
    cases = [{**item, **record} for item, record in zip(scenarios, recorded["scenarios"], strict=True)]
    _write(output / "scenarios.json", {
        "meta": _meta(python_repo, recorded["python"], {
            **common, "count": len(cases), "calls": sum(len(c["calls"]) for c in cases),
            "requests": sum(len(c["requests"]) for c in cases)}),
        "materials": _used_materials(scenarios),
        "scenarios": cases,
    })
    print(f"识别链场景 {len(cases)} 个（{sum(len(c['calls']) for c in cases)} 次调用、"
          f"{sum(len(c['requests']) for c in cases)} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
