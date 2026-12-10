#!/usr/bin/env python3
"""
从 Python 版导出豆瓣客户端回放契约（工单 #35）。

    /path/to/MoviePilot/.venv/bin/python scripts/export_douban_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/douban

做法与 ``export_media_contract.py`` 相同：子进程（``-I -B -X utf8``，临时 ``CONFIG_DIR``）里启动本地
mock 代理（CONNECT + 自签证书终止 TLS），按场景脚本返回响应并记录每个请求。Python 的真实代码
（``DoubanApi`` 的签名、请求、缓存与响应处理，``DoubanModule`` 的匹配、详情、搜索、人物、推荐、
补图与识别）照常请求 ``https://frodo.douban.com``、``https://api.douban.com`` 与
``https://movie.douban.com``。

为让录制可复现、不出网，子进程只做以下测试接线（不改动被测逻辑）：

- **代理**：豆瓣客户端本身不传代理，而 Python 的共享传输层不读取环境变量代理，所以把
  ``apiv2.AsyncRequestUtils`` / 模块里的 ``RequestUtils`` 换成固定传入 ``proxies=mock`` 的同名工厂；
  另把 ``socket.getaddrinfo`` 限制为只解析本机地址，任何漏网请求都会失败而不是出网。
- **时间**：``apiv2.datetime`` 换成 ``now()`` 固定为 2026-12-10 的子类（调用时取值的 ``_ts``）；
  各接口 ``ts`` 参数在模块加载时求值的默认值改成 ``20261209``（与调用时日期不同，便于区分两种来源）。
- **User-Agent 选择**：``apiv2.choice`` 换成按调用次数轮转的选择器（每个场景从 0 开始）。
- **密钥**：``DoubanApi._api_key`` / ``_api_key2`` 换成假值；签名密钥 ``_api_secret_key`` 保持原值
  （它与两个 Key 都是 Python 源码里公开的 Frodo 客户端常量；units.json 只记录三者的 SHA-256）。
- **重试等待**：``app.runtime.execution`` 里的 ``asyncio`` 换成代理对象，``sleep`` 只记录秒数不真正等待。
- **限流器**：每个场景开始前把 ``douban_info`` / ``match_doubaninfo`` 装饰器里的指数退避限流器复位；
  限流提示里的剩余秒数（真实时钟）在录制中写成 ``<wait>``。
- **搜索来源**：按生产启动流程注入 ``SEARCH_SOURCE`` 提供者。

素材 ``scripts/fixtures/douban_material.json`` 是 2026-12-10 从公开只读接口（Frodo App 接口，Python 源码内置的
公开 Key）抓取的少量原始响应，已裁剪并去掉用户信息；剧集详情、IMDb 查询等其余响应按真实结构构造，写在本脚本里。

输出：
- ``scenarios.json``：接口、缓存、响应处理、限流、重试、匹配、详情、搜索、人物、推荐、补图与识别场景；
- ``units.json``：不发请求的纯函数样例（签名、请求组装、响应分类、匹配与投影规则、``json.loads`` 的错误消息等）与常量；
  ``json_error`` 中 ``{"hex": ...}`` 形式的样例是原始字节（覆盖非 UTF-8 正文）。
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

GENERATOR = "scripts/export_douban_contract.py"
FAKE_KEY = "00000000000000000000000000000000"
FAKE_KEY2 = "11111111111111111111111111111111"
LOAD_TS = "20261209"
CALL_TS = "20261210"
TIMEZONE = "Asia/Shanghai"
MATERIAL_PATH = Path(__file__).resolve().parent / "fixtures" / "douban_material.json"

# ---------------------------------------------------------------------------
# 子进程：mock 代理与场景执行
# ---------------------------------------------------------------------------

CHILD_CODE = r'''
import asyncio
import copy
import datetime
import hashlib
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
from urllib.parse import parse_qsl

payload = json.loads(sys.stdin.read())
python_repo = payload["python_repo"]
tmp = payload["tmp"]
sys.path.insert(0, python_repo)

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

HOSTS = ("frodo.douban.com", "api.douban.com", "movie.douban.com")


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
RECORDED_HEADERS = ("user-agent", "content-type", "accept")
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
    CONNECT 代理 + TLS 终止的脚本化 mock 服务（与 export_media_contract.py 相同）。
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
        tls.sendall(("\r\n".join(head) + "\r\n\r\n").encode("latin-1") + body)


proxy = MockProxy(payload["material"])
PROXY_URL = f"http://127.0.0.1:{proxy.port}"

# 安全网：只允许解析本机地址，漏网的直连请求会失败而不是出网。
_real_getaddrinfo = socket.getaddrinfo


def _local_only_getaddrinfo(host, *args, **kwargs):
    if host not in ("127.0.0.1", "localhost", b"127.0.0.1", b"localhost"):
        raise socket.gaierror(socket.EAI_NONAME, f"blocked {host!r}")
    return _real_getaddrinfo(host, *args, **kwargs)


socket.getaddrinfo = _local_only_getaddrinfo

from app.runtime.config import settings  # noqa: E402
from app.runtime.cache import MemoryBackend  # noqa: E402
from app.runtime import execution as execution_module  # noqa: E402
from app.runtime.rate import BaseRateLimiter  # noqa: E402
from app.schemas.types import MediaSource, MediaType  # noqa: E402
from app.domain.context import MediaInfo  # noqa: E402
from app.domain.media import configure_search_source_provider  # noqa: E402
from app.domain.meta.metabase import MetaBase  # noqa: E402
from app.schemas.context import MediaPerson  # noqa: E402
from app.adapters.network import http as http_module  # noqa: E402
from app.modules import douban as douban_package  # noqa: E402
from app.modules.douban import DoubanModule  # noqa: E402
from app.modules.douban import apiv2  # noqa: E402
from app.modules.douban.apiv2 import DoubanApi  # noqa: E402

configure_search_source_provider(lambda: settings.SEARCH_SOURCE)
logging.disable(logging.CRITICAL)

# 记录每一次简繁转换的输入与输出（调用真实实现），供 Rust 侧以查表方式回放。
ZHCONV_CALLS = {}
_real_convert = douban_package.zhconv_convert


def _recording_convert(text, target):
    value = _real_convert(text, target)
    ZHCONV_CALLS[(text, target)] = value
    return value


douban_package.zhconv_convert = _recording_convert

# ---- 代理接线
_RealAsyncRequestUtils = http_module.AsyncRequestUtils
_RealRequestUtils = http_module.RequestUtils


def _proxied_async(*args, **kwargs):
    kwargs.setdefault("proxies", PROXY_URL)
    return _RealAsyncRequestUtils(*args, **kwargs)


def _proxied_sync(*args, **kwargs):
    kwargs.setdefault("proxies", {"http": PROXY_URL, "https": PROXY_URL})
    return _RealRequestUtils(*args, **kwargs)


apiv2.AsyncRequestUtils = _proxied_async
douban_package.RequestUtils = _proxied_sync

# ---- 时间与 UA 选择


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

# ---- 密钥
REAL_KEYS = {"api_key": DoubanApi._api_key, "api_key2": DoubanApi._api_key2,
             "api_secret_key": DoubanApi._api_secret_key}
DoubanApi._api_key = payload["fake_key"]
DoubanApi._api_key2 = payload["fake_key2"]

# ---- 重试等待只记录
SLEEPS = []


class _AsyncioProxy(types.ModuleType):
    def __getattr__(self, name):
        return getattr(asyncio, name)

    @staticmethod
    async def sleep(delay, result=None):
        SLEEPS.append(delay)
        return result


execution_module.asyncio = _AsyncioProxy("asyncio")


# ---- 限流器复位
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


DEFAULTS = {key: getattr(settings, key) for key in ("SEARCH_SOURCE", "RECOGNIZE_SOURCE")}
WAIT_PATTERN = re.compile(r"\d+\.\d{2} 秒后")


def normalize_message(message):
    return WAIT_PATTERN.sub("<wait> 秒后", message)


def plain(value):
    """
    把 Python 结果转成可比较的 JSON：枚举取值、元组转列表、MediaInfo/MediaPerson 取关键字段。
    """
    if isinstance(value, (MediaType, MediaSource)):
        return value.value
    if isinstance(value, MediaInfo):
        return {
            "douban_info": plain(value.douban_info),
            "type": plain(value.type),
            "title": value.title,
            "season": value.season,
        }
    if isinstance(value, MediaPerson):
        return plain(value.model_dump(exclude_unset=True))
    if isinstance(value, dict):
        return {str(k): plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [plain(v) for v in value]
    return value


def media_type(value):
    return None if value is None else MediaType(value)


def media_source(value):
    if value is None:
        return None
    if isinstance(value, list):
        return tuple(MediaSource(v) for v in value)
    return MediaSource(value)


def make_meta(spec):
    meta = MetaBase("")
    meta.type = MediaType(spec.get("type", "未知"))
    meta.cn_name = spec.get("cn_name")
    meta.en_name = spec.get("en_name")
    meta.year = spec.get("year")
    meta.begin_season = spec.get("begin_season")
    return meta


def meta_state(meta):
    return {"type": meta.type.value, "name": meta.name}


def make_mediainfo(spec):
    info = MediaInfo()
    if spec.get("type"):
        info.type = MediaType(spec["type"])
    info.media_source = MediaSource(spec["media_source"]) if spec.get("media_source") else None
    info.douban_id = spec.get("douban_id")
    info.backdrop_path = spec.get("backdrop_path")
    return info


def apply_settings(overrides):
    for key, value in DEFAULTS.items():
        setattr(settings, key, value)
    for key, value in (overrides or {}).items():
        setattr(settings, key, value)


def module_kwargs(kwargs):
    kwargs = dict(kwargs)
    if "mtype" in kwargs:
        kwargs["mtype"] = media_type(kwargs["mtype"])
    if "media_source" in kwargs:
        kwargs["media_source"] = media_source(kwargs["media_source"])
    return kwargs


async def run_call(call, module):
    kind = call["target"]
    kwargs = dict(call.get("kwargs") or {})
    if kind == "api":
        return await getattr(module.doubanapi, call["method"])(**kwargs)
    if kind == "clear_cache":
        module.clear_cache()
        return None
    if kind == "settings":
        for key, value in call["settings"].items():
            setattr(settings, key, value)
        return None
    if kind == "module":
        method = call["method"]
        kwargs = module_kwargs(kwargs)
        if method == "test":
            return module.test()
        if method in ("async_search_medias", "async_recognize_media"):
            meta = make_meta(kwargs.pop("meta")) if kwargs.get("meta") is not None else kwargs.pop("meta", None)
            if method == "async_search_medias":
                return await module.async_search_medias(meta, **kwargs)
            result = await module.async_recognize_media(meta=meta, **kwargs)
            return {"result": result, "meta": meta_state(meta) if meta is not None else None}
        if method == "async_obtain_images":
            info = make_mediainfo(kwargs["media"])
            result = await module.async_obtain_images(info)
            return None if result is None else {"backdrop_path": result.backdrop_path}
        return await getattr(module, method)(**kwargs)
    raise ValueError(kind)


async def run_scenario(scenario):
    apply_settings(scenario.get("settings"))
    MemoryBackend._region_caches.clear()
    reset_limiters()
    UA_COUNTER[0] = 0
    SLEEPS.clear()
    proxy.configure(scenario.get("routes") or [], scenario.get("drop_connects", 0))
    module = DoubanModule()
    module.init_module()
    results = []
    for call in scenario["calls"]:
        try:
            value = await run_call(call, module)
            results.append({"value": plain(value)})
        except Exception as err:
            results.append({"raises": type(err).__name__, "message": normalize_message(str(err))})
    with proxy.lock:
        log = list(proxy.log)
        unmatched = list(proxy.unmatched)
    if unmatched and not scenario.get("allow_unmatched"):
        raise SystemExit(f"场景 {scenario['name']} 有未匹配的请求：{unmatched}")
    return {"requests": log, "results": results, "sleeps": list(SLEEPS)}


class _Resp:
    def __init__(self, status_code, body):
        self.status_code = status_code
        self._body = body

    def json(self):
        return json.loads(self._body.encode("utf-8"))


def _capture(fn, *args, **kwargs):
    try:
        return {"value": plain(fn(*args, **kwargs))}
    except Exception as err:
        return {"raises": type(err).__name__, "message": str(err)}


def run_units(units):
    out = {}
    api = object.__new__(DoubanApi)
    sign = DoubanApi._DoubanApi__sign
    out["sign"] = [{**spec, "sig": sign(spec["url"], spec["ts"], spec.get("method", "GET"))}
                   for spec in units["sign"]]
    out["prepare_get"] = []
    for spec in units["prepare_get"]:
        url, params = api._prepare_get_request(spec["path"], **spec["kwargs"])
        out["prepare_get"].append({**spec, "url": url, "params": [[k, v] for k, v in params.items()]})
    out["prepare_post"] = []
    for spec in units["prepare_post"]:
        url, params = api._prepare_post_request(spec["path"], **spec["kwargs"])
        out["prepare_post"].append({**spec, "url": url, "params": [[k, v] for k, v in params.items()]})
    out["handle_response"] = [
        {**spec, **_capture(DoubanApi._handle_response,
                            None if spec.get("status") is None else _Resp(spec["status"], spec["body"]))}
        for spec in units["handle_response"]
    ]
    out["classify_detail"] = [{"info": info, **_capture(DoubanModule._classify_douban_detail, info)}
                              for info in units["classify_detail"]]
    out["detail_order"] = [{"mtype": m, "order": plain(DoubanModule._douban_detail_order(media_type(m)))}
                           for m in units["detail_order"]]
    out["search_plan"] = []
    for spec in units["search_plan"]:
        apply_settings({"SEARCH_SOURCE": spec["search_source"]})
        plan = DoubanModule._search_plan(spec["query"], media_source(spec["media_source"]))
        out["search_plan"].append({**spec, "enabled": plan.enabled, "plan_query": plan.query})
    apply_settings({})
    out["prepare_search_names"] = [{"meta": spec, "names": DoubanModule._prepare_search_names(make_meta(spec))}
                                   for spec in units["prepare_search_names"]]
    out["process_imdbid"] = []
    for spec in units["process_imdbid"]:
        result = copy.deepcopy(spec["result"])
        value = DoubanModule._process_imdbid_result(result, "tt0000001")
        out["process_imdbid"].append({"result": spec["result"], "value": plain(value), "after": plain(result)})
    out["process_search"] = []
    for spec in units["process_search"]:
        captured = _capture(DoubanModule._process_search_results, copy.deepcopy(spec["result"]), spec["name"],
                            media_type(spec.get("mtype")), spec.get("year"), spec.get("season"))
        if "message" in captured:
            captured["message"] = normalize_message(captured["message"])
        out["process_search"].append({**spec, **captured})
    out["build_search_medias"] = []
    for spec in units["build_search_medias"]:
        captured = _capture(DoubanModule._build_search_medias_result, make_meta(spec["meta"]),
                            copy.deepcopy(spec["items"]))
        out["build_search_medias"].append({**spec, **captured})
    out["project_person_search"] = [
        {**spec, **_capture(DoubanModule._project_person_search, spec["name"], copy.deepcopy(spec["result"]))}
        for spec in units["project_person_search"]
    ]
    out["celebrity_data"] = []
    for spec in units["celebrity_data"]:
        result = copy.deepcopy(spec["result"])
        captured = _capture(DoubanModule._process_celebrity_data, result)
        out["celebrity_data"].append({**spec, **captured, "after": result})
    out["recommendations"] = [
        {"recommend": spec, **_capture(DoubanModule._process_recommendations, copy.deepcopy(spec))}
        for spec in units["recommendations"]
    ]
    out["merge_celebrities"] = []
    for spec in units["merge_celebrities"]:
        info = copy.deepcopy(spec["info"])
        out["merge_celebrities"].append(
            {**spec, "value": plain(DoubanModule._merge_douban_celebrities(info, copy.deepcopy(spec["celebrities"])))})
    out["douban_images"] = []
    for spec in units["douban_images"]:
        info = make_mediainfo({"douban_id": "1", "backdrop_path": spec.get("backdrop_path")})
        result = DoubanModule._process_douban_images(info, copy.deepcopy(spec["info"]))
        out["douban_images"].append({"info": spec["info"], "before": spec.get("backdrop_path"),
                                     "backdrop_path": result.backdrop_path})
    out["video_plan"] = []
    for spec in units["video_plan"]:
        meta = make_meta(spec["meta"]) if spec.get("meta") is not None else None
        plan = DoubanModule._video_recognition_plan(meta, media_type(spec.get("mtype")), spec.get("douban_id"),
                                                    spec.get("effective_source"))
        entry = {**spec, "plan": None}
        if plan is not None:
            prepared = DoubanModule._prepare_video_plan(plan)
            entry["plan"] = {"media_type": plain(plan.media_type), "douban_id": plan.douban_id,
                             "search_names": list(plan.search_names), "prepared": prepared,
                             "meta_type": plan.meta.type.value if plan.meta is not None else None}
        out["video_plan"].append(entry)
    out["json_error"] = []
    for text in units["json_error"]:
        # 字符串按 UTF-8 编码；{"hex": ...} 表示原始字节（覆盖非 UTF-8 正文）
        raw = bytes.fromhex(text["hex"]) if isinstance(text, dict) else text.encode("utf-8")
        key = {"hex": text["hex"]} if isinstance(text, dict) else {"text": text}
        try:
            value = json.loads(raw)
            out["json_error"].append({**key, "message": None, "value": value})
        except Exception as err:
            out["json_error"].append({**key, "class": type(err).__name__, "message": str(err)})
    for text in units["zhconv"]:
        _recording_convert(text, "zh-hans")
    out["zhconv"] = [{"text": text, "target": target, "value": value}
                     for (text, target), value in sorted(ZHCONV_CALLS.items())]
    out["constants"] = {
        "urls": dict(DoubanApi._urls),
        "user_agents": list(DoubanApi._user_agents),
        "base_url": DoubanApi._base_url,
        "api_url": DoubanApi._api_url,
        "key_sha256": {k: hashlib.sha256(v.encode()).hexdigest() for k, v in REAL_KEYS.items()},
        "cache_maxsize": settings.CONF.douban,
        "cache_ttl": settings.CONF.meta,
        "normal_user_agent": settings.NORMAL_USER_AGENT,
        "limiter": [{"source": l.source, "base_wait": l.base_wait, "max_wait": l.max_wait,
                     "backoff_factor": l.backoff_factor} for l in LIMITERS],
    }
    return out


async def main():
    out = {"scenarios": []}
    for scenario in payload["scenarios"]:
        out["scenarios"].append(await run_scenario(scenario))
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
DM = MATERIAL["douban"]
FRODO = "frodo.douban.com"
API_HOST = "api.douban.com"
MOVIE = "电影"
TV = "电视剧"


def ok(name: str) -> dict[str, Any]:
    """引用素材的 200 响应。"""
    return {"status": 200, "material": f"douban/{name}"}


def js(body: Any, status: int = 200) -> dict[str, Any]:
    """内联 JSON 响应。"""
    return {"status": status, "json": body}


NOT_FOUND = js({"code": 404, "msg": "not_found", "request": "GET /v2/x"}, status=404)
HTML_200 = {"status": 200, "text": "<html><head><title>验证</title></head><body>请登录</body></html>",
            "content_type": "text/html; charset=utf-8"}


def route(path: str, *responses: dict[str, Any], params: dict[str, str] | None = None,
          host: str = FRODO) -> dict[str, Any]:
    entry: dict[str, Any] = {"host": host, "path": path, "responses": list(responses)}
    if params:
        entry["params"] = params
    return entry


def frodo(path: str, *responses: dict[str, Any], **params: str) -> dict[str, Any]:
    return route(f"/api/v2{path}", *responses, params=params or None)


def imdb_route(imdbid: str, *responses: dict[str, Any]) -> dict[str, Any]:
    return route(f"/v2/movie/imdb/{imdbid}", *responses, host=API_HOST)


def api(method: str, **kwargs: Any) -> dict[str, Any]:
    return {"target": "api", "method": method, "kwargs": kwargs}


def module(method: str, **kwargs: Any) -> dict[str, Any]:
    return {"target": "module", "method": method, "kwargs": kwargs}


CLEAR = {"target": "clear_cache"}


def scenario(name: str, description: str, calls: list[dict[str, Any]], routes: list[dict[str, Any]] | None = None,
             **extra: Any) -> dict[str, Any]:
    return {"name": name, "description": description, "calls": calls, "routes": routes or [], **extra}


def search_item(type_name: str, target: Any, target_type: str = "movie") -> dict[str, Any]:
    item: dict[str, Any] = {"layout": "subject", "target": target, "target_type": target_type, "type_name": type_name}
    if isinstance(target, dict) and target.get("id"):
        item["target_id"] = target["id"]
    return item


def subject(sid: str, title: str, year: str | None, **extra: Any) -> dict[str, Any]:
    return {"id": sid, "title": title, "year": year, "card_subtitle": f"{year} / 日本 / 动画", **extra}


def search_page(items: list[dict[str, Any]]) -> dict[str, Any]:
    return {"items": items, "total": len(items), "start": 0, "count": 20}


DUNE_TARGET = next(i["target"] for i in DM["search_dune"]["items"] if i.get("target_id") == "3001114")
AOT_S1 = subject("26584183", "进击的巨人", "2013")
AOT_S2 = subject("26816519", "进击的巨人 第二季", "2017")
AOT_MOVIE = subject("26990214", "进击的巨人", "2030")
AOT_SEARCH = search_page([
    search_item("豆列", {"doulists": []}, "doulist_cards"),
    search_item(MOVIE, AOT_MOVIE),
    search_item(TV, AOT_S2, "tv"),
    search_item(TV, AOT_S1, "tv"),
    search_item("图书", subject("5906052", "進擊的巨人 01", None), "book"),
])
AOT_S2_DETAIL = {
    "id": "26816519", "title": "进击的巨人 第二季", "original_title": "進撃の巨人 Season 2", "year": "2017",
    "type": "tv", "subtype": "tv", "is_tv": True, "pubdate": ["2017-04-01(日本)"], "countries": ["日本"],
    "genres": ["剧情", "动作", "动画"], "episodes_count": 12, "durations": ["24分钟"], "aka": ["Attack on Titan Season 2"],
    "intro": "（示例简介）", "card_subtitle": "2017 / 日本 / 剧情 动作 动画 / 荒木哲郎 / 梶裕贵 石川由依",
    "rating": {"count": 120000, "max": 10, "star_count": 4.5, "value": 9.1},
    "pic": {"large": "https://img1.doubanio.com/view/photo/m_ratio_poster/public/p2000000001.webp",
            "normal": "https://img1.doubanio.com/view/photo/s_ratio_poster/public/p2000000001.webp"},
    "url": "https://movie.douban.com/subject/26816519/", "uri": "douban://douban.com/tv/26816519",
    "directors": [{"id": "1000001", "name": "荒木哲郎"}], "actors": [{"id": "1000002", "name": "梶裕贵"}],
}
AOT_S2_CELEBRITIES = {
    "directors": [{"id": "1000001", "name": "荒木哲郎", "type": "celebrity", "roles": ["导演"],
                   "avatar": {"large": "https://img1.doubanio.com/view/celebrity/l/public/p1.webp",
                              "normal": "https://img1.doubanio.com/view/celebrity/m/public/p1.webp"},
                   "uri": "douban://douban.com/celebrity/1000001?subject_id=26816519"}],
    "actors": [
        {"id": "1000002", "name": "梶裕贵", "latin_name": "Yuki Kaji", "character": "配 艾伦·耶格尔", "type": "celebrity",
         "roles": ["配音", "演员"], "avatar": {"large": "https://img1.doubanio.com/view/celebrity/l/public/p2.webp",
                                            "normal": "https://img1.doubanio.com/view/celebrity/m/public/p2.webp"},
         "uri": "douban://douban.com/celebrity/1000002?subject_id=26816519",
         "url": "https://movie.douban.com/celebrity/1000002/", "title": "梶裕贵（同名）日本配音演员"},
        {"id": "1000003", "name": "石川由依", "character": "配 三笠·阿克曼", "avatar": "https://img1.doubanio.com/a.webp",
         "roles": ["配音"]},
    ],
    "total": 3,
}
IMDB_V2 = {
    "rating": {"max": 10, "average": "7.7", "numRaters": 797605, "min": 0},
    "author": [{"name": "丹尼斯·维伦纽瓦 Denis Villeneuve"}],
    "alt_title": "沙丘 / 沙丘：第一部", "image": "https://img9.doubanio.com/view/photo/s_ratio_poster/public/p2937593964.webp",
    "title": "Dune", "summary": "（示例简介）",
    "attrs": {"year": ["2021"], "movie_type": ["剧情", "科幻", "冒险"]},
    "id": "https://api.douban.com/movie/3001114", "mobile_link": "https://m.douban.com/movie/subject/3001114/",
    "alt": "https://movie.douban.com/movie/3001114", "tags": [{"count": 1000, "name": "科幻"}],
}
PERSON_WORKS = {
    "works": [
        {"roles": ["导演"], "subject": DM["person_27234071"]["modules"][0]["payload"]["collections"][0]["works"][0]["subject"]},
        {"roles": ["导演"], "subject": None},
    ],
    "total": 31, "start": 20, "count": 20,
}
PERSON_WITH_COLLECTION = copy.deepcopy(DM["person_27234071"])
PERSON_WITH_COLLECTION["modules"] = [
    {"type": "work_collections", "payload": {"id": "7001", "collections": []}},
    {"type": "photos", "payload": {"id": "9"}},
    {"type": "work_collections", "payload": {"id": "7001", "collections": []}},
]
PERSON_EMPTY_COLLECTION = copy.deepcopy(DM["person_27234071"])
PERSON_EMPTY_COLLECTION["modules"] = [
    {"type": "work_collections", "payload": {"id": "7002", "collections": []}},
    {"type": "work_collections", "payload": {"id": "", "collections": []}},
]
PHOTOS = DM["movie_3001114_photos"]
DUNE_CELEBRITIES = DM["movie_3001114_celebrities"]
DUNE_DETAIL = DM["movie_3001114"]
RATE_LIMITED_SEARCH = {"msg": "search_access_rate_limit", "localized_message": "访问太频繁", "request": "GET /v2/search"}
RATE_LIMITED_DETAIL = {"msg": "subject_ip_rate_limit", "localized_message": "访问太频繁", "request": "GET /v2/movie"}


# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------


def api_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "api_search_signature_and_ts",
        "关键字搜索：查询参数顺序为 apiKey、业务参数、os_rom、_ts、_sig；未传 ts 时用模块加载日期，显式 ts 原样参与签名；"
        "签名只覆盖路径与 _ts，同一路径不同 ts 签名不同。",
        [api("async_search", keyword="沙丘 2021"),
         api("async_search", keyword="沙丘 2021", ts="20251111"),
         api("async_search", keyword="沙丘 2021", start=20, count=10)],
        [frodo("/search/weixin", ok("search_dune"))],
    ))
    out.append(scenario(
        "api_search_cache_key",
        "GET 缓存：键为（路径，按调用顺序的参数含 _ts），重复调用命中缓存；不同 ts 或分页是不同的键；clear_cache 后重新请求。",
        [api("async_search", keyword="沙丘"), api("async_search", keyword="沙丘"),
         api("async_search", keyword="沙丘", ts=CALL_TS), api("async_search", keyword="沙丘", start=0, count=20),
         CLEAR, api("async_search", keyword="沙丘")],
        [frodo("/search/weixin", ok("search_dune"))],
    ))
    out.append(scenario(
        "api_search_variants",
        "各搜索接口：电影与电视搜索同用 /search/movie（Python 原样），图书、小组搜索，人物搜索在 q 之前带 type=person。",
        [api("async_movie_search", keyword="沙丘"), api("async_tv_search", keyword="沙丘"),
         api("async_book_search", keyword="沙丘"), api("async_group_search", keyword="沙丘"),
         api("async_person_search", keyword="维伦纽瓦")],
        [frodo("/search/movie", js(search_page([search_item(MOVIE, DUNE_TARGET)]))),
         frodo("/search/book", js(search_page([]))),
         frodo("/search/group", js(search_page([]))),
         frodo("/search/subjects", ok("person_search_villeneuve"))],
    ))
    out.append(scenario(
        "api_detail_call_time_ts",
        "详情类接口不带 ts 参数：_ts 取调用时日期；缓存键只有路径，与日期无关。",
        [api("async_movie_detail", subject_id="3001114"), api("async_movie_detail", subject_id="3001114"),
         api("async_tv_detail", subject_id="26816519"), api("async_book_detail", subject_id="35586953"),
         api("async_doulist_detail", subject_id="EC2452NDI")],
        [frodo("/movie/3001114", ok("movie_3001114")),
         frodo("/tv/26816519", js(AOT_S2_DETAIL)),
         frodo("/book/35586953", js({"id": "35586953", "title": "沙丘六部曲"})),
         frodo("/doulist/EC2452NDI", js({"id": "EC2452NDI", "title": "2021年度榜单高分电影精选"}))],
    ))
    out.append(scenario(
        "api_subject_resources",
        "演职员、剧照、推荐（原生 JSON 数组）、豆列条目、人物详情与作品集合（默认 sortby=time、collection_title=影视）。",
        [api("async_movie_celebrities", subject_id="3001114"), api("async_tv_celebrities", subject_id="26816519"),
         api("async_movie_photos", subject_id="3001114"), api("async_tv_photos", subject_id="26816519", start=0, count=5),
         api("async_movie_recommendations", subject_id="3001114"),
         api("async_tv_recommendations", subject_id="26816519"),
         api("async_doulist_items", subject_id="EC2452NDI", start=10, count=10),
         api("async_person_detail", subject_id=27234071),
         api("async_person_work", subject_id=7001),
         api("async_person_work", subject_id=7001, start=20, count=20, sort_by="vote", collection_title="图书")],
        [frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities")),
         frodo("/tv/26816519/celebrities", js(AOT_S2_CELEBRITIES)),
         frodo("/movie/3001114/photos", ok("movie_3001114_photos")),
         frodo("/tv/26816519/photos", js({"photos": [], "total": 0, "start": 0, "count": 5})),
         frodo("/movie/3001114/recommendations", ok("movie_3001114_recommendations")),
         frodo("/tv/26816519/recommendations", js({"items": [{"id": "1", "title": "推荐", "type": "tv"}]})),
         frodo("/doulist/EC2452NDI/items", js({"items": [], "total": 0})),
         frodo("/elessar/subject/27234071", ok("person_27234071")),
         frodo("/elessar/work_collections/7001/works", js(PERSON_WORKS))],
    ))
    out.append(scenario(
        "api_imdbid_post",
        "IMDb 查询：POST https://api.douban.com/v2/movie/imdb/{id}，表单只有 apikey（第二个 Key），不签名、去掉 _ts；"
        "UA 为 NORMAL_USER_AGENT；缓存键含 ts。",
        [api("async_imdbid", imdbid="tt1160419"), api("async_imdbid", imdbid="tt1160419"),
         api("async_imdbid", imdbid="tt1160419", ts=CALL_TS)],
        [imdb_route("tt1160419", js(IMDB_V2))],
    ))
    out.append(scenario(
        "api_response_semantics",
        "响应处理：非 200 → None；业务 code 非 0（含字符串）→ None；code 为 0/\"0\"/false → 原样；JSON 标量 → None；"
        "空字典、空数组原样返回；None 结果不进缓存（重复调用再次请求）。",
        [api("async_movie_detail", subject_id="1"), api("async_movie_detail", subject_id="1"),
         api("async_movie_detail", subject_id="2"), api("async_movie_detail", subject_id="2"),
         api("async_movie_detail", subject_id="3"), api("async_movie_detail", subject_id="4"),
         api("async_movie_detail", subject_id="5"), api("async_movie_detail", subject_id="6"),
         api("async_movie_detail", subject_id="7"), api("async_movie_detail", subject_id="8"),
         api("async_movie_recommendations", subject_id="9"), api("async_movie_detail", subject_id="10")],
        [frodo("/movie/1", NOT_FOUND),
         frodo("/movie/2", js({"code": 1309, "msg": "subject_ip_rate_limit"})),
         frodo("/movie/3", js({"code": "0", "id": "3"})),
         frodo("/movie/4", js({"code": 0, "id": "4"})),
         frodo("/movie/5", js({"code": False, "id": "5"})),
         frodo("/movie/6", js({"code": "1001", "msg": "x"})),
         frodo("/movie/7", js("text")),
         frodo("/movie/8", js({})),
         frodo("/movie/9/recommendations", js([])),
         frodo("/movie/10", js(None))],
    ))
    out.append(scenario(
        "api_invalid_json_raises",
        "200 但正文不是 JSON：抛 JSONDecodeError，不进缓存（第二次调用再次请求）。",
        [api("async_movie_detail", subject_id="11"), api("async_movie_detail", subject_id="11"),
         api("async_search", keyword="x")],
        [frodo("/movie/11", HTML_200), frodo("/search/weixin", {"status": 200, "text": "   ", "content_type": "text/plain"})],
    ))
    out.append(scenario(
        "api_connection_failure",
        "连接失败：返回 None，不进缓存。",
        [api("async_movie_detail", subject_id="12"), api("async_imdbid", imdbid="tt0000012")],
        drop_connects=99,
    ))
    out.append(scenario(
        "api_ua_rotation_and_query_encoding",
        "UA 池只有 3 项（Python 列表第一、二项之间缺逗号被拼接）；关键字按 quote_plus 编码（空格为 +，保留 _.-~），"
        "分页参数为 None 时发送空值。",
        [api("async_search", keyword="Tom & Jerry/阿~*+'x (1)"), api("async_search", keyword="a b", start=None),
         api("async_search", keyword="c", count=None), api("async_search", keyword="d")],
        [frodo("/search/weixin", js(search_page([])))],
    ))
    return out


def module_match_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "match_movie_by_name_year",
        "电影按“名称 年份”搜索，跳过豆列、图书、音乐条目，标题识别名相符且年份相符的电影命中，返回搜索条目 target。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, year="2021")],
        [frodo("/search/weixin", ok("search_dune"), q="沙丘 2021")],
    ))
    out.append(scenario(
        "match_movie_year_or_name_mismatch",
        "年份不符或名称不符：返回空字典；不带年份时搜索词去掉尾部空格。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, year="2020"),
         module("async_match_doubaninfo", name="沙丘行星x", mtype=MOVIE),
         module("async_match_doubaninfo", name="沙丘")],
        [frodo("/search/weixin", ok("search_dune"))],
    ))
    out.append(scenario(
        "match_tv_seasons",
        "剧集：标题识别出的季号与目标季比较（标题无季号按第 1 季）；剧集类型且未指定季时按第 1 季；"
        "未指定类型时剧集条目季号为 1 而目标季为空，永不命中（Python 原样）。",
        [module("async_match_doubaninfo", name="进击的巨人", mtype=TV, season=2),
         module("async_match_doubaninfo", name="进击的巨人", mtype=TV),
         module("async_match_doubaninfo", name="进击的巨人", mtype=TV, year="2017", season=2),
         module("async_match_doubaninfo", name="进击的巨人", mtype=TV, year="2013", season=2),
         module("async_match_doubaninfo", name="进击的巨人"),
         module("async_match_doubaninfo", name="进击的巨人", season=2)],
        [frodo("/search/weixin", js(AOT_SEARCH))],
    ))
    out.append(scenario(
        "match_unknown_type_skips_all",
        "类型为“未知”（真值）时所有电影与剧集条目都被类型过滤掉，返回空字典。",
        [module("async_match_doubaninfo", name="沙丘", mtype="未知", year="2021")],
        [frodo("/search/weixin", ok("search_dune"))],
    ))
    odd = search_page([
        search_item(MOVIE, "not-a-dict"),
        search_item(MOVIE, {"id": "1", "title": "", "year": "2021"}),
        search_item(MOVIE, {"id": "2", "year": "2021"}),
        search_item(MOVIE, {"id": "3", "title": "沙丘", "year": 2021}),
        search_item(MOVIE, {"id": "4", "title": "沙丘", "year": "2021"}),
    ])
    out.append(scenario(
        "match_skips_malformed_items",
        "条目 target 不是对象、标题为空或缺失时跳过；年份为整数时与字符串年份不相等。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, year="2021")],
        [frodo("/search/weixin", js(odd))],
    ))
    out.append(scenario(
        "match_empty_results",
        "搜索无结果（空 items）、无响应（404）或缺少 items：返回空字典。",
        [module("async_match_doubaninfo", name="空", mtype=MOVIE),
         module("async_match_doubaninfo", name="无", mtype=MOVIE),
         module("async_match_doubaninfo", name="缺", mtype=MOVIE)],
        [frodo("/search/weixin", js(search_page([])), q="空"),
         frodo("/search/weixin", NOT_FOUND, q="无"),
         frodo("/search/weixin", js({"total": 0}), q="缺")],
    ))
    out.append(scenario(
        "match_rate_limit_swallowed",
        "搜索响应含 search_access_rate_limit：触发限流（等待 60 秒），默认不抛异常返回 None；限流期内再次调用直接返回 None 不发请求。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE),
         module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, year="2021")],
        [frodo("/search/weixin", js(RATE_LIMITED_SEARCH))],
    ))
    out.append(scenario(
        "match_rate_limit_raised",
        "raise_exception=True：限流异常（消息含响应字典的 repr）直接抛出、不重试；限流期内再次调用抛 RateLimitExceededException。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, raise_exception=True),
         module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, raise_exception=True),
         module("async_match_doubaninfo", name="沙丘", mtype=MOVIE)],
        [frodo("/search/weixin", js(RATE_LIMITED_SEARCH))],
    ))
    out.append(scenario(
        "match_imdbid_first",
        "带 IMDb 标识时先 POST 查询；返回的 id 不是纯数字时取其中第一段数字并改写结果（返回整个 IMDb 响应，不再名称搜索）。",
        [module("async_match_doubaninfo", name="沙丘", imdbid="tt1160419", mtype=MOVIE, year="2021"),
         api("async_imdbid", imdbid="tt1160419")],
        [imdb_route("tt1160419", js(IMDB_V2))],
    ))
    out.append(scenario(
        "match_imdbid_fallbacks",
        "IMDb 查询无结果（404）、缺少 id、id 无数字时都回落到名称搜索；数字 id 原样返回。",
        [module("async_match_doubaninfo", name="沙丘", imdbid="tt0000001", mtype=MOVIE, year="2021"),
         module("async_match_doubaninfo", name="沙丘", imdbid="tt0000002", mtype=MOVIE, year="2021"),
         module("async_match_doubaninfo", name="沙丘", imdbid="tt0000003", mtype=MOVIE, year="2021"),
         module("async_match_doubaninfo", name="沙丘", imdbid="tt0000004", mtype=MOVIE, year="2021")],
        [imdb_route("tt0000001", NOT_FOUND),
         imdb_route("tt0000002", js({"title": "无 id"})),
         imdb_route("tt0000003", js({"id": "abc", "title": "无数字"})),
         imdb_route("tt0000004", js({"id": 3001114, "title": "数字"})),
         frodo("/search/weixin", ok("search_dune"))],
    ))
    out.append(scenario(
        "match_retry_on_invalid_json",
        "搜索响应不是 JSON：重试装饰器捕获异常，共尝试 5 次（等待 3、9、27、81 秒），最后一次的异常向上抛出。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE)],
        [frodo("/search/weixin", HTML_200)],
    ))
    out.append(scenario(
        "match_retry_then_success",
        "第一次响应不是 JSON、第二次正常：等待 3 秒后重试成功。",
        [module("async_match_doubaninfo", name="沙丘", mtype=MOVIE, year="2021")],
        [frodo("/search/weixin", HTML_200, ok("search_dune"))],
    ))
    return out


def module_detail_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "info_movie_merges_celebrities",
        "指定电影：查电影详情与演职员，用演职员接口的 directors/actors 覆盖详情中的同名字段。",
        [module("async_douban_info", doubanid="3001114", mtype=MOVIE)],
        [frodo("/movie/3001114", ok("movie_3001114")),
         frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities"))],
    ))
    out.append(scenario(
        "info_tv",
        "指定剧集：只查剧集详情与剧集演职员。",
        [module("async_douban_info", doubanid="26816519", mtype=TV)],
        [frodo("/tv/26816519", js(AOT_S2_DETAIL)), frodo("/tv/26816519/celebrities", js(AOT_S2_CELEBRITIES))],
    ))
    out.append(scenario(
        "info_unknown_type_movie_then_tv",
        "未指定类型或类型为“未知”：先电影（未命中不查演职员）后剧集。",
        [module("async_douban_info", doubanid="26816519"),
         module("async_douban_info", doubanid="26816519", mtype="未知")],
        [frodo("/movie/26816519", NOT_FOUND),
         frodo("/tv/26816519", js(AOT_S2_DETAIL)), frodo("/tv/26816519/celebrities", js(AOT_S2_CELEBRITIES))],
    ))
    out.append(scenario(
        "info_missing_and_empty_id",
        "两种类型都未命中返回 None；演职员查询失败时返回未合并的详情；空标识不发请求。",
        [module("async_douban_info", doubanid="404"),
         module("async_douban_info", doubanid="3001114", mtype=MOVIE),
         module("async_douban_info", doubanid="")],
        [frodo("/movie/404", NOT_FOUND), frodo("/tv/404", js({})),
         frodo("/movie/3001114", ok("movie_3001114")), frodo("/movie/3001114/celebrities", NOT_FOUND)],
    ))
    out.append(scenario(
        "info_rate_limit",
        "详情 msg 含 subject_ip_rate_limit：触发限流返回 None（不查剧集）；限流期内再调用返回 None；raise_exception=True 时抛 "
        "RateLimitExceededException。",
        [module("async_douban_info", doubanid="1"), module("async_douban_info", doubanid="2"),
         module("async_douban_info", doubanid="2", raise_exception=True)],
        [frodo("/movie/1", js(RATE_LIMITED_DETAIL))],
    ))
    out.append(scenario(
        "info_rate_limit_raised",
        "raise_exception=True：详情限流异常（消息含详情 repr）直接抛出。",
        [module("async_douban_info", doubanid="1", mtype=TV, raise_exception=True)],
        [frodo("/tv/1", js(RATE_LIMITED_DETAIL))],
    ))
    out.append(scenario(
        "info_invalid_json_raises",
        "详情不是 JSON：异常直接抛出（douban_info 没有重试）。",
        [module("async_douban_info", doubanid="5", mtype=MOVIE)],
        [frodo("/movie/5", HTML_200)],
    ))
    out.append(scenario(
        "info_cache_shares_mutations",
        "缓存保存的是响应对象本身：douban_info 合并演职员后，再直接查详情得到的是已合并的对象；"
        "演员列表投影改写的 id 也留在缓存里，之后的 douban_info 合并到改写后的演员。",
        [module("async_douban_movie_credits", doubanid="3001114"),
         module("async_douban_info", doubanid="3001114", mtype=MOVIE),
         api("async_movie_detail", subject_id="3001114")],
        [frodo("/movie/3001114", ok("movie_3001114")),
         frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities"))],
    ))
    return out


def module_search_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "search_medias_enabled_by_settings",
        "SEARCH_SOURCE 含 douban：按 meta.name 搜索，只保留与 meta 类型相符的电影/剧集且标题包含名称的条目。",
        [module("async_search_medias", meta={"type": MOVIE, "cn_name": "沙丘"}),
         module("async_search_medias", meta={"type": "未知", "cn_name": "进击的巨人"}),
         module("async_search_medias", meta={"type": TV, "cn_name": "进击的巨人"})],
        [frodo("/search/weixin", ok("search_dune"), q="沙丘"), frodo("/search/weixin", js(AOT_SEARCH), q="进击的巨人")],
        settings={"SEARCH_SOURCE": "themoviedb,douban"},
    ))
    out.append(scenario(
        "search_medias_season_title",
        "meta 带起始季：剧集结果标题追加“ 第N季”（中文数字）并写入季号，电影不变。",
        [module("async_search_medias", meta={"type": "未知", "cn_name": "进击的巨人", "begin_season": 2}),
         module("async_search_medias", meta={"type": "未知", "cn_name": "进击的巨人", "begin_season": 0})],
        [frodo("/search/weixin", js(AOT_SEARCH))],
        settings={"SEARCH_SOURCE": "douban"},
    ))
    out.append(scenario(
        "search_medias_source_selection",
        "默认 SEARCH_SOURCE=themoviedb：不响应（None）；请求级来源包含豆瓣时响应；请求级来源不含豆瓣时 None；"
        "名称为空返回空列表；名称去首尾空白；无响应时空列表。",
        [module("async_search_medias", meta={"type": MOVIE, "cn_name": "沙丘"}),
         module("async_search_medias", meta={"type": MOVIE, "cn_name": "沙丘"}, media_source=["douban"]),
         module("async_search_medias", meta={"type": MOVIE, "cn_name": "沙丘"}, media_source=["themoviedb"]),
         module("async_search_medias", meta={"type": MOVIE, "cn_name": "沙丘"}, media_source="douban"),
         module("async_search_medias", meta={"type": MOVIE}, media_source="douban"),
         module("async_search_medias", meta={"type": MOVIE, "en_name": " Dune "}, media_source="douban"),
         module("async_search_medias", meta={"type": MOVIE, "cn_name": "无"}, media_source="douban")],
        [frodo("/search/weixin", ok("search_dune"), q="沙丘"), frodo("/search/weixin", js(search_page([])), q="Dune"),
         frodo("/search/weixin", NOT_FOUND, q="无")],
    ))
    out.append(scenario(
        "search_persons",
        "人物搜索：按查询文本包含关系过滤，图片尺寸转为 URL，头像 /l/public/ 换成 /s/public/；来源不适用返回 None；空名称返回空列表。",
        [module("async_search_persons", name=" 维伦纽瓦 ", media_source="douban"),
         module("async_search_persons", name="丹尼斯", media_source="douban"),
         module("async_search_persons", name="维伦纽瓦"),
         module("async_search_persons", name="", media_source="douban"),
         module("async_search_persons", name="无人", media_source="douban")],
        [frodo("/search/subjects", ok("person_search_villeneuve"), q="维伦纽瓦"),
         frodo("/search/subjects", ok("person_search_villeneuve"), q="丹尼斯"),
         frodo("/search/subjects", NOT_FOUND, q="无人")],
    ))
    out.append(scenario(
        "search_persons_by_settings",
        "SEARCH_SOURCE 含 douban（大小写与空白规范化）时人物搜索响应。",
        [module("async_search_persons", name="维伦纽瓦")],
        [frodo("/search/subjects", ok("person_search_villeneuve"))],
        settings={"SEARCH_SOURCE": "themoviedb, DouBan "},
    ))
    return out


def module_misc_scenarios() -> list[dict[str, Any]]:
    out = []
    out.append(scenario(
        "credits_projection",
        "演员列表：只转换 actors，id 改为 uri 中 subject_id 之后的部分（缺少 uri 时为空串）；无响应或无演员时空列表。",
        [module("async_douban_movie_credits", doubanid="3001114"),
         module("async_douban_tv_credits", doubanid="26816519"),
         module("async_douban_tv_credits", doubanid="1"),
         module("async_douban_movie_credits", doubanid="2")],
        [frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities")),
         frodo("/tv/26816519/celebrities", js(AOT_S2_CELEBRITIES)),
         frodo("/tv/1/celebrities", NOT_FOUND),
         frodo("/movie/2/celebrities", js({"directors": [], "actors": []}))],
    ))
    out.append(scenario(
        "recommend_shapes",
        "推荐：原生数组、带 items 的对象、空结果与无响应；非对象条目被跳过。",
        [module("async_douban_movie_recommend", doubanid="3001114"),
         module("async_douban_tv_recommend", doubanid="26816519"),
         module("async_douban_tv_recommend", doubanid="1"),
         module("async_douban_movie_recommend", doubanid="2"),
         module("async_douban_movie_recommend", doubanid="3")],
        [frodo("/movie/3001114/recommendations", ok("movie_3001114_recommendations")),
         frodo("/tv/26816519/recommendations", js({"items": [{"id": "1", "title": "甲", "type": "tv"}, "x", 3]})),
         frodo("/tv/1/recommendations", js({"items": None})),
         frodo("/movie/2/recommendations", NOT_FOUND),
         frodo("/movie/3/recommendations", js([{"id": "9", "title": "乙", "type": "movie"}, None]))],
    ))
    out.append(scenario(
        "person_detail_and_credits",
        "人物详情投影（别名为 info 各项以全角冒号连接、头像换小图）；作品集合取最后一个 work_collections 的 id（为空串时不查作品），"
        "按页码换算 start（每页 20 条），作品 subject 为空时投影为空详情；无详情时返回只有来源的人物与空作品列表。",
        [module("async_douban_person_detail", person_id=27234071),
         module("async_douban_person_credits", person_id=27234071),
         module("async_douban_person_credits", person_id=7, page=2),
         module("async_douban_person_credits", person_id=8),
         module("async_douban_person_detail", person_id=404),
         module("async_douban_person_credits", person_id=404)],
        [frodo("/elessar/subject/27234071", ok("person_27234071")),
         frodo("/elessar/work_collections/28339/works", js({**PERSON_WORKS, "start": 0}), start="0"),
         frodo("/elessar/subject/7", js(PERSON_WITH_COLLECTION)),
         frodo("/elessar/work_collections/7001/works", js(PERSON_WORKS), start="20", count="20"),
         frodo("/elessar/subject/8", js(PERSON_EMPTY_COLLECTION)),
         frodo("/elessar/subject/404", NOT_FOUND)],
    ))
    out.append(scenario(
        "obtain_images",
        "补背景图：豆瓣来源且没有背景图时按类型查剧照（电影查电影剧照，其余查剧集剧照），取第一张大图；已有背景图、没有豆瓣标识、"
        "或来源不是豆瓣且 RECOGNIZE_SOURCE 不是 douban 时不查；剧照为空时保持原值。",
        [module("async_obtain_images", media={"type": MOVIE, "media_source": "douban", "douban_id": "3001114"}),
         module("async_obtain_images", media={"type": TV, "media_source": "douban", "douban_id": "26816519"}),
         module("async_obtain_images", media={"type": MOVIE, "media_source": "douban", "douban_id": "3001114",
                                              "backdrop_path": "https://x/b.jpg"}),
         module("async_obtain_images", media={"type": MOVIE, "media_source": "themoviedb", "douban_id": "3001114"}),
         module("async_obtain_images", media={"type": MOVIE, "media_source": "douban"}),
         {"target": "settings", "settings": {"RECOGNIZE_SOURCE": "douban"}},
         module("async_obtain_images", media={"type": "未知", "media_source": "themoviedb", "douban_id": "5"})],
        [frodo("/movie/3001114/photos", ok("movie_3001114_photos")),
         frodo("/tv/26816519/photos", js({"photos": [], "total": 0})),
         frodo("/tv/5/photos", js({"photos": [{"image": {"large": {"url": None}}}]}))],
    ))
    out.append(scenario(
        "module_test",
        "连通性检查：取得任意 HTTP 响应即成功（不看状态码）；连接失败返回错误说明。",
        [module("test")],
        [route("/", {"status": 403, "text": "forbidden"}, host="movie.douban.com")],
    ))
    out.append(scenario(
        "module_test_failure",
        "连通性检查连接失败。",
        [module("test")],
        drop_connects=99,
    ))
    out.append(scenario(
        "clear_cache_both_regions",
        "clear_cache 同时清空 GET 与 POST 缓存。",
        [api("async_imdbid", imdbid="tt1160419"), api("async_movie_detail", subject_id="3001114"), CLEAR,
         api("async_imdbid", imdbid="tt1160419"), api("async_movie_detail", subject_id="3001114")],
        [imdb_route("tt1160419", js(IMDB_V2)), frodo("/movie/3001114", ok("movie_3001114"))],
    ))
    return out


def module_recognize_scenarios() -> list[dict[str, Any]]:
    out = []
    dune_routes = [frodo("/search/weixin", ok("search_dune")),
                   frodo("/movie/3001114", ok("movie_3001114")),
                   frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities"))]
    out.append(scenario(
        "recognize_by_douban_id",
        "带豆瓣标识：不受识别来源限制，直接查详情（类型取显式类型或 meta 类型）。",
        [module("async_recognize_media", media_id="3001114"),
         module("async_recognize_media", media_id="3001114", mtype=MOVIE, meta={"type": TV, "cn_name": "沙丘"})],
        [frodo("/movie/3001114", ok("movie_3001114")),
         frodo("/movie/3001114/celebrities", ok("movie_3001114_celebrities"))],
    ))
    out.append(scenario(
        "recognize_by_names",
        "RECOGNIZE_SOURCE=douban：按 [中文名, 简体名, 英文名] 逐个匹配，带年份；前一个名称未匹配时继续下一个，命中后查详情。",
        [module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘行星x", "en_name": "沙丘", "year": "2021"})],
        dune_routes,
        settings={"RECOGNIZE_SOURCE": "douban"},
    ))
    out.append(scenario(
        "recognize_source_gate",
        "默认 RECOGNIZE_SOURCE=themoviedb 且未传来源：不识别；传入豆瓣来源时识别；传入其他来源直接返回 None。",
        [module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘", "year": "2021"}),
         module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘", "year": "2021"},
                media_source="douban"),
         module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘", "year": "2021"},
                media_source="themoviedb", media_id="3001114")],
        dune_routes,
    ))
    out.append(scenario(
        "recognize_type_writeback_and_no_names",
        "显式类型与 meta 类型不同时回写 meta.type；meta 没有名称时直接返回 None；没有 meta 也没有标识时返回 None。",
        [module("async_recognize_media", meta={"type": "未知", "cn_name": "沙丘", "year": "2021"}, mtype=MOVIE),
         module("async_recognize_media", meta={"type": MOVIE}),
         module("async_recognize_media")],
        dune_routes,
        settings={"RECOGNIZE_SOURCE": "douban"},
    ))
    out.append(scenario(
        "recognize_match_without_detail_continues",
        "名称命中但详情未命中时继续下一个名称；全部失败返回 None。",
        [module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘", "en_name": "Dune", "year": "2021"})],
        [frodo("/search/weixin", ok("search_dune"), q="沙丘 2021"),
         frodo("/search/weixin", js(search_page([search_item(MOVIE, {"id": "3001115", "title": "Dune", "year": "2021"})])),
               q="Dune 2021"),
         frodo("/movie/3001114", NOT_FOUND), frodo("/movie/3001115", NOT_FOUND)],
        settings={"RECOGNIZE_SOURCE": "douban"},
    ))
    out.append(scenario(
        "recognize_rate_limited_match",
        "名称匹配触发限流（返回 None）：继续下一个名称时限流器仍在冷却，同样返回 None；最终未识别。",
        [module("async_recognize_media", meta={"type": MOVIE, "cn_name": "沙丘", "en_name": "Dune"})],
        [frodo("/search/weixin", js(RATE_LIMITED_SEARCH))],
        settings={"RECOGNIZE_SOURCE": "douban"},
    ))
    out.append(scenario(
        "recognize_tv_season",
        "剧集按 meta 的季号匹配（第二季标题），命中后按剧集查详情。",
        [module("async_recognize_media", meta={"type": TV, "cn_name": "进击的巨人", "begin_season": 2})],
        [frodo("/search/weixin", js(AOT_SEARCH)), frodo("/tv/26816519", js(AOT_S2_DETAIL)),
         frodo("/tv/26816519/celebrities", js(AOT_S2_CELEBRITIES))],
        settings={"RECOGNIZE_SOURCE": "douban"},
    ))
    return out


# ---------------------------------------------------------------------------
# 纯函数样例
# ---------------------------------------------------------------------------

UNITS = {
    "sign": [
        {"url": "https://frodo.douban.com/api/v2/movie/123", "ts": "20261017"},
        {"url": "https://frodo.douban.com/api/v2/search/weixin", "ts": "20261210"},
        {"url": "https://frodo.douban.com/api/v2/search/weixin?q=x#frag", "ts": "20261210"},
        {"url": "https://frodo.douban.com/api/v2/movie/1;param/x;y", "ts": "20261210"},
        {"url": "https://frodo.douban.com/api/v2/movie/沙丘 1", "ts": "20261210", "method": "post"},
        {"url": "https://frodo.douban.com", "ts": ""},
        {"url": "https://frodo.douban.com/api/v2/a~b_c.d-e+f", "ts": "1"},
    ],
    "prepare_get": [
        {"path": "/movie/123", "kwargs": {"_ts": "20261017", "start": None, "count": 20}},
        {"path": "/search/weixin", "kwargs": {"q": "沙丘", "start": 0, "count": 20, "_ts": "20261209"}},
        {"path": "/movie/1", "kwargs": {}},
        {"path": "/search/subjects", "kwargs": {"type": "person", "q": "x", "start": 0, "count": 20, "_ts": "1"}},
        {"path": "/x", "kwargs": {"apiKey": "override", "os_rom": "ios", "_ts": "2"}},
    ],
    "prepare_post": [
        {"path": "/movie/imdb/tt1", "kwargs": {"_ts": "20261209"}},
        {"path": "/movie/imdb/tt2", "kwargs": {}},
        {"path": "/movie/imdb/tt3", "kwargs": {"apikey": "override", "x": 1}},
    ],
    "handle_response": [
        {"status": None},
        {"status": 404, "body": "{}"},
        {"status": 200, "body": "{\"a\": 1}"},
        {"status": 200, "body": "[1, 2]"},
        {"status": 200, "body": "[]"},
        {"status": 200, "body": "{}"},
        {"status": 200, "body": "\"s\""},
        {"status": 200, "body": "12"},
        {"status": 200, "body": "null"},
        {"status": 200, "body": "{\"code\": 0}"},
        {"status": 200, "body": "{\"code\": \"0\"}"},
        {"status": 200, "body": "{\"code\": 0.0}"},
        {"status": 200, "body": "{\"code\": false}"},
        {"status": 200, "body": "{\"code\": true}"},
        {"status": 200, "body": "{\"code\": null, \"x\": 1}"},
        {"status": 200, "body": "{\"code\": 1309, \"msg\": \"x\"}"},
        {"status": 200, "body": "{\"code\": \"00\"}"},
        {"status": 200, "body": "<html>"},
        {"status": 200, "body": ""},
        {"status": 200, "body": "﻿{\"a\": 1}"},
    ],
    "classify_detail": [None, {}, {"msg": "subject_ip_rate_limit"}, {"msg": "x subject_ip_rate_limit y"},
                        {"id": "100"}, {"msg": ""}, {"id": "1", "msg": "ok"}],
    "detail_order": [None, MOVIE, TV, "未知", "系列"],
    "search_plan": [
        {"query": "沙丘", "media_source": None, "search_source": "themoviedb"},
        {"query": "沙丘", "media_source": None, "search_source": "douban"},
        {"query": " 沙丘 ", "media_source": None, "search_source": "TMDB,douban"},
        {"query": "沙丘", "media_source": None, "search_source": ""},
        {"query": "沙丘", "media_source": None, "search_source": " , "},
        {"query": "沙丘", "media_source": None, "search_source": "bangumi,unknown"},
        {"query": "沙丘", "media_source": ["douban"], "search_source": "themoviedb"},
        {"query": "沙丘", "media_source": ["themoviedb", "bangumi"], "search_source": "douban"},
        {"query": "沙丘", "media_source": [], "search_source": "themoviedb"},
        {"query": "沙丘", "media_source": "douban", "search_source": "themoviedb"},
        {"query": "", "media_source": "douban", "search_source": "douban"},
        {"query": "   ", "media_source": "douban", "search_source": "douban"},
        {"query": None, "media_source": "douban", "search_source": "douban"},
        {"query": "　沙丘\n", "media_source": "douban", "search_source": "douban"},
    ],
    "prepare_search_names": [
        {"type": MOVIE, "cn_name": "沙丘", "en_name": "Dune"},
        {"type": MOVIE, "cn_name": "鬥陣俱樂部", "en_name": "Fight Club"},
        {"type": TV, "cn_name": "进击的巨人"},
        {"type": TV, "en_name": "Breaking Bad"},
        {"type": MOVIE, "cn_name": "沙丘", "en_name": "沙丘"},
        {"type": MOVIE, "cn_name": "蝙蝠侠the", "en_name": "Dark Knight"},
        {"type": MOVIE},
        {"type": MOVIE, "cn_name": "", "en_name": ""},
    ],
    "process_imdbid": [
        {"result": None}, {"result": {}}, {"result": {"id": "3001114", "title": "a"}},
        {"result": {"id": "https://api.douban.com/movie/3001114", "title": "b"}},
        {"result": {"id": "abc"}}, {"result": {"id": 42}}, {"result": {"id": ""}}, {"result": {"id": None}},
        {"result": {"id": 0}}, {"result": {"id": "x12y34"}}, {"result": {"id": True}}, {"result": {"id": "٣٤"}},
    ],
    "process_search": [
        {"result": None, "name": "沙丘"},
        {"result": {}, "name": "沙丘"},
        {"result": {"items": []}, "name": "沙丘"},
        {"result": {"msg": "search_access_rate_limit"}, "name": "沙丘"},
        {"result": {"msg": "x search_access_rate_limit", "items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘",
         "mtype": MOVIE},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)], "code": "search_access_rate_limit"}, "name": "沙丘"},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘", "mtype": MOVIE, "year": "2021"},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘", "year": "2021"},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘", "mtype": TV},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘", "season": 1},
        {"result": {"items": [search_item(MOVIE, DUNE_TARGET)]}, "name": "沙丘", "year": ""},
        {"result": AOT_SEARCH, "name": "进击的巨人", "mtype": TV, "season": 2},
        {"result": AOT_SEARCH, "name": "进击的巨人", "mtype": TV},
        {"result": AOT_SEARCH, "name": "进击的巨人", "mtype": TV, "season": 3},
        {"result": AOT_SEARCH, "name": "进击的巨人", "season": 1},
        {"result": AOT_SEARCH, "name": "进击的巨人"},
        {"result": AOT_SEARCH, "name": "进击的巨人", "mtype": MOVIE},
        {"result": AOT_SEARCH, "name": "进击的巨人", "mtype": MOVIE, "season": 0},
        {"result": search_page([search_item(TV, subject("1", "Breaking Bad S03", "2010"))]), "name": "Breaking Bad",
         "mtype": TV, "season": 3},
        {"result": search_page([search_item(TV, subject("1", "某剧 第0季", "2010"))]), "name": "某剧",
         "mtype": TV, "season": 0},
        {"result": search_page([search_item(MOVIE, subject("1", "沙丘 2021", "2021"))]), "name": "沙丘"},
    ],
    "build_search_medias": [
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "items": DM["search_dune"]["items"]},
        {"meta": {"type": "未知", "cn_name": "进击的巨人"}, "items": AOT_SEARCH["items"]},
        {"meta": {"type": TV, "cn_name": "进击的巨人", "begin_season": 3}, "items": AOT_SEARCH["items"]},
        {"meta": {"type": "未知", "cn_name": "进击的巨人", "begin_season": 12}, "items": AOT_SEARCH["items"]},
        {"meta": {"type": MOVIE, "cn_name": "沙丘", "begin_season": 1}, "items": DM["search_dune"]["items"]},
        {"meta": {"type": MOVIE, "cn_name": "无"}, "items": DM["search_dune"]["items"]},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "items": []},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "items": None},
        {"meta": {"type": "系列", "cn_name": "沙丘"}, "items": DM["search_dune"]["items"]},
        {"meta": {"type": "未知", "cn_name": "沙丘"},
         "items": [search_item(MOVIE, {"id": "1", "title": "沙丘", "type": "movie"}),
                   {"type_name": TV, "target": {"title": "沙丘外传", "type": "tv", "id": "2"}}]},
    ],
    "project_person_search": [
        {"name": "维伦纽瓦", "result": DM["person_search_villeneuve"]},
        {"name": "赵露思", "result": {"items": [
            {"target_id": "100", "target": {
                "title": "赵露思", "url": "https://example.com/person/100",
                "cover": {"large": {"url": "https://example.com/large.webp", "width": 0, "height": 0},
                          "normal": "https://example.com/normal.jpg", "huge": {"url": "https://example.com/h.jpg"}},
                "cover_img": {"url": "https://example.com/l/public/avatar.jpg"}}},
            {"target_id": "101", "target": {"title": "赵露思（演员）", "cover": {"large": {}, "normal": {"url": None},
                                                                          "small": None}}},
            {"target_id": 102, "target": {"title": "赵露思二", "cover_img": {}}},
            {"target_id": "103", "target": None},
            {"target_id": "104", "target": {"title": "其他人物"}},
        ]}},
        {"name": "x", "result": None},
        {"name": "x", "result": {"items": None}},
    ],
    "celebrity_data": [
        {"result": DUNE_CELEBRITIES},
        {"result": AOT_S2_CELEBRITIES},
        {"result": None},
        {"result": {}},
        {"result": {"actors": []}},
        {"result": {"actors": [{"name": "无 uri"}, {"name": "无参数", "uri": "douban://douban.com/celebrity/1"},
                               {"name": "多参数", "uri": "a?subject_id=1?subject_id=2"}]}},
    ],
    "recommendations": [
        DM["movie_3001114_recommendations"], {"items": [{"id": "1"}, "x", None, [1]]}, [], {}, None,
        {"items": None}, {"items": []}, [{"id": "2"}, 3],
    ],
    "merge_celebrities": [
        {"info": {"id": "1", "directors": ["old"], "actors": ["old"], "x": 1},
         "celebrities": {"directors": [{"id": "d"}], "actors": [{"id": "a"}]}},
        {"info": {"id": "1"}, "celebrities": {"actors": [{"id": "a"}]}},
        {"info": {"id": "1", "actors": ["keep"]}, "celebrities": None},
        {"info": {"id": "1", "actors": ["keep"]}, "celebrities": {}},
    ],
    "douban_images": [
        {"info": PHOTOS},
        {"info": None},
        {"info": {}},
        {"info": {"photos": []}},
        {"info": {"photos": [{"image": {}}]}, "backdrop_path": "keep"},
        {"info": {"photos": [{"image": {"large": {"url": None}}}]}, "backdrop_path": "keep"},
        {"info": {"photos": [{"image": {"large": {"height": 1}}}]}, "backdrop_path": "keep"},
        {"info": {"photos": [{"image": {"large": {}}}]}, "backdrop_path": "keep"},
    ],
    "video_plan": [
        {"meta": None, "douban_id": None, "effective_source": "douban"},
        {"meta": None, "douban_id": "1", "effective_source": "themoviedb"},
        {"meta": None, "douban_id": "1", "mtype": TV, "effective_source": None},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "effective_source": "themoviedb"},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "effective_source": "douban"},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "effective_source": "Douban"},
        {"meta": {"type": MOVIE, "cn_name": "沙丘"}, "douban_id": "", "effective_source": "douban"},
        {"meta": {"type": "未知", "cn_name": "沙丘", "en_name": "Dune"}, "mtype": TV, "effective_source": "douban"},
        {"meta": {"type": TV, "cn_name": "沙丘"}, "mtype": TV, "effective_source": "douban"},
        {"meta": {"type": MOVIE}, "effective_source": "douban"},
        {"meta": {"type": MOVIE}, "mtype": TV, "effective_source": "douban"},
        {"meta": {"type": "未知", "en_name": "Dune"}, "douban_id": "5", "effective_source": None},
        {"meta": {"type": "未知", "en_name": "Dune"}, "effective_source": "douban"},
    ],
    "json_error": ["<html>", "", "   ", "\n\n  <x>", "abc", "{", "[1,", "{\"a\" 1}", "1 2", "﻿{}", "﻿<x>",
                   "中文", "\n中文\n",
                   "{\"a\":1,}", "[1,]", "[1 ,  ]", "{\"a\":1 \"b\":2}", "[1 2]", "\"abc", "\"中文\x01\"",
                   "\"\\x\"", "\"\\u12\"", "\"\\u12zz\"", "\"\\", "{\"a\":}", "{,}", "{\"a\"", "{\"a\":1",
                   "nul", "-", "01", "1.", "1e", "[\n1,\n2", "tru", "[]]", "\t{\"a\":[1,{\"b\":null}]} x",
                   "{\"a\":1}\r\n", "{\"a\":\"x\\n\\u4e2d\"}", "{\"k\":1,\"k\":2,\"j\":3}", "{\"a\" :\n 1 , \"b\" : [ ] }",
                   "{\"a\":1, \"b\"}", "{\"a\":1,\n}", "[1,\t]", "{1:2}", "[\"a\\\"b\"", "\"\\ud83d\\ude00\"",
                   {"hex": "ff"}, {"hex": "7b22e4"}, {"hex": "22e44122"}, {"hex": "c0af"}, {"hex": "5b312c2280ff225d"},
                   {"hex": "efbbbf5b315d"}],
    "zhconv": ["鬥陣俱樂部", "絕命毒師", "沙丘", "进击的巨人", "進擊的巨人", "Fight Club", ""],
}


def build_payload() -> list[dict[str, Any]]:
    scenarios = api_scenarios() + module_match_scenarios() + module_detail_scenarios() + \
        module_search_scenarios() + module_misc_scenarios() + module_recognize_scenarios()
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
    tmp = tempfile.mkdtemp(prefix="mpdouban-")
    try:
        os.mkdir(os.path.join(tmp, "config"))
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": os.path.join(tmp, "config"),
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        payload = {"python_repo": python_repo, "tmp": tmp, "material": MATERIAL, "fake_key": FAKE_KEY,
                   "fake_key2": FAKE_KEY2, "load_ts": LOAD_TS, "scenarios": scenarios, "units": UNITS}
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
    common = {"fake_api_key": FAKE_KEY, "fake_api_key2": FAKE_KEY2, "load_ts": LOAD_TS, "call_ts": CALL_TS,
              "timezone": TIMEZONE, "material": "scripts/fixtures/douban_material.json"}
    cases = [{**item, **record} for item, record in zip(scenarios, recorded["scenarios"], strict=True)]
    _write(output / "scenarios.json", {
        "meta": _meta(python_repo, recorded["python"], {**common, "count": len(cases)}),
        "materials": _used_materials(scenarios),
        "scenarios": cases,
    })
    units = recorded["units"]
    _write(output / "units.json", {
        "meta": _meta(python_repo, recorded["python"], {**common, "count": sum(
            len(v) for v in units.values() if isinstance(v, list))}),
        **units,
    })
    print(f"豆瓣场景 {len(cases)} 个，纯函数样例 {sum(len(v) for v in units.values() if isinstance(v, list))} 条，"
          f"已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
