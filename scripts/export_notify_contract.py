#!/usr/bin/env python3
"""
从 Python 版导出消息渠道（企业微信、微信 ClawBot、Telegram）的 HTTP 回放契约（工单 #39）。

让 Python 仓的真实客户端代码对着本地 mock 服务运行，记录它发出的每个请求（方法、路径、查询、
关键请求头、正文）、mock 返回的响应、Python 的返回值或异常、重试等待与告警日志；另导出企业微信
回调加解密向量与三个渠道的入站解析结果。全部密钥、令牌均为固定的假值，不连真实服务：

    /path/to/MoviePilot/.venv/bin/python scripts/export_notify_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/notify

基址重定向方式（都不改 Python 代码，只用配置或在导出进程内替换属性）：

- 企业微信：配置项 ``WECHAT_PROXY`` 指向 mock（Python 原生支持的反代基址）。
- Telegram：配置项 ``API_URL`` 指向 mock（自建 Bot API 地址，路径固定为 ``/bot<token>/<method>``）；
  构造时启动的长轮询线程替换为空操作，图片下载 ``ImageHelper.fetch_image`` 替换为按场景映射返回。
- 微信 ClawBot：配置项 ``WECHATCLAWBOT_BASE_URL`` 指向 mock；CDN 基址 ``ILinkClient.cdn_base_url``
  在导出进程内改为 mock 的 ``/c2c``。

不确定因素的固定方式：重试等待（``app.runtime.execution`` 的 ``time.sleep``）、Telegram 限流冷却
（模块内 ``time``）只记录不等待；企业微信令牌时钟、ClawBot 的 ``time.time``、``uuid.uuid4``、
``os.urandom``、``random.getrandbits`` 与加密随机前缀都换成确定序列（Rust 测试注入相同序列）。
multipart 边界替换为 ``{boundary}``，mock 基址替换为 ``{mock}``。

输出（``--output-dir`` 下）：

- ``wechat/crypto.json``：WXBizMsgCrypt 签名、加解密、URL 验证与错误码向量。
- ``wechat/client.json``：自建应用客户端发送、令牌、素材、菜单场景。
- ``wechat/parse.json``：应用模式加密 XML 回调与智能机器人 JSON 回调的解析结果。
- ``telegram/client.json``：Bot API 请求、格式、分块、按钮、限流、更新处理场景。
- ``telegram/parse.json``：入站消息与按钮回调解析结果。
- ``wechatclawbot/client.json``：iLink 发送、上传、二维码、轮询、下载场景。
- ``wechatclawbot/parse.json``：入站消息解析结果。
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_notify_contract.py"


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
    dirty = bool(subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip())
    return {"sha": sha, "dirty": dirty}


# ---------------------------------------------------------------------------
# 隔离工作进程
# ---------------------------------------------------------------------------


def _worker(python_repo: str, output_file: str) -> None:  # noqa: C901 - 导出脚本按场景顺序平铺
    import base64
    import copy
    import hashlib
    import importlib.metadata
    import os
    import threading
    import uuid as uuid_mod
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from types import SimpleNamespace
    from urllib.parse import parse_qsl, urlsplit

    sys.path.insert(0, python_repo)

    from app.adapters.external import wechat as wxcrypt
    from app.modules.telegram import telegram as tg_mod
    from app.modules.telegram.module import TelegramModule
    from app.modules.telegram.telegram import Telegram
    from app.modules.wechat import WechatModule
    from app.modules.wechat import wechat as wx_mod
    from app.modules.wechat.wechat import WeChat
    from app.modules.wechat.wechatbot import WeChatBot
    from app.modules.wechatclawbot import WechatClawBotModule
    from app.modules.wechatclawbot import wechatclawbot as claw_mod
    from app.modules.wechatclawbot.wechatclawbot import ILinkClient, WechatClawBot
    from app.runtime import execution
    from app.runtime.cache import MemoryBackend, TTLCache, configure_cache_factories
    from app.runtime.log import logger
    from app.schemas.system import NotificationConf
    from app.schemas.types import NotificationChannel

    tmp_root = os.environ["MP_NOTIFY_TMP"]

    # ClawBot 登录状态走 FileCache；导出进程注入进程内后端，并在每个场景前清空，避免场景间串状态。
    configure_cache_factories(file_factory=lambda base: MemoryBackend(), async_file_factory=lambda base: None)  # type: ignore[arg-type,return-value]

    # ------------------------------------------------------------------ mock
    header_whitelist = ("content-type", "accept", "user-agent", "authorizationtype", "authorization", "x-wechat-uin")

    class MockState:
        """mock 服务的脚本响应队列与请求记录。"""

        def __init__(self) -> None:
            self.queue: list[dict[str, Any]] = []
            self.requests: list[dict[str, Any]] = []
            self.lock = threading.Lock()

    state = MockState()

    class Handler(BaseHTTPRequestHandler):
        """按顺序返回脚本响应并记录请求。"""

        protocol_version = "HTTP/1.1"

        def log_message(self, *args: Any) -> None:  # noqa: D401 - 静默
            return

        def _handle(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length) if length else b""
            split = urlsplit(self.path)
            headers = {name: self.headers.get(name) for name in header_whitelist}
            with state.lock:
                state.requests.append({
                    "method": self.command,
                    "path": split.path,
                    "query": [list(pair) for pair in parse_qsl(split.query, keep_blank_values=True)],
                    "headers": headers,
                    "body": body,
                })
                spec = state.queue.pop(0) if state.queue else {"status": 599, "text": "unexpected request"}
            if spec.get("drop"):
                self.close_connection = True
                return
            status = spec.get("status", 200)
            extra = dict(spec.get("headers") or {})
            if "json" in spec:
                payload = json.dumps(spec["json"], ensure_ascii=False).encode()
                content_type = "application/json"
            elif "body_b64" in spec:
                payload = base64.b64decode(spec["body_b64"])
                content_type = spec.get("content_type", "application/octet-stream")
            else:
                payload = str(spec.get("text", "")).encode()
                content_type = spec.get("content_type", "text/plain; charset=utf-8")
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            for key, value in extra.items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = _handle
        do_POST = _handle

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    mock_base = f"http://127.0.0.1:{server.server_address[1]}"

    from app.runtime.settings import get_runtime_setting

    # 系统 User-Agent 含宿主内核版本，记录时替换为占位符（Rust 测试注入同一占位串）
    system_user_agent = str(get_runtime_setting("USER_AGENT"))

    def normalize(value: Any) -> Any:
        """把 mock 基址、临时目录与系统 User-Agent 替换为占位符。"""
        if isinstance(value, str):
            return (value.replace(mock_base, "{mock}").replace(tmp_root, "{tmp}")
                    .replace(system_user_agent, "{user_agent}"))
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if isinstance(value, tuple):
            return [normalize(item) for item in value]
        if isinstance(value, dict):
            return {normalize(k) if isinstance(k, str) else k: normalize(v) for k, v in value.items()}
        return value

    def denormalize(value: Any) -> Any:
        """场景输入中的占位符换成实际地址。"""
        if isinstance(value, str):
            return value.replace("{mock}", mock_base).replace("{tmp}", tmp_root)
        if isinstance(value, list):
            return [denormalize(item) for item in value]
        if isinstance(value, dict):
            return {k: denormalize(v) for k, v in value.items()}
        return value

    def render_request(raw: dict[str, Any]) -> dict[str, Any]:
        headers = {k: v for k, v in raw["headers"].items() if v is not None}
        body: bytes = raw["body"]
        content_type = headers.get("content-type") or ""
        if "boundary=" in content_type:
            boundary = content_type.split("boundary=", 1)[1]
            headers["content-type"] = content_type.replace(boundary, "{boundary}")
            body = body.replace(boundary.encode(), b"{boundary}")
        entry: dict[str, Any] = {
            "method": raw["method"],
            "path": raw["path"],
            "query": raw["query"],
            "headers": headers,
        }
        try:
            entry["body"] = body.decode("utf-8")
        except UnicodeDecodeError:
            entry["body_b64"] = base64.b64encode(body).decode()
        return normalize(entry)

    # ---------------------------------------------------------- 日志与时间
    logs: list[list[str]] = []

    def _recorder(level: str):
        def _record(msg: Any, *args: Any, **_kwargs: Any) -> None:
            text = str(msg)
            if args:
                try:
                    text = text % args
                except Exception:
                    text = " ".join([text, *map(str, args)])
            logs.append([level, normalize(text)])
        return _record

    for name, level in (("warn", "warning"), ("warning", "warning"), ("error", "error")):
        setattr(logger, name, _recorder(level))
    setattr(logger, "info", lambda *a, **k: None)
    setattr(logger, "debug", lambda *a, **k: None)

    sleeps: list[list[Any]] = []

    class RetryTime:
        """重试装饰器的等待只记录。"""

        @staticmethod
        def sleep(seconds: float) -> None:
            sleeps.append(["retry", seconds])

    execution.time = RetryTime  # type: ignore[assignment]

    class FakeMonotonic:
        """Telegram 限流冷却使用的单调时钟。"""

        now = 1000.0

        @classmethod
        def monotonic(cls) -> float:
            return cls.now

        @classmethod
        def sleep(cls, seconds: float) -> None:
            sleeps.append(["cooldown", seconds])
            cls.now += seconds

        @staticmethod
        def time() -> float:
            return 1765000000.0

    tg_mod.time = FakeMonotonic  # type: ignore[assignment]

    from datetime import datetime as real_datetime, timedelta

    class WxClock:
        """企业微信令牌有效期判断使用的时钟。"""

        base = real_datetime(2026, 12, 10, 12, 0, 0)
        offset = 0.0

    class FakeDatetime(real_datetime):
        @classmethod
        def now(cls, tz=None):  # noqa: D401
            value = WxClock.base + timedelta(seconds=WxClock.offset)
            return value if tz is None else value.replace(tzinfo=tz)

    wx_mod.datetime = FakeDatetime  # type: ignore[assignment]

    class ClawTime:
        """ClawBot 状态时间戳。"""

        now = 1765000000

        @classmethod
        def time(cls) -> float:
            return float(cls.now)

    claw_mod.time = ClawTime  # type: ignore[assignment]

    class Entropy:
        """ClawBot 使用的随机源，按调用顺序给出确定值（Rust 测试按同样规则注入）。"""

        uuid_counter = 0
        bytes_counter = 0

        @classmethod
        def reset(cls) -> None:
            cls.uuid_counter = 0
            cls.bytes_counter = 0

        @classmethod
        def uuid4(cls):
            cls.uuid_counter += 1
            return uuid_mod.UUID(f"00000000-0000-4000-8000-{cls.uuid_counter:012d}")

        @classmethod
        def urandom(cls, size: int) -> bytes:
            cls.bytes_counter += 1
            return bytes((cls.bytes_counter * 16 + index) % 256 for index in range(size))

    claw_mod.uuid = SimpleNamespace(uuid4=Entropy.uuid4)  # type: ignore[assignment]
    claw_mod.os = SimpleNamespace(urandom=Entropy.urandom)  # type: ignore[assignment]
    claw_mod.random = SimpleNamespace(getrandbits=lambda bits: 3735928559)  # type: ignore[assignment]
    ILinkClient.cdn_base_url = f"{mock_base}/c2c"

    # ------------------------------------------------------------ 值编码
    def jsonable(value: Any) -> Any:
        if value is None or isinstance(value, (bool, int, float, str)):
            return normalize(value)
        if isinstance(value, bytes):
            return {"__bytes__": base64.b64encode(value).decode()}
        if isinstance(value, (list, tuple)):
            return [jsonable(item) for item in value]
        if isinstance(value, dict):
            return {str(k): jsonable(v) for k, v in value.items()}
        if hasattr(value, "to_dict"):
            return jsonable(value.to_dict())
        return normalize(repr(value))

    # ------------------------------------------------------------ 卡片
    def media_stub(card: dict[str, Any]) -> Any:
        return SimpleNamespace(
            title_year=card["title_year"],
            type=SimpleNamespace(value=card["type"]) if card.get("type") else None,
            vote_average=card.get("vote_average"),
            detail_link=card["detail_link"],
            get_message_image=lambda default=None: card.get("message_image") or "",
            get_poster_image=lambda default=None: card.get("poster_image") or "",
        )

    def torrent_card(spec: dict[str, Any]) -> dict[str, Any]:
        """真实 MetaInfo 计算卡片中的识别字段（Rust 侧由调用方传入）。"""
        from app.domain.metainfo import MetaInfo
        meta = MetaInfo(title=spec.get("title") or "", subtitle=spec.get("description"))
        from app.domain.context import TorrentInfo
        info = TorrentInfo(uploadvolumefactor=spec.get("uploadvolumefactor"),
                           downloadvolumefactor=spec.get("downloadvolumefactor"))
        card = dict(spec)
        card.update({
            "season_episode": meta.season_episode,
            "resource_term": meta.resource_term,
            "video_term": meta.video_term,
            "release_group": meta.release_group,
            "volume_factor": info.volume_factor,
        })
        return card

    def torrent_stub(card: dict[str, Any]) -> Any:
        torrent = SimpleNamespace(
            site_name=card.get("site_name"),
            title=card.get("title"),
            description=card.get("description"),
            size=card.get("size"),
            volume_factor=card["volume_factor"],
            seeders=card.get("seeders"),
            page_url=card.get("page_url"),
        )
        media = media_stub(card["media"]) if card.get("media") else None
        return SimpleNamespace(torrent_info=torrent, media_info=media)

    def write_temp_file(spec: dict[str, Any]) -> str:
        path = Path(tmp_root) / spec["name"]
        path.write_bytes(base64.b64decode(spec["content_b64"]))
        return str(path)

    # ------------------------------------------------------------ 运行器
    def run_scenarios(scenarios: list[dict[str, Any]], dispatch) -> list[dict[str, Any]]:
        results = []
        for scenario in scenarios:
            state.queue = denormalize(copy.deepcopy(scenario.get("responses") or []))
            state.requests = []
            logs.clear()
            sleeps.clear()
            FakeMonotonic.now = 1000.0
            WxClock.offset = 0.0
            ClawTime.now = 1765000000
            Entropy.reset()
            MemoryBackend._region_caches.clear()
            context: dict[str, Any] = {"images": scenario.get("images") or {}, "forwarded": [], "replies": []}
            step_results = []
            for step in scenario["steps"]:
                try:
                    value = dispatch(context, denormalize(copy.deepcopy(step)))
                    step_results.append({"result": jsonable(value)})
                except Exception as err:  # noqa: BLE001 - 记录 Python 抛出的异常
                    step_results.append({"raises": type(err).__name__, "message": normalize(str(err))})
            entry = dict(scenario)
            entry["outcomes"] = step_results
            entry["requests"] = [render_request(raw) for raw in state.requests]
            entry["sleeps"] = list(sleeps)
            entry["logs"] = list(logs)
            entry["unused_responses"] = len(state.queue)
            if context["forwarded"]:
                entry["forwarded"] = jsonable(context["forwarded"])
            if context["replies"]:
                entry["replies"] = jsonable(context["replies"])
            results.append(entry)
        return results

    # =================================================================== 企业微信加密
    crypto_key = bytes(range(32))
    encoding_key = base64.b64encode(crypto_key).decode().rstrip("=")
    cb_token = "fake-callback-token"
    corp_id = "wwfakecorp0001"
    prefix_holder = {"value": b"1234567890123456"}
    wxcrypt.Prpcrypt.get_random_str = staticmethod(lambda: prefix_holder["value"])  # type: ignore[assignment]

    def crypt_outcome(fn):
        try:
            code, value = fn()
            if isinstance(value, bytes):
                try:
                    value = value.decode("utf-8")
                except UnicodeDecodeError:
                    value = {"__bytes__": base64.b64encode(value).decode()}
            return {"code": code, "value": value}
        except Exception as err:  # noqa: BLE001
            return {"raises": type(err).__name__, "message": str(err)}

    crypto: dict[str, Any] = {
        "key": {"encoding_aes_key": encoding_key, "token": cb_token, "receive_id": corp_id},
        "sha1": [],
        "pkcs7": [],
        "encrypt": [],
        "decrypt": [],
        "verify_url": [],
        "invalid_keys": [],
    }
    for args in (
        [cb_token, "1700000000", "nonce", "payload"],
        [cb_token, "1700000000", "nonce", None],
        ["", "", "", ""],
        ["中文令牌", "1765000000", "Nonce-Z", "abc+/="],
        [None, "1", "2", "3"],
    ):
        crypto["sha1"].append({"args": args, **crypt_outcome(lambda: wxcrypt.SHA1.getSHA1(*args))})
    for length in (0, 1, 31, 32, 33, 64):
        data = b"a" * length
        crypto["pkcs7"].append({"length": length, "encoded_b64": base64.b64encode(wxcrypt.PKCS7Encoder().encode(data)).decode()})

    crypt = wxcrypt.WXBizMsgCrypt(cb_token, encoding_key, corp_id)
    messages = [
        ("ascii", "<xml><ToUserName><![CDATA[wwfakecorp0001]]></ToUserName><Content><![CDATA[hello]]></Content></xml>", b"1234567890123456"),
        ("chinese", "<xml><Content><![CDATA[中文消息 🎬]]></Content></xml>", b"9876543210987654"),
        ("empty", "", b"1000000000000000"),
        ("aligned", "x" * (64 - 16 - 4 - len(corp_id)), b"5555555555555555"),
        ("long", "长" * 300, b"1111111111111111"),
    ]
    for name, text, prefix in messages:
        prefix_holder["value"] = prefix
        outcome = crypt_outcome(lambda: crypt.EncryptMsg(text, "nonce-1", "1765000000"))
        crypto["encrypt"].append({
            "name": name, "message": text, "random_prefix": prefix.decode(), "nonce": "nonce-1",
            "timestamp": "1765000000", **outcome,
        })
    prefix_holder["value"] = b"1234567890123456"
    ok_xml = crypt.EncryptMsg(messages[0][1], "nonce-1", "1765000000")[1]
    ok_encrypt = ok_xml.split("<Encrypt><![CDATA[", 1)[1].split("]]>", 1)[0]
    ok_signature = ok_xml.split("<MsgSignature><![CDATA[", 1)[1].split("]]>", 1)[0]
    other = wxcrypt.WXBizMsgCrypt(cb_token, encoding_key, "other-corp")

    def bad_receive_id_cipher() -> str:
        cipher = wxcrypt.AES.new(crypto_key, wxcrypt.AES.MODE_CBC, crypto_key[:16])
        msg = b"<xml/>"
        plain = b"1234567890123456" + len(msg).to_bytes(4, "big") + msg + b"\xff\xfe"
        plain = wxcrypt.PKCS7Encoder().encode(plain)
        return base64.b64encode(cipher.encrypt(plain)).decode()

    def zero_pad_cipher() -> str:
        cipher = wxcrypt.AES.new(crypto_key, wxcrypt.AES.MODE_CBC, crypto_key[:16])
        return base64.b64encode(cipher.encrypt(b"1234567890123456" + b"\x00" * 16)).decode()

    def sign(encrypt: str, timestamp: str = "1765000000", nonce: str = "nonce-1") -> str:
        return hashlib.sha1("".join(sorted([cb_token, timestamp, nonce, encrypt])).encode()).hexdigest()

    def envelope(encrypt: str) -> str:
        return f"<xml><ToUserName><![CDATA[{corp_id}]]></ToUserName><Encrypt><![CDATA[{encrypt}]]></Encrypt><AgentID>1000002</AgentID></xml>"

    bad_uid = bad_receive_id_cipher()
    zero_pad = zero_pad_cipher()
    short_cipher = base64.b64encode(b"0123456789").decode()
    decrypt_cases = [
        ("ok", "self", ok_xml, ok_signature, "1765000000", "nonce-1"),
        ("ok-envelope", "self", envelope(ok_encrypt), ok_signature, "1765000000", "nonce-1"),
        ("bad-signature", "self", ok_xml, "bad", "1765000000", "nonce-1"),
        ("other-corp", "other", ok_xml, ok_signature, "1765000000", "nonce-1"),
        ("broken-xml", "self", "broken", "sig", "1765000000", "nonce-1"),
        ("missing-encrypt", "self", "<xml/>", "sig", "1765000000", "nonce-1"),
        ("empty-encrypt", "self", "<xml><Encrypt/></xml>", "sig", "1765000000", "nonce-1"),
        ("nested-encrypt-ignored", "self", f"<xml><Inner><Encrypt>{ok_encrypt}</Encrypt></Inner></xml>", ok_signature, "1765000000", "nonce-1"),
        ("bad-base64", "self", envelope("@@@@"), sign("@@@@"), "1765000000", "nonce-1"),
        ("short-cipher", "self", envelope(short_cipher), sign(short_cipher), "1765000000", "nonce-1"),
        ("invalid-utf8-receive-id", "self", envelope(bad_uid), sign(bad_uid), "1765000000", "nonce-1"),
        ("zero-padding", "self", envelope(zero_pad), sign(zero_pad), "1765000000", "nonce-1"),
    ]
    for name, who, xml, signature, ts, nonce in decrypt_cases:
        target = crypt if who == "self" else other
        crypto["decrypt"].append({
            "name": name, "receive_id": corp_id if who == "self" else "other-corp", "post_data": xml,
            "msg_signature": signature, "timestamp": ts, "nonce": nonce,
            **crypt_outcome(lambda: target.DecryptMsg(xml, signature, ts, nonce)),
        })
    verify_cases = [
        ("ok", ok_signature, "1765000000", "nonce-1", ok_encrypt),
        ("bad-signature", "bad", "1765000000", "nonce-1", ok_encrypt),
        ("bad-base64", sign("@@@@"), "1765000000", "nonce-1", "@@@@"),
        ("invalid-utf8-receive-id", sign(bad_uid), "1765000000", "nonce-1", bad_uid),
    ]
    for name, signature, ts, nonce, echostr in verify_cases:
        crypto["verify_url"].append({
            "name": name, "msg_signature": signature, "timestamp": ts, "nonce": nonce, "echostr": echostr,
            **crypt_outcome(lambda: crypt.VerifyURL(signature, ts, nonce, echostr)),
        })
    for invalid in (None, "", "invalid-key", encoding_key[:-1], encoding_key + "A"):
        try:
            wxcrypt.WXBizMsgCrypt(cb_token, invalid, corp_id)
            crypto["invalid_keys"].append({"key": invalid, "valid": True})
        except Exception as err:  # noqa: BLE001
            crypto["invalid_keys"].append({"key": invalid, "valid": False, "raises": type(err).__name__})

    # =================================================================== 企业微信客户端
    wx_config = {
        "WECHAT_CORPID": corp_id,
        "WECHAT_APP_SECRET": "fake-app-secret",
        "WECHAT_APP_ID": "1000002",
        "WECHAT_PROXY": "{mock}",
    }
    token_ok = {"json": {"errcode": 0, "errmsg": "ok", "access_token": "fake-access-token-1", "expires_in": 7200}}
    token_ok2 = {"json": {"errcode": 0, "errmsg": "ok", "access_token": "fake-access-token-2", "expires_in": 7200}}
    sent_ok = {"json": {"errcode": 0, "errmsg": "ok"}}
    png = base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"\x00" * 24).decode()
    jpg = base64.b64encode(b"\xff\xd8\xff\xe0" + b"\x11" * 20).decode()
    long_text = "\n".join(f"第{i}行：这是一段用于测试企业微信消息按字节拆分的较长中文内容。" for i in range(1, 50))
    huge_line = "超长单行" * 700
    media_cards = [
        {"title_year": "流浪地球2 (2023)", "type": "电影", "vote_average": 8.3,
         "detail_link": "https://www.themoviedb.org/movie/842675",
         "message_image": "https://image.tmdb.org/t/p/w500/backdrop.jpg",
         "poster_image": "https://image.tmdb.org/t/p/w500/poster.jpg"},
        {"title_year": "三体 (2023)", "type": "电视剧", "vote_average": 0,
         "detail_link": "https://www.themoviedb.org/tv/204541",
         "message_image": "https://image.tmdb.org/t/p/w500/b2.jpg",
         "poster_image": "https://image.tmdb.org/t/p/w500/p2.jpg"},
        {"title_year": "Unknown", "type": None, "vote_average": 7,
         "detail_link": "", "message_image": "", "poster_image": ""},
    ]
    torrent_cards = [
        torrent_card({"site_name": "测试站", "title": "The.Wandering.Earth.II.2023.2160p.WEB-DL.H265.DDP5.1-ADWeb",
                      "description": "流浪地球2 4K", "size": 23622320128.0, "seeders": 120,
                      "page_url": "https://pt.example/details.php?id=1",
                      "uploadvolumefactor": 1.0, "downloadvolumefactor": 0.0, "media": media_cards[0]}),
        torrent_card({"site_name": "SiteB", "title": "Three-Body.S01E01-E30.2023.1080p.WEB-DL.H264.AAC-OurTV",
                      "description": None, "size": 1023, "seeders": 5,
                      "page_url": "https://b.example/t/2", "uploadvolumefactor": 2.0,
                      "downloadvolumefactor": 0.5, "media": None}),
        torrent_card({"site_name": "SiteC", "title": "Some.Show.S02.720p.HDTV.x264-GRP",
                      "description": "第二季", "size": 524288.5, "seeders": 0,
                      "page_url": None, "uploadvolumefactor": None, "downloadvolumefactor": None, "media": None}),
    ]

    wx_scenarios: list[dict[str, Any]] = [
        {"name": "init-token-and-send-text", "responses": [token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "下载完成", "text": "流浪地球2\n\n已入库", "link": "https://mp.example/x"}]},
        {"name": "send-text-to-user-no-title", "responses": [token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": None, "text": "只有正文", "userid": "zhangsan"}]},
        {"name": "send-title-only-and-empty", "responses": [token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "仅标题"},
                   {"op": "send_msg", "title": None, "text": None}]},
        {"name": "send-long-text-split", "responses": [token_ok] + [sent_ok] * 8,
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "长消息", "text": long_text + "\n" + huge_line}]},
        {"name": "send-chunk-failure-stops", "responses": [token_ok, sent_ok, {"json": {"errcode": 45009, "errmsg": "api freq out of limit"}}],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "长消息", "text": long_text}]},
        {"name": "send-news-image", "responses": [token_ok, sent_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "新片上线", "text": "简介\n\n第二段", "image": "https://image.tmdb.org/t/p/w500/a.jpg", "link": "https://mp.example/m/1", "userid": "lisi"},
                   {"op": "send_msg", "title": None, "text": "\n  首行作为标题  \n其余", "image": "https://img.example/b.png"}]},
        {"name": "token-expired-errcode-refresh-retry", "responses": [token_ok, {"json": {"errcode": 42001, "errmsg": "access_token expired"}}, token_ok2, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "重试", "text": "令牌过期"}]},
        {"name": "token-invalid-errcode-exhausts-retries", "responses": [token_ok, {"json": {"errcode": 40014, "errmsg": "invalid access_token"}}, token_ok2, {"json": {"errcode": 41001, "errmsg": "access_token missing"}}, token_ok2, {"json": {"errcode": 40014, "errmsg": "invalid"}}, token_ok2],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "重试耗尽"}]},
        {"name": "send-other-errcode-false", "responses": [token_ok, {"json": {"errcode": 60020, "errmsg": "not allow to access from your ip"}}],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "被拒"}]},
        {"name": "send-http-500-false", "responses": [token_ok, {"status": 500, "text": "oops"}],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "服务端错误"}]},
        {"name": "send-non-json-false", "responses": [token_ok, {"text": "not json"}],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "非 JSON"}]},
        {"name": "send-no-response-false", "responses": [token_ok, {"drop": True}],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "无响应"}]},
        {"name": "token-errcode-returns-none", "responses": [{"json": {"errcode": 40013, "errmsg": "invalid corpid"}}, {"json": {"errcode": 40013, "errmsg": "invalid corpid"}}, {"json": {"errcode": 40013, "errmsg": "invalid corpid"}}],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "无令牌"}, {"op": "get_state"}]},
        {"name": "token-http-error-no-retry", "responses": [{"status": 502, "text": "bad gateway"}, token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "恢复后发送"}]},
        {"name": "token-no-response-retries-then-raises", "responses": [{"drop": True}, {"drop": True}, {"drop": True}],
         "steps": [{"op": "new", "config": wx_config}]},
        {"name": "token-no-response-then-recovers", "responses": [{"drop": True}, token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "恢复"}]},
        {"name": "token-cache-and-expiry", "responses": [token_ok, sent_ok, sent_ok, token_ok2, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "一"},
                   {"op": "advance_clock", "seconds": 7199},
                   {"op": "send_msg", "title": "二"},
                   {"op": "advance_clock", "seconds": 1},
                   {"op": "send_msg", "title": "三"}]},
        {"name": "config-incomplete", "responses": [],
         "steps": [{"op": "new", "config": {"WECHAT_CORPID": corp_id, "WECHAT_PROXY": "{mock}"}}, {"op": "get_state"}]},
        {"name": "send-medias", "responses": [token_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_medias_msg", "medias": media_cards, "userid": None}]},
        {"name": "send-torrents", "responses": [token_ok, sent_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_torrents_msg", "torrents": torrent_cards, "userid": "wangwu", "title": "搜索结果", "link": "https://mp.example/s"}]},
        {"name": "send-native-image-data-url", "responses": [token_ok, {"json": {"errcode": 0, "errmsg": "ok", "type": "image", "media_id": "MEDIA_1", "created_at": "1765000000"}}, sent_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": "二维码", "text": "请扫码", "image": f"data:image/png;base64,{png}", "native_image": True, "userid": "u1", "link": "ignored"}]},
        {"name": "send-native-image-http", "responses": [token_ok, {"body_b64": jpg, "content_type": "image/jpeg"}, {"json": {"errcode": 0, "media_id": "MEDIA_2"}}, sent_ok],
         "steps": [{"op": "new", "config": wx_config}, {"op": "send_msg", "title": None, "text": None, "image": "{mock}/images/qr.jpg", "native_image": True}]},
        {"name": "send-native-image-invalid", "responses": [token_ok, {"json": {"errcode": 40004, "errmsg": "invalid media type"}}],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_msg", "title": "坏图", "image": "data:image/png;base64,AAAA", "native_image": True},
                   {"op": "send_msg", "title": "坏图", "image": "data:image/gif;base64,R0lGODlhAQABAAAAACw=", "native_image": True},
                   {"op": "send_msg", "title": "上传失败", "image": f"data:image/png;base64,{png}", "native_image": True}]},
        {"name": "send-file", "responses": [token_ok, {"json": {"errcode": 0, "media_id": "FILE_1"}}, sent_ok, sent_ok],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "send_file", "file": {"name": "report.txt", "content_b64": base64.b64encode("报表内容 data".encode()).decode()}, "file_name": "月报 \"v1\".txt", "title": "附件", "text": "请查收", "userid": "u2"},
                   {"op": "send_file", "file": {"name": "tiny.bin", "content_b64": base64.b64encode(b"123").decode()}}]},
        {"name": "download-media", "responses": [token_ok, {"body_b64": png, "content_type": "image/png"}, {"json": {"errcode": 40007, "errmsg": "invalid media_id"}}, {"body_b64": jpg, "content_type": "application/octet-stream"}, {"body_b64": "", "content_type": "image/jpeg"}],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "download_media_to_data_url", "media_id": "MEDIA_A"},
                   {"op": "download_media_to_data_url", "media_id": "MEDIA_B"},
                   {"op": "download_media_bytes", "media_id": "MEDIA_C"},
                   {"op": "download_media_bytes", "media_id": "MEDIA_D"},
                   {"op": "download_media_bytes", "media_id": ""}]},
        {"name": "menus", "responses": [token_ok, sent_ok, {"json": {"errcode": 0, "errmsg": "deleted"}}],
         "steps": [{"op": "new", "config": wx_config},
                   {"op": "create_menus", "commands": {
                       "/cookiecloud": {"description": "同步站点", "category": "站点"},
                       "/sites": {"description": "查询站点", "category": "站点"},
                       "/subscribes": {"description": "查询订阅", "category": "订阅"},
                       "/nocat": {"description": "无分类"},
                       "/empty": {"description": "空分类", "category": ""},
                       "/a1": {"description": "a1", "category": "管理"}, "/a2": {"description": "a2", "category": "管理"},
                       "/a3": {"description": "a3", "category": "管理"}, "/a4": {"description": "a4", "category": "管理"},
                       "/a5": {"description": "a5", "category": "管理"}, "/a6": {"description": "a6", "category": "管理"},
                       "/x": {"description": "第四类", "category": "其他"}}},
                   {"op": "delete_menus"}]},
    ]

    def wx_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        op = step.pop("op")
        if op == "new":
            context["client"] = WeChat(name="wechat-test", **step["config"])
            return None
        if op == "advance_clock":
            WxClock.offset += step["seconds"]
            return None
        client = context["client"]
        if op == "send_msg":
            return client.send_msg(**step)
        if op == "send_medias_msg":
            return client.send_medias_msg(medias=[media_stub(c) for c in step["medias"]], userid=step.get("userid"))
        if op == "send_torrents_msg":
            return client.send_torrents_msg(torrents=[torrent_stub(c) for c in step["torrents"]], userid=step.get("userid"), title=step.get("title"), link=step.get("link"))
        if op == "send_file":
            path = write_temp_file(step.pop("file"))
            return client.send_file(file_path=path, **step)
        if op == "download_media_to_data_url":
            return client.download_media_to_data_url(step["media_id"])
        if op == "download_media_bytes":
            return client.download_media_bytes(step["media_id"])
        if op == "create_menus":
            return client.create_menus(step["commands"])
        if op == "delete_menus":
            return client.delete_menus()
        if op == "get_state":
            return client.get_state()
        raise ValueError(op)

    # =================================================================== 企业微信解析
    class ReplyRecorder:
        """记录管理员拒绝提示等回复。"""

        def __init__(self, context: dict[str, Any]) -> None:
            self.context = context

        def send_msg(self, **kwargs: Any) -> bool:
            self.context["replies"].append(kwargs)
            return True

        def answer_callback_query(self, **kwargs: Any) -> bool:
            self.context["replies"].append({"answer_callback_query": kwargs})
            return True

        bot_username = None

    def make_module(cls, conf: NotificationConf, context: dict[str, Any], channel):
        module = cls.__new__(cls)
        module._channel = channel
        recorder = ReplyRecorder(context)
        recorder.bot_username = context.get("bot_username")
        module.get_config = lambda source: conf if source == conf.name else None  # type: ignore[method-assign]
        module.get_instance = lambda name: recorder  # type: ignore[method-assign]
        return module

    def encrypt_callback(xml: str, prefix: str = "2222222222222222") -> dict[str, Any]:
        prefix_holder["value"] = prefix.encode()
        payload = crypt.EncryptMsg(xml, "cb-nonce", "1765000001")[1]
        signature = payload.split("<MsgSignature><![CDATA[", 1)[1].split("]]>", 1)[0]
        return {"body": payload, "args": {"msg_signature": signature, "timestamp": "1765000001", "nonce": "cb-nonce"}}

    def wx_xml(msg_type: str, from_user: str = "zhangsan", **fields: str) -> str:
        parts = [f"<ToUserName><![CDATA[{corp_id}]]></ToUserName>", f"<FromUserName><![CDATA[{from_user}]]></FromUserName>",
                 "<CreateTime>1765000001</CreateTime>", f"<MsgType><![CDATA[{msg_type}]]></MsgType>"]
        parts += [f"<{k}><![CDATA[{v}]]></{k}>" for k, v in fields.items()]
        parts.append("<AgentID>1000002</AgentID>")
        return "<xml>" + "".join(parts) + "</xml>"

    wx_app_conf = {"WECHAT_CORPID": corp_id, "WECHAT_APP_SECRET": "fake-app-secret", "WECHAT_APP_ID": "1000002",
                   "WECHAT_TOKEN": cb_token, "WECHAT_ENCODING_AESKEY": encoding_key, "WECHAT_ADMINS": "admin1, admin2"}
    wx_parse_cases: list[tuple[str, dict[str, Any], dict[str, Any]]] = []

    def add_app(name: str, xml: str, conf: dict[str, Any] = wx_app_conf, **override: Any) -> None:
        payload = encrypt_callback(xml)
        payload.update(override)
        wx_parse_cases.append((name, conf, payload))

    add_app("text", wx_xml("text", Content="你好 MoviePilot", MsgId="1"))
    add_app("text-admin-command", wx_xml("text", from_user="admin1", Content="/sites"))
    add_app("text-non-admin-command", wx_xml("text", Content="/sites"))
    add_app("text-empty-content", wx_xml("text", Content=""))
    add_app("image-media-id", wx_xml("image", PicUrl="https://wx.example/pic", MediaId="MID_1"))
    add_app("image-pic-url-only", wx_xml("image", PicUrl="https://wx.example/pic2"))
    add_app("voice", wx_xml("voice", MediaId="VOICE_1", Recognition="  订阅 流浪地球  ", Format="amr"))
    add_app("voice-no-media", wx_xml("voice", Recognition=""))
    add_app("file", wx_xml("file", MediaId="FILE_1", FileName="说明.pdf"))
    add_app("event-click-admin", wx_xml("event", from_user="admin2", Event="click", EventKey="/subscribes"))
    add_app("event-click-non-admin", wx_xml("event", Event="click", EventKey="/subscribes"))
    add_app("event-enter-agent", wx_xml("event", Event="enter_agent", EventKey=""))
    add_app("video-unsupported", wx_xml("video", MediaId="V1"))
    add_app("missing-from-user", "<xml><MsgType><![CDATA[text]]></MsgType><Content>hi</Content></xml>")
    add_app("element-first-child", "<xml><MsgType><![CDATA[text]]></MsgType><FromUserName><Nested>x</Nested></FromUserName><Content>hi</Content></xml>")
    add_app("plain-text-fields", "<xml><FromUserName>plainuser</FromUserName><MsgType>text</MsgType><Content>纯文本 &amp; 实体</Content></xml>")
    add_app("no-admins-command-allowed", wx_xml("text", Content="/sites"), conf={**wx_app_conf, "WECHAT_ADMINS": ""})
    add_app("bad-signature", wx_xml("text", Content="x"), args={"msg_signature": "bad", "timestamp": "1765000001", "nonce": "cb-nonce"})
    add_app("missing-args", wx_xml("text", Content="x"), args={"timestamp": "1765000001", "nonce": "cb-nonce"})
    wx_parse_cases.append(("empty-body", wx_app_conf, {"body": "", "args": {"msg_signature": "s", "timestamp": "1", "nonce": "n"}}))
    wx_parse_cases.append(("invalid-aes-key", {**wx_app_conf, "WECHAT_ENCODING_AESKEY": "short"}, encrypt_callback(wx_xml("text", Content="x"))))

    bot_conf = {"WECHAT_MODE": "bot", "WECHAT_BOT_ID": "fake-bot", "WECHAT_BOT_SECRET": "fake-secret",
                "WECHAT_ADMINS": "admin1", "WECHAT_BOT_CHAT_ID": "user:owner"}
    bot_cases = [
        ("bot-text", {"cmd": "aibot_msg_callback", "body": {"msgtype": "text", "chattype": "single", "from": {"userid": "zhangsan"}, "text": {"content": "@MP机器人 你好  "}}}),
        ("bot-group-ignored", {"body": {"msgtype": "text", "chattype": "group", "from": {"userid": "zhangsan"}, "text": {"content": "hi"}}}),
        ("bot-no-sender", {"body": {"msgtype": "text", "text": {"content": "hi"}}}),
        ("bot-image", {"body": {"msgtype": "image", "from": {"userid": "u1"}, "image": {"url": "https://wx.example/img", "aeskey": "KEY", "mime_type": "image/png"}}}),
        ("bot-mixed", {"body": {"msgtype": "mixed", "from": {"userid": "u1"}, "mixed": {"msg_item": [
            {"msgtype": "text", "text": {"content": "第一段"}}, {"msgtype": "image", "image": {"download_url": "https://wx.example/m1"}},
            {"msgtype": "text", "text": {"content": " 第二段 "}}, {"msgtype": "image", "image": {"cdnurl": "https://wx.example/m2", "encrypt_key": "EK", "content_type": "image/jpeg"}}]}}}),
        ("bot-voice", {"body": {"msgtype": "voice", "from": {"userid": "u1"}, "voice": {"content": "语音转写"}}}),
        ("bot-voice-empty", {"body": {"msgtype": "voice", "from": {"userid": "u1"}, "voice": {}}}),
        ("bot-file", {"body": {"msgtype": "file", "from": {"userid": "u1"}, "file": {"download_url": "https://wx.example/f?a=1&b=中", "name": "a.txt", "content_type": "text/plain", "size": 12}}}),
        ("bot-quote-fallback", {"body": {"msgtype": "event", "from": {"userid": "u1"}, "quote": {"msgtype": "text", "text": {"content": "引用文字"}}}}),
        ("bot-quote-image", {"body": {"msgtype": "event", "from": {"userid": "u1"}, "quote": {"msgtype": "image", "image": {"url": "https://wx.example/q"}}}}),
        ("bot-command-non-admin", {"body": {"msgtype": "text", "from": {"userid": "u9"}, "text": {"content": "/sites"}}}),
        ("bot-command-owner", {"body": {"msgtype": "text", "from": {"userid": "owner"}, "text": {"content": "/sites"}}}),
        ("bot-empty", {"body": {"msgtype": "text", "from": {"userid": "u1"}, "text": {"content": "@机器人"}}}),
        ("bot-double-encoded", json.dumps(json.dumps({"body": {"msgtype": "text", "from": {"userid": "u1"}, "text": {"content": "双重编码"}}}))),
        ("bot-invalid-json", "{not json"),
        ("bot-list-json", "[1, 2]"),
    ]

    wx_parse_scenarios: list[dict[str, Any]] = []
    for name, conf, payload in wx_parse_cases:
        wx_parse_scenarios.append({"name": name, "steps": [{"op": "parse", "config": conf, "body": payload["body"], "args": payload["args"]}]})
    for name, body in bot_cases:
        wx_parse_scenarios.append({"name": name, "steps": [{"op": "parse", "config": bot_conf, "body": body if isinstance(body, str) else json.dumps(body, ensure_ascii=False), "args": {}}]})

    def wx_parse_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        conf = NotificationConf(name="wechat-test", type="wechat", config=step["config"], enabled=True)
        module = make_module(WechatModule, conf, context, NotificationChannel.Wechat)
        return module.message_parser(source="wechat-test", body=step["body"], form=None, args=step["args"])

    # =================================================================== Telegram 客户端
    Telegram._run_polling = lambda self: None  # type: ignore[assignment]

    class FakeImageHelper:
        """按场景的 images 映射返回图片字节。"""

        current: dict[str, str] = {}

        def fetch_image(self, url: str, *args: Any, **kwargs: Any) -> Any:
            data = FakeImageHelper.current.get(url)
            return base64.b64decode(data) if data else None

    tg_mod.ImageHelper = FakeImageHelper  # type: ignore[assignment]

    markdown_table: dict[str, str] = {}
    real_standardize = tg_mod.standardize

    def recording_standardize(text: str, *args: Any, **kwargs: Any) -> str:
        result = real_standardize(text, *args, **kwargs)
        markdown_table[text] = result
        return result

    tg_mod.standardize = recording_standardize  # type: ignore[assignment]

    tg_token = "123456:FAKE-test-token"
    tg_config = {"TELEGRAM_TOKEN": tg_token, "TELEGRAM_CHAT_ID": "10001", "API_URL": "{mock}"}
    me_ok = {"json": {"ok": True, "result": {"id": 123456, "is_bot": True, "first_name": "MP", "username": "mp_test_bot"}}}

    def tg_msg(message_id: int, chat_id: Any = 10001) -> dict[str, Any]:
        return {"json": {"ok": True, "result": {"message_id": message_id, "chat": {"id": chat_id, "type": "private"}, "date": 1765000000}}}

    def tg_err(code: int, description: str, parameters: Any = None) -> dict[str, Any]:
        payload: dict[str, Any] = {"ok": False, "error_code": code, "description": description}
        if parameters is not None:
            payload["parameters"] = parameters
        return {"status": code, "json": payload}

    tg_true = {"json": {"ok": True, "result": True}}
    long_plain = "\n".join(f"第{i:03d}行 plain text line with some content ~*_[]()" for i in range(1, 140))
    long_html = "<b>标题</b>\n<blockquote>" + "\n".join(f"<i>第{i}行</i> &amp; <a href=\"https://x.example/{i}\">链接{i}</a> 😀" for i in range(1, 400)) + "</blockquote>"
    buttons = [[{"text": "订阅", "callback_data": "/subscribe 1"}, {"text": "详情", "url": "https://mp.example/d"}],
               [{"text": "无效", "url": "   "}, {"text": "空回调", "callback_data": ""}], []]
    poster = base64.b64encode(b"\xff\xd8\xff\xe0" + b"POSTER" * 4).decode()

    tg_scenarios: list[dict[str, Any]] = [
        {"name": "init-getme", "responses": [me_ok], "steps": [{"op": "new", "config": tg_config}, {"op": "bot_username"}]},
        {"name": "init-getme-failure", "responses": [tg_err(401, "Unauthorized")], "steps": [{"op": "new", "config": tg_config}, {"op": "bot_username"}]},
        {"name": "config-incomplete", "responses": [], "steps": [{"op": "new", "config": {"TELEGRAM_CHAT_ID": tg_config["TELEGRAM_CHAT_ID"], "API_URL": "{mock}"}},
                                                                {"op": "send_msg", "title": "x"}, {"op": "delete_msg", "message_id": 1}]},
        {"name": "send-plain", "responses": [me_ok, tg_msg(11)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "下载完成\n", "text": "流浪地球2 *粗体* _x_", "link": "https://mp.example/a?b=1&c=~", "parse_mode": "plain"}]},
        {"name": "send-html-buttons", "responses": [me_ok, tg_msg(12, "-100200")],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "A & B <c>", "text": "<b>正文</b>", "link": "https://mp.example/?a=\"1\"", "buttons": buttons, "parse_mode": "HTML", "userid": "777", "disable_web_page_preview": True}]},
        {"name": "send-markdown-default", "responses": [me_ok, tg_msg(13)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "标题 [1]", "text": "**加粗** 和 `代码` 以及 1. 列表\n- 项目", "link": "https://mp.example/x_(y)"}]},
        {"name": "send-force-reply-and-private", "responses": [me_ok, tg_msg(14, 555), tg_msg(15, 42)],
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "send_msg", "title": "请输入", "force_reply": True, "original_message_id": 9, "original_chat_id": "555", "parse_mode": "plain"},
                   {"op": "send_msg", "title": "私聊", "userid": "42", "private_delivery": True, "original_chat_id": "-100", "parse_mode": "plain"}]},
        {"name": "send-empty", "responses": [me_ok], "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": None, "text": None}]},
        {"name": "send-photo-with-caption", "responses": [me_ok, tg_msg(16)], "images": {"https://img.example/p.jpg": poster},
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "海报", "text": "说明", "image": "https://img.example/p.jpg", "parse_mode": "HTML", "buttons": [[{"text": "看", "url": "https://mp.example"}]]}]},
        {"name": "send-photo-fetch-failed-text", "responses": [me_ok, tg_msg(17)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "海报", "image": "https://img.example/missing.jpg", "parse_mode": "plain"}]},
        {"name": "send-photo-network-retry-fallback", "responses": [me_ok, {"drop": True}, {"drop": True}, {"drop": True}, tg_msg(18)], "images": {"https://img.example/p.jpg": poster},
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "海报", "text": "网络失败", "image": "https://img.example/p.jpg", "parse_mode": "plain"}]},
        {"name": "send-photo-rejected-fallback", "responses": [me_ok, tg_err(400, "Bad Request: IMAGE_PROCESS_FAILED"), tg_msg(19)], "images": {"https://img.example/p.jpg": poster},
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "海报", "image": "https://img.example/p.jpg", "parse_mode": "HTML"}]},
        {"name": "send-400-retried", "responses": [me_ok, tg_err(400, "Bad Request: can't parse entities"), tg_err(400, "Bad Request: can't parse entities"), tg_err(400, "Bad Request: can't parse entities")],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "坏格式", "parse_mode": "HTML"}]},
        {"name": "send-500-then-ok", "responses": [me_ok, tg_err(502, "Bad Gateway"), tg_msg(20)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "重试成功", "parse_mode": "plain"}]},
        {"name": "send-non-json", "responses": [me_ok, {"status": 502, "text": "<html>bad gateway</html>"}, {"status": 502, "text": "<html>bad gateway</html>"}, {"status": 502, "text": "<html>bad gateway</html>"}],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "非 JSON", "parse_mode": "plain"}]},
        {"name": "send-429-wait-then-ok", "responses": [me_ok, tg_err(429, "Too Many Requests: retry after 5", {"retry_after": 5}), tg_msg(21)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "限流", "parse_mode": "plain"}]},
        {"name": "send-429-over-budget", "responses": [me_ok, tg_err(429, "Too Many Requests: retry after 120", {"retry_after": 120})],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "限流超限", "parse_mode": "plain"},
                   {"op": "send_msg", "title": "冷却中", "parse_mode": "plain"},
                   {"op": "send_msg", "title": "冷却中不等待", "parse_mode": "plain", "wait_for_rate_limit": False}]},
        {"name": "send-429-text-retry-after", "responses": [me_ok, tg_err(429, "Too Many Requests: retry after 3"), tg_msg(22)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "文本冷却", "parse_mode": "plain"}]},
        {"name": "send-429-no-retry", "responses": [me_ok, tg_err(429, "Too Many Requests")],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "不等待", "parse_mode": "plain", "wait_for_rate_limit": False}]},
        {"name": "send-long-plain", "responses": [me_ok, tg_msg(23), tg_msg(24)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "长文本", "text": long_plain, "parse_mode": "plain", "buttons": [[{"text": "A", "callback_data": "a"}]]}]},
        {"name": "send-long-html", "responses": [me_ok, tg_msg(26), tg_msg(27)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "text": long_html, "parse_mode": "html"}]},
        {"name": "send-long-plain-with-photo", "responses": [me_ok, tg_msg(29), tg_msg(30), tg_msg(31)], "images": {"https://img.example/p.jpg": poster},
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "title": "图文长", "text": long_plain[:3000], "image": "https://img.example/p.jpg", "parse_mode": "text"}]},
        {"name": "send-long-plain-partial-retry", "responses": [me_ok, tg_msg(32), tg_err(500, "Internal Server Error"), tg_msg(33)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_msg", "text": long_plain, "parse_mode": "plain"}]},
        {"name": "topic-and-mapping", "responses": [me_ok, tg_msg(35), tg_msg(36, 777)],
         "steps": [{"op": "new", "config": {**tg_config, "TELEGRAM_TOPIC_ID": "12"}},
                   {"op": "send_msg", "title": "默认话题", "parse_mode": "plain"},
                   {"op": "send_msg", "title": "用户", "userid": "777", "parse_mode": "plain"}]},
        {"name": "topic-invalid", "responses": [me_ok, tg_msg(37)],
         "steps": [{"op": "new", "config": {**tg_config, "TELEGRAM_TOPIC_ID": "abc"}}, {"op": "send_msg", "title": "无话题", "parse_mode": "plain"}]},
        {"name": "send-medias", "responses": [me_ok, tg_msg(38), tg_msg(39)], "images": {"https://image.tmdb.org/t/p/w500/backdrop.jpg": poster},
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "send_medias_msg", "medias": media_cards, "title": "搜索结果", "link": "https://mp.example/s", "buttons": [[{"text": "1", "callback_data": "select_1"}]], "parse_mode": "HTML"},
                   {"op": "send_medias_msg", "medias": media_cards[1:], "title": "纯文本", "parse_mode": "plain"}]},
        {"name": "send-torrents", "responses": [me_ok, tg_msg(40), tg_msg(41)], "images": {"https://image.tmdb.org/t/p/w500/backdrop.jpg": poster},
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "send_torrents_msg", "torrents": torrent_cards, "title": "种子 <列表>", "parse_mode": "HTML", "userid": "888"},
                   {"op": "send_torrents_msg", "torrents": torrent_cards[1:], "title": "纯文本", "parse_mode": "plain"},
                   {"op": "send_torrents_msg", "torrents": [], "title": "空"}]},
        {"name": "send-file", "responses": [me_ok, tg_msg(42), tg_msg(43), tg_err(400, "Bad Request: file too big")],
         "steps": [{"op": "new", "config": {**tg_config, "TELEGRAM_TOPIC_ID": "7"}},
                   {"op": "send_file", "file": {"name": "report.txt", "content_b64": base64.b64encode("报表".encode()).decode()}, "title": "附件", "text": "说明", "file_name": "月报 \"1\".txt", "parse_mode": "plain", "buttons": [[{"text": "x", "callback_data": "y"}]]},
                   {"op": "send_file", "file": {"name": "cover.png", "content_b64": png}, "parse_mode": "HTML", "userid": "999"},
                   {"op": "send_file", "file": {"name": "big.bin", "content_b64": base64.b64encode(b"0" * 10).decode()}, "parse_mode": "plain"},
                   {"op": "send_file_missing", "path": "{tmp}/missing.bin"}]},
        {"name": "send-image-native", "responses": [me_ok, tg_msg(44)],
         "steps": [{"op": "new", "config": tg_config}, {"op": "send_image", "image": f"data:image/png;base64,{png}", "title": "二维码", "text": "扫码登录", "parse_mode": "plain"},
                   {"op": "send_image", "image": "data:image/png;base64,AAAA", "title": "坏图"}]},
        {"name": "callback-and-commands", "responses": [me_ok, tg_true, tg_err(400, "Bad Request: query is too old"), tg_true, tg_true, tg_true],
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "answer_callback_query", "callback_query_id": "cbq-1", "text": "已收到", "show_alert": True},
                   {"op": "answer_callback_query", "callback_query_id": "cbq-2"},
                   {"op": "register_commands", "commands": {"/sites": {"description": "查询站点"}, "/subscribes": {"description": "订阅", "category": "订阅"}}},
                   {"op": "register_commands", "commands": {}},
                   {"op": "delete_commands"}]},
        {"name": "delete-msg", "responses": [me_ok, tg_true, {"json": {"ok": True, "result": False}}, tg_err(400, "Bad Request: message to delete not found"), tg_err(429, "Too Many Requests", {"retry_after": 2}), tg_true],
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "delete_msg", "message_id": 5},
                   {"op": "delete_msg", "message_id": 6, "chat_id": 777},
                   {"op": "delete_msg", "message_id": 7},
                   {"op": "delete_msg", "message_id": 8}]},
        {"name": "download-file", "responses": [me_ok, {"json": {"ok": True, "result": {"file_id": "F1", "file_path": "photos/file_1.jpg"}}}, {"body_b64": jpg, "content_type": "image/jpeg"},
                                                 {"json": {"ok": True, "result": {"file_id": "F2"}}}, tg_err(400, "Bad Request: invalid file_id")],
         "steps": [{"op": "new", "config": tg_config}, {"op": "download_file", "file_id": "F1"}, {"op": "download_file", "file_id": "F2"}, {"op": "download_file", "file_id": "F3"}]},
        {"name": "handle-updates", "responses": [me_ok, tg_msg(50, 42), tg_msg(51, -100), tg_true, tg_err(400, "Bad Request: query is too old"), tg_true, tg_true, tg_msg(52, 5)],
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "handle_update", "update": {"update_id": 1, "message": {"message_id": 3, "from": {"id": 42, "username": "u"}, "chat": {"id": 42, "type": "private"}, "text": "/start@mp_test_bot payload"}}},
                   {"op": "handle_update", "update": {"update_id": 2, "message": {"message_id": 4, "from": {"id": 42}, "chat": {"id": 42, "type": "private"}, "text": "你好"}}},
                   {"op": "handle_update", "update": {"update_id": 3, "message": {"message_id": 5, "from": {"id": 43}, "chat": {"id": -100, "type": "supergroup"}, "text": "群里闲聊"}}},
                   {"op": "handle_update", "update": {"update_id": 4, "message": {"message_id": 6, "from": {"id": 43}, "chat": {"id": -100, "type": "group"}, "text": "😀 @mp_test_bot 搜索", "entities": [{"type": "mention", "offset": 3, "length": 12}]}}},
                   {"op": "handle_update", "update": {"update_id": 5, "message": {"message_id": 7, "from": {"id": 43}, "chat": {"id": -100, "type": "group"}, "caption": "看这个 @MP_TEST_BOT", "photo": [{"file_id": "p"}], "caption_entities": [{"type": "mention", "offset": 4, "length": 12}]}}},
                   {"op": "handle_update", "update": {"update_id": 6, "message": {"message_id": 8, "from": {"id": 43}, "chat": {"id": -100, "type": "group"}, "text": "/help"}}},
                   {"op": "handle_update", "update": {"update_id": 7, "message": {"message_id": 9, "from": {"id": 43}, "chat": {"id": -100, "type": "group"}, "text": "/sites"}}},
                   {"op": "handle_update", "update": {"update_id": 8, "message": {"message_id": 10, "from": {"id": 43}, "chat": {"id": 5, "type": "channel"}, "text": "频道"}}},
                   {"op": "handle_update", "update": {"update_id": 9, "message": {"message_id": 11, "from": {"id": 43}, "chat": {"id": 5, "type": "private"}, "location": {"x": 1}}}},
                   {"op": "handle_update", "update": {"update_id": 10, "callback_query": {"id": "cb1", "from": {"id": 42, "username": "u"}, "message": {"message_id": 50, "chat": {"id": 42}, "text": "old"}, "data": "select_1"}}},
                   {"op": "handle_update", "update": {"update_id": 11, "callback_query": {"id": "cb2", "from": {"id": 42}, "message": {"message_id": 51, "chat": {"id": 42}}, "data": "x"}}},
                   {"op": "handle_update", "update": {"update_id": 12, "callback_query": {"id": "cb3", "from": {"id": 42}, "data": "no-message"}}},
                   {"op": "handle_update", "update": {"update_id": 13, "edited_message": {"message_id": 1}}},
                   {"op": "send_msg", "title": "映射到最近会话", "userid": "43", "parse_mode": "plain"}]},
        {"name": "handle-updates-no-username", "responses": [tg_err(401, "Unauthorized")],
         "steps": [{"op": "new", "config": tg_config},
                   {"op": "handle_update", "update": {"update_id": 1, "message": {"message_id": 5, "from": {"id": 43}, "chat": {"id": -100, "type": "supergroup"}, "text": "群里闲聊"}}}]},
        {"name": "get-updates", "responses": [me_ok, {"json": {"ok": True, "result": [{"update_id": 9, "message": {"message_id": 1}}]}}, {"json": {"ok": True, "result": []}}],
         "steps": [{"op": "new", "config": tg_config}, {"op": "get_updates", "offset": None, "timeout": 30}, {"op": "get_updates", "offset": 10, "timeout": 30}]},
    ]

    def tg_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        op = step.pop("op")
        FakeImageHelper.current = context["images"]
        if op == "new":
            client = Telegram(name="telegram-test", **step["config"])
            client._forward_to_message_chain = lambda payload: context["forwarded"].append(payload) or True  # type: ignore[assignment]
            context["client"] = client
            return None
        client = context["client"]
        if op == "bot_username":
            return client.bot_username
        if op == "send_msg":
            step.setdefault("title", None)
            return client.send_msg(**step)
        if op == "send_medias_msg":
            step["medias"] = [media_stub(c) for c in step["medias"]]
            return client.send_medias_msg(**step)
        if op == "send_torrents_msg":
            step["torrents"] = [torrent_stub(c) for c in step["torrents"]]
            return client.send_torrents_msg(**step)
        if op == "send_file":
            path = write_temp_file(step.pop("file"))
            return client.send_file(file_path=path, **step)
        if op == "send_file_missing":
            return client.send_file(file_path=step["path"])
        if op == "send_image":
            return client.send_image(**step)
        if op == "answer_callback_query":
            return client.answer_callback_query(**step)
        if op == "register_commands":
            return client.register_commands(step["commands"])
        if op == "delete_commands":
            return client.delete_commands()
        if op == "delete_msg":
            return client.delete_msg(**step)
        if op == "download_file":
            return client.download_file(step["file_id"])
        if op == "handle_update":
            return client._handle_update(step["update"])
        if op == "get_updates":
            return client.bot.get_updates(step["offset"], step["timeout"])
        raise ValueError(op)

    # =================================================================== Telegram 解析
    tg_parse_conf = {**tg_config, "TELEGRAM_ADMINS": "42", "TELEGRAM_USERS": "42,43"}
    tg_parse_cases = [
        ("text-private", tg_parse_conf, {"message_id": 1, "from": {"id": 42, "username": "u42"}, "chat": {"id": 42, "type": "private"}, "text": "搜索 流浪地球"}),
        ("update-envelope", tg_parse_conf, {"update_id": 5, "message": {"message_id": 2, "from": {"id": 43}, "chat": {"id": -100}, "text": "@mp_test_bot   订阅   三体  @mp_test_bot", "reply_to_message": {"message_id": 1}}}),
        ("double-encoded", tg_parse_conf, json.dumps(json.dumps({"message_id": 3, "from": {"id": 43}, "chat": {"id": 43}, "text": "双重"}))),
        ("command-admin", tg_parse_conf, {"message_id": 4, "from": {"id": 42}, "chat": {"id": 42}, "text": "/sites"}),
        ("command-non-admin", tg_parse_conf, {"message_id": 5, "from": {"id": 43}, "chat": {"id": 43}, "text": "/sites"}),
        ("command-chat-id-admin", tg_parse_conf, {"message_id": 6, "from": {"id": 10001}, "chat": {"id": 10001}, "text": "/sites"}),
        ("user-not-whitelisted", tg_parse_conf, {"message_id": 7, "from": {"id": 99}, "chat": {"id": 99}, "text": "hello"}),
        ("no-whitelist", tg_config, {"message_id": 8, "from": {"id": 99}, "chat": {"id": 99}, "text": "hello"}),
        ("photo", tg_parse_conf, {"message_id": 9, "from": {"id": 42}, "chat": {"id": 42}, "caption": "看图", "photo": [{"file_id": "small", "file_size": 10}, {"file_id": "large", "file_size": 999}]}),
        ("document-image", tg_parse_conf, {"message_id": 10, "from": {"id": 42}, "chat": {"id": 42}, "document": {"file_id": "D1", "file_name": "a.png", "mime_type": "image/png", "file_size": 5}}),
        ("document-file", tg_parse_conf, {"message_id": 11, "from": {"id": 42}, "chat": {"id": 42}, "document": {"file_id": "D2", "file_name": "a.pdf", "mime_type": "Application/PDF"}}),
        ("document-no-mime", tg_parse_conf, {"message_id": 12, "from": {"id": 42}, "chat": {"id": 42}, "document": {"file_id": "D3"}}),
        ("voice-and-audio", tg_parse_conf, {"message_id": 13, "from": {"id": 42}, "chat": {"id": 42}, "voice": {"file_id": "V1"}, "audio": {"file_id": "A1"}}),
        ("text-link-entities", tg_parse_conf, {"message_id": 14, "from": {"id": 42}, "chat": {"id": 42}, "text": "😀看 详情 和 这里", "entities": [{"type": "text_link", "offset": 3, "length": 2, "url": "https://a.example"}, {"type": "bold", "offset": 0, "length": 2}, {"type": "text_link", "offset": 8, "length": 2, "url": "https://b.example"}]}),
        ("reply-markup-links", tg_parse_conf, {"message_id": 15, "from": {"id": 42}, "chat": {"id": 42}, "text": "转发", "reply_markup": {"inline_keyboard": [[{"text": "打开", "url": "https://o.example"}, {"text": "回调", "callback_data": "x"}]]}}),
        ("reply-markup-only", tg_parse_conf, {"message_id": 16, "from": {"id": 42}, "chat": {"id": 42}, "reply_markup": {"inline_keyboard": [[{"text": "打开", "url": "https://o.example"}]]}}),
        ("empty-message", tg_parse_conf, {"message_id": 17, "from": {"id": 42}, "chat": {"id": 42}}),
        ("no-sender", tg_parse_conf, {"message_id": 18, "chat": {"id": 42}, "text": "无发送者"}),
        ("callback", tg_parse_conf, {"callback_query": {"id": "cb1", "from": {"id": 43, "username": "u43"}, "message": {"message_id": 20, "chat": {"id": 43}}, "data": "select_2"}}),
        ("callback-command-non-admin", tg_parse_conf, {"callback_query": {"id": "cb2", "from": {"id": 43}, "message": {"message_id": 21, "chat": {"id": 43}}, "data": " /sites"}}),
        ("callback-command-admin", tg_parse_conf, {"callback_query": {"id": "cb3", "from": {"id": 42}, "message": {"message_id": 22, "chat": {"id": 42}}, "data": "/sites"}}),
        ("callback-no-data", tg_parse_conf, {"callback_query": {"id": "cb4", "from": {"id": 42}}}),
        ("invalid-json", tg_parse_conf, "{oops"),
        ("not-object", tg_parse_conf, "[1]"),
        ("empty-object", tg_parse_conf, "{}"),
    ]
    tg_parse_scenarios = []
    for name, conf, body in tg_parse_cases:
        tg_parse_scenarios.append({"name": name, "steps": [{"op": "parse", "config": conf, "body": body if isinstance(body, str) else json.dumps(body, ensure_ascii=False), "bot_username": "mp_test_bot"}]})

    def tg_parse_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        conf = NotificationConf(name="telegram-test", type="telegram", config=step["config"], enabled=True)
        context["bot_username"] = step.get("bot_username")
        module = make_module(TelegramModule, conf, context, NotificationChannel.Telegram)
        return module.message_parser(source="telegram-test", body=step["body"], form=None, args=None)

    # =================================================================== ClawBot 客户端
    claw_config = {"WECHATCLAWBOT_BASE_URL": "{mock}", "WECHATCLAWBOT_ADMINS": "adm", "WECHATCLAWBOT_POLL_TIMEOUT": 15}
    logged_state = {"bot_token": "fake-bot-token", "account_id": "bot@im.bot", "sync_buf": "buf-0", "qrcode": {},
                    "known_targets": {"old@im.wechat": {"username": "旧", "last_active": 1764000000},
                                      "fresh@im.wechat": {"username": "新", "last_active": 1764990000}},
                    "user_context_tokens": {"fresh@im.wechat": "ctx-fresh"}, "base_url": "{mock}"}
    ok_ret = {"json": {"ret": 0}}
    fail_ret = {"json": {"ret": -14, "errmsg": "session timeout"}}
    upload_ok = {"json": {"ret": 0, "upload_param": "UP+PARAM/1"}}
    upload_full = {"json": {"ret": 0, "upload_full_url": "{mock}/cdn/full-upload?x=1"}}
    cdn_ok = {"status": 200, "text": "", "headers": {"x-encrypted-param": "DOWNLOAD_PARAM_1"}}
    long_claw = "\n".join(f"第{i}行 ClawBot 文本拆分测试内容，包含中文与 emoji 😀。" for i in range(1, 80))
    from Crypto.Cipher import AES as _AES
    from Crypto.Util.Padding import pad as _pad
    media_key = bytes(range(100, 116))
    encrypted_media = _AES.new(media_key, _AES.MODE_ECB).encrypt(_pad(b"\x89PNG\r\n\x1a\nPICTURE", 16))

    def claw_ref(kind: str, payload: dict[str, Any]) -> dict[str, Any]:
        """引用内含 base64 编码的地址，需在占位符替换后由调度器编码。"""
        return {"kind": kind, "payload": payload}

    claw_scenarios: list[dict[str, Any]] = [
        {"name": "not-logged-in", "responses": [],
         "steps": [{"op": "new", "config": claw_config}, {"op": "get_state"}, {"op": "send_msg", "title": "x", "userid": "u1"}, {"op": "test_connection"}, {"op": "poll_once"},
                   {"op": "send_msg", "title": "无目标"}]},
        {"name": "send-text-first-candidate", "responses": [ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "下载完成", "text": "流浪地球2\n\n已入库", "link": "https://mp.example/x", "userid": "fresh@im.wechat"}]},
        {"name": "send-text-candidates-fallback", "responses": [fail_ret, {"status": 500, "text": "err"}, {"json": {"errcode": 0}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "候选", "userid": "plainuser"}]},
        {"name": "send-text-http-empty-success", "responses": [{"status": 200, "text": ""}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state}, {"op": "send_msg", "title": "空响应", "userid": "u1"}]},
        {"name": "send-text-all-fail", "responses": [fail_ret] * 28,
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state}, {"op": "send_msg", "title": "全部失败", "userid": "x@im.wechat"}]},
        {"name": "send-success-variants", "responses": [{"json": {"data": {"success": True}}}, {"json": {"status": "sent"}}, {"json": {"result_code": "OK"}}, {"status": 200, "json": {"errmsg": "denied"}}, {"json": {"detail": "ok"}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_text_direct", "to_user": "a", "text": "1"}, {"op": "send_text_direct", "to_user": "a", "text": "2"},
                   {"op": "send_text_direct", "to_user": "a", "text": "3"}, {"op": "send_text_direct", "to_user": "a", "text": "4"}]},
        {"name": "send-long-split", "responses": [ok_ret, ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state}, {"op": "send_msg", "title": None, "text": long_claw, "userid": "u1"}]},
        {"name": "targets-default-and-known", "responses": [ok_ret, ok_ret, ok_ret, ok_ret],
         "steps": [{"op": "new", "config": {**claw_config, "WECHATCLAWBOT_DEFAULT_TARGET": " def@im.wechat "}}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "默认目标"},
                   {"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "近期活跃"},
                   {"op": "advance_time", "seconds": 86400},
                   {"op": "send_msg", "title": "全部已知"}]},
        {"name": "send-image-only", "responses": [{"body_b64": png, "content_type": "image/png"}, upload_ok, cdn_ok, ok_ret, ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "图片", "image": "{mock}/img/poster.png", "userid": "fresh@im.wechat"}]},
        {"name": "send-image-text-native", "responses": [upload_full, cdn_ok, ok_ret, ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "二维码", "text": "请扫码", "image": f"data:image/png;base64,{png}", "native_image": True, "link": "ignored", "userid": "u2"}]},
        {"name": "send-image-upload-fail", "responses": [{"json": {"ret": 1, "errmsg": "no"}}, {"json": {"ret": 1}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": None, "image": f"data:image/png;base64,{png}", "userid": "u3"}]},
        {"name": "send-image-cdn-fail", "responses": [upload_ok, {"status": 500, "text": "cdn down"}, upload_ok, {"status": 200, "text": ""}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": None, "image": f"data:image/png;base64,{png}", "userid": "u4"}]},
        {"name": "send-native-image-invalid", "responses": [],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_msg", "title": "坏", "image": "data:image/png;base64,AAAA", "native_image": True, "userid": "u5"}]},
        {"name": "send-file", "responses": [ok_ret, {"json": {"ret": 1}}, upload_ok, cdn_ok, fail_ret, ok_ret, ok_ret, upload_ok, cdn_ok, ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_file", "file": {"name": "说明.txt", "content_b64": base64.b64encode("附件内容".encode()).decode()}, "title": "附件", "text": "请查收", "userid": "u6"},
                   {"op": "send_file", "file": {"name": "pic.dat", "content_b64": png}, "userid": "u7"},
                   {"op": "send_file_missing", "path": "{tmp}/none.txt"}]},
        {"name": "send-medias-and-torrents", "responses": [ok_ret, ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "send_medias_msg", "medias": media_cards, "userid": "u8"},
                   {"op": "send_torrents_msg", "torrents": torrent_cards, "userid": "u8", "link": "https://mp.example/s"},
                   {"op": "send_medias_msg", "medias": [], "userid": "u8"}]},
        {"name": "qrcode-login-flow", "responses": [
            {"json": {"ret": 0, "qrcode": "QR123", "qrcode_img_content": "https://liteapp.weixin.qq.com/q/abc"}},
            {"json": {"ret": 0, "status": "wait"}},
            {"json": {"ret": 0, "status": "confirmed", "bot_token": "fake-new-token", "ilink_bot_id": "newbot@im.bot", "baseurl": "{mock}/"}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "refresh_qrcode"}, {"op": "get_status"},
                   {"op": "advance_time", "seconds": 10}, {"op": "get_status"}, {"op": "logout"}, {"op": "get_status"}]},
        {"name": "qrcode-variants", "responses": [
            {"json": {"data": {"qr_code": "Q2"}}}, {"text": ""}, {"text": "", "status": 500},
            {"json": {"errcode": 1, "errmsg": "bad"}}, {"json": {"result": {"qrcode_url": "//img.example/qr.png", "ticket": "T"}}}],
         "steps": [{"op": "get_qrcode"}, {"op": "get_qrcode_status", "qrcode": "Q2"}, {"op": "get_qrcode"}, {"op": "get_qrcode"}]},
        {"name": "qrcode-auto-generate", "responses": [{"json": {"ret": 0, "qrcode": "QR9", "qrcode_img_content": "A" * 130}}, {"json": {"ret": 0, "state": "SCANED"}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "get_status", "refresh_remote": True, "auto_generate_qrcode": True}]},
        {"name": "poll-updates", "responses": [
            {"json": {"ret": 0, "msgs": [
                {"from_user_id": "u1@im.wechat", "message_id": 101, "context_token": "ctx1", "item_list": [{"type": 1, "text_item": {"text": "你好"}}]},
                {"message": {"from": {"user_id": "u2", "nickname": "小二"}, "msg_id": "m2", "msgtype": "text", "text": {"content": "  文本  "}, "chat_id": "c2"}},
                {"from_user_id": "u3", "item_list": [{"type": 2, "image_item": {"media": {"full_url": "https://cdn.example/i", "aes_key": "QUJD", "encrypt_type": 1}, "mid_size": 10}},
                                                      {"type": 3, "voice_item": {"content": "语音", "media": {"download_url": "https://cdn.example/v"}}},
                                                      {"type": 4, "file_item": {"file_name": "a.pdf", "url": "https://cdn.example/f", "file_size": 12}},
                                                      {"type": 5, "video_item": {"cdn_url": "https://cdn.example/m"}}]},
                {"payload": {"sender": {"id": "u4"}, "msgtype": "mixed", "mixed": {"msg_item": [
                    {"msgtype": "text", "text": {"content": "混合"}}, {"msgtype": "image", "image": {"url": "https://cdn.example/x"}},
                    {"msgtype": "file", "file": {"download_url": "https://cdn.example/y", "filename": "y.zip"}}, {"msgtype": "voice", "voice": {"content": " v ", "url": "https://cdn.example/z"}}]}}},
                {"data": {"user": {"wxid": "u5"}, "content": {"text": "嵌套内容"}}},
                {"no_user": True, "content": "丢弃"},
                {"event": {"from_user": {"uid": "u6"}, "msg_type": "image", "image": {"cdnurl": "https://cdn.example/p", "aeskey": "00112233445566778899aabbccddeeff"}}},
                "not-a-dict",
                {"from_user_id": "u7", "msgtype": "file", "file": {"name": "无地址"}, "cmd": "/sites"}],
                "get_updates_buf": "buf-1"}},
            {"json": {"ret": 0, "msgs": [], "sync_buf": ""}},
            {"json": {"ret": -1, "errmsg": "token expired", "msgs": []}},
            {"json": {"messages": []}},
            {"json": {"msgs": [{"from_user_id": "u9", "content": "无显式状态"}]}},
            {"text": "not json"},
            {"json": {"success": "true", "status": "ok"}}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "poll_once"}, {"op": "poll_once"}, {"op": "poll_once"}, {"op": "poll_once"}, {"op": "poll_once"}, {"op": "poll_once"}, {"op": "poll_once"}]},
        {"name": "test-connection", "responses": [{"json": {"ret": 0}}, {"json": {"ret": 1, "errmsg": "ilink_user_id required"}}, {"json": {"ret": 1, "errmsg": "denied"}}, {"text": "x", "status": 500}],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "test_connection"}, {"op": "test_connection"}, {"op": "test_connection"}, {"op": "test_connection"}]},
        {"name": "download-refs", "responses": [
            {"body_b64": base64.b64encode(encrypted_media).decode(), "content_type": "application/octet-stream"},
            {"body_b64": base64.b64encode(b"#!AMR\n voice").decode(), "content_type": "audio/amr; codec=x"},
            {"body_b64": base64.b64encode(b"garbage!").decode()},
            {"body_b64": "", "content_type": "text/plain"}],
         "steps": [{"op": "new", "config": claw_config},
                   {"op": "download_image_to_data_url", "ref": claw_ref("image", {"url": "{mock}/media/1", "aeskey": base64.b64encode(media_key.hex().encode()).decode(), "encrypt_type": 1})},
                   {"op": "download_media_bytes", "ref": claw_ref("voice", {"url": "{mock}/media/2", "name": "voice.amr"})},
                   {"op": "download_media_bytes", "ref": claw_ref("file", {"url": "{mock}/media/3", "aeskey": media_key.hex(), "encrypt_type": "1"})},
                   {"op": "download_media_bytes", "ref": claw_ref("file", {"url": "{mock}/media/4"})},
                   {"op": "download_media_bytes", "ref": claw_ref("file", {"url": "{mock}/never", "encrypt_type": 2, "aeskey": "x"})},
                   {"op": "download_media_bytes", "ref": "wxclaw://image/abc"},
                   {"op": "download_image_to_data_url", "ref": "wxclaw://image/!!!"}]},
        {"name": "remember-targets", "responses": [ok_ret],
         "steps": [{"op": "new", "config": claw_config}, {"op": "set_state", "state": logged_state},
                   {"op": "remember", "user_id": "new@im.wechat", "username": None, "context_token": "ctx-new"},
                   {"op": "send_msg", "title": "上下文", "userid": "new@im.wechat"}, {"op": "known_targets"}]},
    ]

    def claw_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        op = step.pop("op")
        if op == "new":
            context["client"] = WechatClawBot(name="clawbot-test", identity="claw-identity", auto_start_polling=False, **step["config"])
            return None
        if op == "advance_time":
            ClawTime.now += step["seconds"]
            return None
        if op == "get_qrcode":
            return ILinkClient(base_url=mock_base).get_qrcode()
        if op == "get_qrcode_status":
            return ILinkClient(base_url=mock_base).get_qrcode_status(step["qrcode"])
        client: WechatClawBot = context["client"]
        if op == "set_state":
            client._state = copy.deepcopy(step["state"])
            return None
        if op == "get_state":
            return client.get_state()
        if op == "send_msg":
            return client.send_msg(**step)
        if op == "send_text_direct":
            return client._build_client().send_text(step["to_user"], step["text"])
        if op == "send_file":
            path = write_temp_file(step.pop("file"))
            return client.send_file(file_path=path, **step)
        if op == "send_file_missing":
            return client.send_file(file_path=step["path"])
        if op == "send_medias_msg":
            return client.send_medias_msg(medias=[media_stub(c) for c in step["medias"]], userid=step.get("userid"))
        if op == "send_torrents_msg":
            return client.send_torrents_msg(torrents=[torrent_stub(c) for c in step["torrents"]], userid=step.get("userid"), title=step.get("title"), link=step.get("link"))
        if op == "refresh_qrcode":
            return client.refresh_qrcode()
        if op == "get_status":
            return client.get_status(**step)
        if op == "logout":
            return client.logout()
        if op == "test_connection":
            return client.test_connection()
        if op == "poll_once":
            ilink = client._build_client()
            messages, sync_buf, result = ilink.poll_updates(timeout_seconds=client._poll_timeout)
            return {"messages": [m.to_message_payload() for m in messages], "sync_buf": sync_buf, "result": result}
        if op in ("download_image_to_data_url", "download_media_bytes"):
            ref = step["ref"]
            if isinstance(ref, dict):
                ref = ILinkClient._encode_ref_payload(ref["kind"], ref["payload"])
            return getattr(client, op)(ref)
        if op == "remember":
            return client._remember_target(step["user_id"], step["username"], step["context_token"])
        if op == "known_targets":
            return client._build_known_targets()
        raise ValueError(op)

    # =================================================================== ClawBot 解析
    claw_parse_conf = {"WECHATCLAWBOT_ADMINS": "adm", "WECHATCLAWBOT_DEFAULT_TARGET": "owner"}
    claw_parse_steps = [
        {"__channel__": "wechatclawbot", "userid": "u1", "username": "小一", "text": " 你好 ", "message_id": "m1", "chat_id": "c1"},
        {"userid": "u1", "text": "重复", "message_id": "m1"},
        {"userid": "u2", "text": "无消息 ID"},
        {"userid": "u2", "text": "无消息 ID"},
        {"__channel__": "telegram", "userid": "u3", "text": "别的渠道"},
        {"userid": " ", "text": "无用户"},
        {"userid": "u4", "text": ""},
        {"userid": "u5", "text": "/sites", "message_id": 5},
        {"userid": "adm", "text": "/sites", "message_id": 6},
        {"userid": "owner", "text": "CALLBACK: /subscribe", "message_id": 7},
        {"userid": "u6", "text": "CALLBACK:/subscribe", "message_id": 8},
        {"userid": 7, "username": "", "images": ["wxclaw://image/abc", {"url": "https://x/i.png", "filename": "i.png", "content_type": "image/png", "size": "12"}, {"name": "no-ref"}],
         "audio_refs": "wxclaw://voice/v", "files": [{"ref": "wxclaw://file/f", "name": "f.txt", "size": "bad"}, "skip", {"file_url": "https://x/f2"}], "message_id": 9},
        {"userid": "u8", "audio_refs": [" ", None], "message_id": 10},
    ]
    claw_parse_scenarios = [{"name": "parse-sequence", "steps": [{"op": "parse", "config": claw_parse_conf, "body": json.dumps(body, ensure_ascii=False)} for body in claw_parse_steps]},
                            {"name": "parse-invalid", "steps": [{"op": "parse", "config": claw_parse_conf, "body": "{bad"}, {"op": "parse", "config": claw_parse_conf, "body": "[]"},
                                                                {"op": "parse", "config": claw_parse_conf, "body": json.dumps(json.dumps({"userid": "u1", "text": "双重"}))}]},
                            {"name": "parse-no-admins", "steps": [{"op": "parse", "config": {}, "body": json.dumps({"userid": "u1", "text": "/sites"})}]}]

    def claw_parse_dispatch(context: dict[str, Any], step: dict[str, Any]) -> Any:
        conf = NotificationConf(name="clawbot-test", type="wechatclawbot", config=step["config"], enabled=True)
        module = context.get("module")
        if module is None:
            module = make_module(WechatClawBotModule, conf, context, NotificationChannel.WechatClawBot)
            module._recent_message_ids = TTLCache(region="wechatclawbot_message_dedup_export", maxsize=8192, ttl=7 * 24 * 60 * 60)
            context["module"] = module
        module.get_config = lambda source: conf if source == conf.name else None  # type: ignore[method-assign]
        return module.message_parser(source="clawbot-test", body=step["body"], form=None, args=None)

    # ------------------------------------------------------------------ 汇总
    def versions() -> dict[str, str]:
        out = {"python": ".".join(str(x) for x in sys.version_info[:3])}
        for package in ("requests", "urllib3", "pycryptodome", "telegramify-markdown", "pydantic"):
            try:
                out[package] = importlib.metadata.version(package)
            except importlib.metadata.PackageNotFoundError:
                out[package] = "missing"
        return out

    output = {
        "versions": versions(),
        "wechat_crypto": crypto,
        "wechat_client": run_scenarios(wx_scenarios, wx_dispatch),
        "wechat_parse": run_scenarios(wx_parse_scenarios, wx_parse_dispatch),
        "telegram_client": run_scenarios(tg_scenarios, tg_dispatch),
        "telegram_parse": run_scenarios(tg_parse_scenarios, tg_parse_dispatch),
        "wechatclawbot_client": run_scenarios(claw_scenarios, claw_dispatch),
        "wechatclawbot_parse": run_scenarios(claw_parse_scenarios, claw_parse_dispatch),
    }
    output["telegram_markdown"] = [{"input": k, "output": v} for k, v in sorted(markdown_table.items())]
    server.shutdown()
    Path(output_file).write_text(json.dumps(output, ensure_ascii=False), encoding="utf-8")


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="导出消息渠道 HTTP 回放契约")
    parser.add_argument("--python-repo", required=True, type=Path, help="只读 Python 仓路径")
    parser.add_argument("--output-dir", required=True, type=Path, help="输出目录（如 contracts/notify）")
    parser.add_argument("--worker", nargs=2, metavar=("PYTHON_REPO", "OUTPUT"), help=argparse.SUPPRESS)
    if "--worker" in sys.argv:
        index = sys.argv.index("--worker")
        _worker(sys.argv[index + 1], sys.argv[index + 2])
        return 0
    args = parser.parse_args()
    python_repo = args.python_repo.resolve()
    output_dir = args.output_dir.resolve()

    with tempfile.TemporaryDirectory(prefix="mp-notify-export-") as work:
        work_dir = Path(work)
        config_dir = work_dir / "config"
        files_dir = work_dir / "files"
        config_dir.mkdir()
        files_dir.mkdir()
        raw_file = work_dir / "raw.json"
        env = {
            "PATH": "/usr/bin:/bin",
            "CONFIG_DIR": str(config_dir),
            "MP_NOTIFY_TMP": str(files_dir),
            "TZ": "Asia/Shanghai",
            "PYTHONUTF8": "1",
            "HOME": str(work_dir),
        }
        proc = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", str(Path(__file__).resolve()), "--worker", str(python_repo), str(raw_file)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"隔离导出失败 (code={proc.returncode}):\nstdout={proc.stdout}\nstderr={proc.stderr}")
        raw = json.loads(raw_file.read_text(encoding="utf-8"))

    base_meta = {
        "generator": GENERATOR,
        "schema_version": 1,
        "git": _git_provenance(python_repo),
        "versions": raw["versions"],
        "placeholders": {"{mock}": "本地 mock 服务基址", "{boundary}": "multipart 边界", "{tmp}": "导出临时目录",
                         "{user_agent}": "系统 USER_AGENT 设置值（含宿主信息）"},
    }

    def scenario_doc(corpus: str, key: str, extra: dict[str, Any] | None = None) -> dict[str, Any]:
        scenarios = raw[key]
        meta = {**base_meta, "corpus": corpus, "count": len(scenarios),
                "requests": sum(len(s["requests"]) for s in scenarios)}
        document: dict[str, Any] = {"meta": meta, "scenarios": scenarios}
        if extra:
            document.update(extra)
        return document

    crypto = raw["wechat_crypto"]
    crypto_meta = {**base_meta, "corpus": "notify/wechat/crypto",
                   "counts": {k: len(v) for k, v in crypto.items() if isinstance(v, list)}}
    _write(output_dir / "wechat" / "crypto.json", {"meta": crypto_meta, **crypto})
    _write(output_dir / "wechat" / "client.json", scenario_doc("notify/wechat/client", "wechat_client"))
    _write(output_dir / "wechat" / "parse.json", scenario_doc("notify/wechat/parse", "wechat_parse"))
    _write(output_dir / "telegram" / "client.json",
           scenario_doc("notify/telegram/client", "telegram_client", {"markdown": raw["telegram_markdown"]}))
    _write(output_dir / "telegram" / "parse.json", scenario_doc("notify/telegram/parse", "telegram_parse"))
    _write(output_dir / "wechatclawbot" / "client.json", scenario_doc("notify/wechatclawbot/client", "wechatclawbot_client"))
    _write(output_dir / "wechatclawbot" / "parse.json", scenario_doc("notify/wechatclawbot/parse", "wechatclawbot_parse"))
    print(f"已导出 {output_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
