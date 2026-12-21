"""
替身模块回归测试：与 Python 版对拍（``contracts/sitebridge/``）、回调形态、无 ``requests`` 回退、RPC 连接。

由 ``cargo test -p mp-sitebridge``（``tests/bridge.rs`` 的 ``helper_unit_tests``）以
``python -m unittest discover -s helper/tests -t helper`` 运行，只用标准库；对拍 ``RequestUtils`` 需要装有
``requests``，没有时跳过并注明。
"""

from __future__ import annotations

import base64
import importlib
import json
import socket
import sys
import threading
import unittest
from pathlib import Path
from typing import Any

HELPER = Path(__file__).resolve().parent.parent
CONTRACTS = HELPER.parent.parent.parent / "contracts" / "sitebridge"
if str(HELPER) not in sys.path:
    sys.path.insert(0, str(HELPER))

import _sitebridge_rpc as rpc  # noqa: E402

try:
    import requests  # noqa: F401

    HAVE_REQUESTS = True
except ImportError:
    HAVE_REQUESTS = False

TRANSPORT = {"accept-encoding", "connection", "content-length", "host"}


class FakeConnection:
    """
    记录回调并按方法名给出预设结果。
    """

    def __init__(self, replies: dict[str, Any] | None = None) -> None:
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.notes: list[tuple[str, dict[str, Any]]] = []
        self.replies = replies or {}

    def call(self, method: str, params: dict[str, Any], timeout: Any = None) -> Any:
        self.calls.append((method, params))
        reply = self.replies.get(method)
        if isinstance(reply, Exception):
            raise reply
        if callable(reply):
            return reply(params)
        return reply

    def notify(self, method: str, params: dict[str, Any]) -> None:
        self.notes.append((method, params))


def ok_response(params: dict[str, Any]) -> dict[str, Any]:
    return {
        "status": 200,
        "reason": "OK",
        "url": params["url"],
        "headers": [["Content-Type", "application/json; charset=utf-8"], ["Set-Cookie", "sid=abc; Path=/"]],
        "body_b64": base64.b64encode(b'{"ok": true}').decode(),
        "elapsed_ms": 12,
    }


class StringContractTest(unittest.TestCase):
    def test_matches_python(self) -> None:
        from app.domain.string import StringUtils

        cases = json.loads((CONTRACTS / "string.json").read_text(encoding="utf-8"))["cases"]
        self.assertGreater(len(cases), 30)
        for case in cases:
            for name in ("get_url_domain", "get_url_netloc", "get_url_sld", "get_url_host", "get_base_url"):
                expected = case[name]
                with self.subTest(url=case["url"], func=name):
                    if isinstance(expected, dict):
                        with self.assertRaises(Exception) as caught:
                            getattr(StringUtils, name)(case["url"])
                        self.assertEqual(type(caught.exception).__name__, expected["error"])
                    else:
                        value = getattr(StringUtils, name)(case["url"])
                        self.assertEqual(list(value) if isinstance(value, tuple) else value, expected)

    def test_unknown_method_is_logged(self) -> None:
        from app.domain.string import StringUtils

        fake = FakeConnection()
        rpc.install(fake)
        with self.assertRaises(AttributeError):
            StringUtils.str_filesize  # noqa: B018
        self.assertIn("StringUtils.str_filesize", fake.notes[0][1]["message"])


@unittest.skipUnless(HAVE_REQUESTS, "没有 requests，跳过 RequestUtils 对拍（生产辅助进程必装 requests）")
def _local_default_ua(pair: list[str]) -> list[str]:
    """
    未给 UA 时 requests 发 ``python-requests/<版本>``，版本随环境里装的 requests 变化（契约导出时为 Python 仓
    锁定的版本），比较前换成本机 ``requests.utils.default_user_agent()``。
    """
    import requests.utils

    if pair[0].lower() == "user-agent" and pair[1].startswith("python-requests/"):
        return [pair[0], requests.utils.default_user_agent()]
    return pair


class HttpContractTest(unittest.TestCase):
    def setUp(self) -> None:
        self.fake = FakeConnection({"http.request": ok_response})
        rpc.install(self.fake)

    def test_matches_python(self) -> None:
        from app.adapters.network.http import RequestUtils

        contract = json.loads((CONTRACTS / "http.json").read_text(encoding="utf-8"))
        self.assertEqual(len(contract["cases"]), 50)
        for case in contract["cases"]:
            with self.subTest(ctor=case["ctor"], call=case["call"], url=case["kwargs"].get("url")):
                self.fake.calls.clear()
                kwargs = dict(case["kwargs"])
                if isinstance(kwargs.get("timeout"), list):
                    kwargs["timeout"] = tuple(kwargs["timeout"])
                utils = RequestUtils(**contract["ctors"][case["ctor"]])
                result = getattr(utils, case["call"])(**kwargs)
                self.assertEqual(type(result).__name__, case["result_type"])
                (method, sent), = self.fake.calls
                self.assertEqual(method, "http.request")
                expected = case["sent"]
                self.assertEqual(sent["method"], expected["method"])
                self.assertEqual(sent["url"], expected["url"])
                self.assertEqual(sent["body_b64"], expected["body_b64"])
                self.assertEqual(
                    sent["headers"],
                    [_local_default_ua(pair) for pair in expected["headers"] if pair[0].lower() not in TRANSPORT],
                )
                options = expected["send_kwargs"]
                self.assertEqual(sent["verify"], options["verify"])
                self.assertEqual(sent["allow_redirects"], options["allow_redirects"])
                self.assertEqual(sent["proxies"], options["proxies"])
                timeout = options["timeout"]
                self.assertEqual(sent["timeout"], float(sum(timeout) if isinstance(timeout, list) else timeout))

    def test_response_object(self) -> None:
        from app.adapters.network.http import RequestUtils

        response = RequestUtils(ua="x").post_res("https://h.example/p", data={"a": "1"})
        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.json(), {"ok": True})
        self.assertEqual(response.encoding, "utf-8")
        self.assertEqual(response.headers["content-type"], "application/json; charset=utf-8")
        self.assertEqual(response.cookies.get("sid"), "abc")
        self.assertEqual(response.elapsed.total_seconds(), 0.012)
        self.assertTrue(response.ok)

    def test_errors_follow_raise_exception(self) -> None:
        import requests

        from app.adapters.network.http import RequestUtils

        for kind, error_type in (
            ("timeout", requests.exceptions.ReadTimeout),
            ("connect", requests.exceptions.ConnectionError),
            ("invalid_header", requests.exceptions.InvalidHeader),
            ("invalid_url", requests.exceptions.InvalidURL),
            ("other", requests.exceptions.RequestException),
        ):
            with self.subTest(kind=kind):
                self.fake.replies["http.request"] = rpc.RemoteError(kind, "失败")
                self.assertIsNone(RequestUtils().post_res("https://h.example/"))
                with self.assertRaises(error_type):
                    RequestUtils().post_res("https://h.example/", raise_exception=True)
        self.fake.replies["http.request"] = TimeoutError("slow")
        with self.assertRaises(requests.exceptions.ReadTimeout):
            RequestUtils().get_res("https://h.example/", raise_exception=True)
        self.assertIsNone(RequestUtils().get_json("https://h.example/"))


class NoRequestsFallbackTest(unittest.TestCase):
    def test_plain_path(self) -> None:
        saved = {name: sys.modules.get(name) for name in ("requests", "requests.structures", "app.adapters.network.http")}
        sys.modules["requests"] = None  # type: ignore[assignment]
        sys.modules["requests.structures"] = None  # type: ignore[assignment]
        sys.modules.pop("app.adapters.network.http", None)
        try:
            http = importlib.import_module("app.adapters.network.http")
            self.assertIsNone(http.requests)
            fake = FakeConnection({"http.request": ok_response})
            rpc.install(fake)
            response = http.RequestUtils(ua="UA", cookies="a=1").post_res(
                "https://h.example/p?x=1", data={"u": "1"}, params={"y": "2"}
            )
            sent = fake.calls[0][1]
            self.assertEqual(sent["url"], "https://h.example/p?x=1&y=2")
            self.assertEqual(base64.b64decode(sent["body_b64"]), b"u=1")
            self.assertIn(["Cookie", "a=1"], sent["headers"])
            self.assertIn(["User-Agent", "UA"], sent["headers"])
            self.assertEqual(response.json(), {"ok": True})
            fake.replies["http.request"] = rpc.RemoteError("connect", "拒绝")
            with self.assertRaises(http.ConnectionError_):
                http.RequestUtils().get_res("https://h.example/", raise_exception=True)
        finally:
            for name, module in saved.items():
                if module is None:
                    sys.modules.pop(name, None)
                else:
                    sys.modules[name] = module


class SettingsSiteLogTest(unittest.TestCase):
    def test_settings(self) -> None:
        from app.runtime.config import settings

        fake = FakeConnection({"config.get": lambda p: {"found": p["name"] == "AUTH_SITE", "value": "alpha"}})
        rpc.install(fake)
        self.assertEqual(settings.AUTH_SITE, "alpha")
        with self.assertRaises(AttributeError):
            settings.MISSING  # noqa: B018
        self.assertIsNone(getattr(settings, "_runtime_defaults", None))
        self.assertEqual([p["name"] for _, p in fake.calls], ["AUTH_SITE", "MISSING"])
        with self.assertRaises(AttributeError):
            settings.AUTH_SITE = "x"

    def test_site_oper(self) -> None:
        from app.db.models.site import SITE_FIELDS, Site
        from app.db.site_oper import SiteOper

        replies = {
            "list_active": {"sites": [{"id": 1, "domain": "a.test", "limit_seconds": 5}]},
            "get_by_domain": {"site": None},
            "update_cookie": {"value": [True, "ok"], "tuple": True},
            "exists": {"value": False},
        }
        fake = FakeConnection({"site_oper.call": lambda p: replies[p["method"]]})
        rpc.install(fake)
        oper = SiteOper(db=object())
        sites = oper.list_active()
        self.assertIsInstance(sites[0], Site)
        self.assertEqual((sites[0].domain, sites[0].limit_seconds, sites[0].cookie), ("a.test", 5, None))
        self.assertEqual(list(sites[0].to_dict()), list(SITE_FIELDS))
        self.assertIsNone(oper.get_by_domain("b.test"))
        self.assertEqual(oper.update_cookie("a.test", cookies="c=1"), (True, "ok"))
        self.assertIs(oper.exists("a.test"), False)
        self.assertEqual(fake.calls[2][1], {"method": "update_cookie", "args": ["a.test"], "kwargs": {"cookies": "c=1"}})
        fake.replies["site_oper.call"] = rpc.RemoteError("unsupported", "不支持")
        with self.assertRaises(NotImplementedError):
            oper.reset()

    def test_logger(self) -> None:
        from app.runtime.log import logger

        fake = FakeConnection()
        rpc.install(fake)
        logger.info("版本：%s", "1.0")
        logger.warn("w")
        logger.error("e %s %s", "only")
        try:
            raise KeyError("k")
        except KeyError:
            logger.exception("出错")
        levels = [(p["level"], p["message"].splitlines()[0]) for _, p in fake.notes]
        self.assertEqual(
            levels, [("info", "版本：1.0"), ("warning", "w"), ("error", "e %s %s only"), ("error", "出错")]
        )
        self.assertIn("KeyError", fake.notes[-1][1]["message"])


class ConnectionTest(unittest.TestCase):
    def test_nested_calls_and_errors(self) -> None:
        helper_side, host_side = socket.socketpair()
        connection = rpc.Connection(helper_side, workers=2)
        rpc.install(connection)

        def handler(method: str, params: dict[str, Any]) -> Any:
            if method == "ping":
                return {"pong": True}
            if method == "fail":
                raise ValueError("坏了")
            # 处理主进程请求时回调主进程
            return {"echo": params, "config": rpc.call("config.get", {"name": "X"})}

        server = threading.Thread(target=connection.serve, args=(handler, frozenset({"ping"})), daemon=True)
        server.start()
        stream = host_side.makefile("rwb")

        def send(message: dict[str, Any]) -> None:
            stream.write((json.dumps(message) + "\n").encode())
            stream.flush()

        send({"id": "r1", "method": "work", "params": {"a": 1}})
        callback = json.loads(stream.readline())
        self.assertEqual((callback["method"], callback["params"]), ("config.get", {"name": "X"}))
        self.assertTrue(callback["id"].startswith("h"))
        send({"id": callback["id"], "result": {"found": True, "value": 7}})
        self.assertEqual(
            json.loads(stream.readline()),
            {"id": "r1", "result": {"echo": {"a": 1}, "config": {"found": True, "value": 7}}},
        )
        send({"id": "r2", "method": "fail", "params": {}})
        self.assertEqual(
            json.loads(stream.readline()), {"id": "r2", "error": {"type": "ValueError", "message": "坏了"}}
        )
        send({"id": "r3", "method": "ping", "params": {}})
        self.assertEqual(json.loads(stream.readline())["id"], "r3")
        stream.close()
        host_side.close()
        server.join(timeout=5)
        self.assertFalse(server.is_alive())
        helper_side.close()
        with self.assertRaises(rpc.BridgeClosed):
            connection.call("config.get", {"name": "Y"}, timeout=1)

    def test_to_json(self) -> None:
        self.assertEqual(
            rpc.to_json({"t": (1, 2), "s": {"b", "a"}, "b": b"x", 3: None}),
            {"t": [1, 2], "s": ["a", "b"], "b": "x", "3": None},
        )


if __name__ == "__main__":
    unittest.main()
