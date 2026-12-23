"""
浏览器工作进程回归测试：登录识别与流程、浏览器调用顺序和 Python 版对拍（``contracts/browser/``），主进程消失时的整树清理。

由 ``cargo test -p mp-sitebridge``（``tests/bridge.rs`` 的 ``helper_unit_tests``）运行，浏览器是替身。登录对拍需要
``lxml``，没有时跳过并注明。
"""

from __future__ import annotations

import copy
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from types import ModuleType
from typing import Any
from unittest import mock

HELPER = Path(__file__).resolve().parent.parent
CONTRACTS = HELPER.parent.parent.parent / "contracts" / "browser"
FIXTURES = HELPER.parent / "tests" / "fixtures" / "browser"
if str(HELPER) not in sys.path:
    sys.path.insert(0, str(HELPER))

import _browser_tree as tree  # noqa: E402
import _sitebridge_rpc as rpc  # noqa: E402
import browser_worker as worker  # noqa: E402
from tests.browser_scenarios import ScenarioContext  # noqa: E402

try:
    from lxml import etree

    import _browser_login as login

    HAVE_LXML = True
except ImportError:
    HAVE_LXML = False

LIMITS = {"operation": 60, "close": 5, "idle": 900}


def contract(name: str) -> dict[str, Any]:
    return json.loads((CONTRACTS / f"{name}.json").read_text(encoding="utf-8"))


class FakeClock:
    """
    只推进读数的时钟。
    """

    def __init__(self, now: float) -> None:
        self.now = now
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    time = monotonic

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


class Recorder:
    """
    主进程一侧的替身：收下日志、阶段与结果，按序给出验证码。
    """

    def __init__(self, captchas: list[Any]) -> None:
        self._captchas = list(captchas)
        self.logs: list[list[str]] = []
        self.result: Any = None
        self.asked: list[list[str]] = []
        self.stages: list[str] = []

    def notify(self, method: str, params: dict[str, Any]) -> None:
        if method == "log":
            self.logs.append([params["level"], params["message"]])
        elif method == "browser.result":
            self.result = params["value"]
        elif method == "browser.phase":
            self.stages.append(params["stage"])

    def call(self, _method: str, params: dict[str, Any], _timeout: Any = None) -> Any:
        self.asked.append([params["url"], params["cookie"], params["ua"]])
        return self._captchas.pop(0)


@unittest.skipUnless(HAVE_LXML, "测试解释器没有 lxml，跳过登录识别对拍")
class LoginContractTest(unittest.TestCase):
    """
    ``contracts/browser/login.json``。
    """

    @classmethod
    def setUpClass(cls) -> None:
        cls.contract = contract("login")
        cls.form = login.SiteLogin

    def test_forms(self) -> None:
        for case in self.contract["forms"]:
            html = etree.HTML(case["html"])
            actual = {
                "html": case["html"],
                "fields": list(self.form._find_login_fields(html)),
                "captcha": list(self.form._find_captcha_source(html)),
                "twostep": self.form._first_xpath(html, "twostep"),
                "submit": self.form._first_xpath(html, "submit"),
                "login_url": self.form._find_login_page_url(html, "https://pt.example.org/"),
            }
            self.assertEqual(case, actual)

    def test_texts(self) -> None:
        for case in self.contract["issues"]:
            self.assertEqual(case["result"], self.form._page_issue(case["html"], case["url"]), case)
        for case in self.contract["errors"]:
            self.assertEqual(case["result"], self.form._error_message(case["html"]), case)
        for case in self.contract["cookies"]:
            self.assertEqual(case["result"], self.form.parse_cookies(case["cookies"]), case)
        for case in self.contract["logged_in"]:
            self.assertEqual(case["result"], login.is_logged_in(case["html"]), case)

    def test_two_step_codes(self) -> None:
        for case in self.contract["totp"]:
            logs: list[list[str]] = []
            result = login.two_step_value(case["code"], lambda *line, sink=logs: sink.append(list(line)),
                                          lambda now=case["now"]: now)
            self.assertEqual(case["result"], result, case)
            self.assertEqual(case["logs"], logs, case)

    def test_flows(self) -> None:
        for case in self.contract["flows"]:
            with self.subTest(case["name"]):
                clock = FakeClock(self.contract["now"])
                context = ScenarioContext(case["page"])
                logs: list[list[str]] = []
                asked: list[list[str]] = []
                answers = list(case["captchas"])

                def captcha(*request: str, asked: Any = asked, answers: Any = answers) -> str:
                    asked.append(list(request))
                    return answers.pop(0) or ""

                with mock.patch.object(login.two_step_value, "__defaults__", (clock.time,)):
                    result = login.SiteLogin(captcha, lambda *line, sink=logs: sink.append(list(line)), clock.sleep).run(
                        context.page, url=case["url"], username=case["username"], password=case["password"],
                        two_step_code=case["code"], timeout=case["timeout"])
                self.assertEqual(case["result"], list(result))
                self.assertEqual(case["captcha_requests"], asked)
                self.assertEqual(case["calls"], context.calls)
                self.assertEqual(case["sleeps"], clock.sleeps)
                self.assertEqual(case["logs"], logs)


@unittest.skipUnless(HAVE_LXML, "测试解释器没有 lxml，跳过登录识别对拍")
class LoginSafetyTest(unittest.TestCase):
    """
    与 Python 版不同的两处：只提交一次，以及不把账号填到别的主机上。
    """

    FORM = '<form><input name="username"><input name="password" type="password"><input type="submit" value="登录"></form>'
    AFTER = '<a href="logout.php">退出</a>'

    def _run(self, page: dict[str, Any], **options: Any) -> tuple[Any, list[Any]]:
        states = {"start": {"url": "https://www.pt.example.org/login.php", "html": self.FORM},
                  "after": {"url": "https://pt.example.org/", "html": self.AFTER, "cookies": [{"name": "uid", "value": "1"}]}}
        context = ScenarioContext({"states": states, **page})
        clock = FakeClock(0)
        result = login.SiteLogin(lambda *_: "", lambda *_: None, clock.sleep).run(
            context.page, url="https://pt.example.org/", username="member", password="synthetic", **options)
        return result, context.calls

    @staticmethod
    def _clicks(calls: list[Any]) -> int:
        return sum(call[0] in ("click", "element.click") or (call[0] == "evaluate" and len(call) > 2) for call in calls)

    def test_submitted_form_is_not_clicked_again(self) -> None:
        late = {"fails": [{"on": "click", "times": 1, "error": "等待跳转超时"}]}
        result, calls = self._run({**late, "sends": [{"on": "click"}], "moves": [{"on": "wait_for_load_state", "match": "networkidle", "to": "after"}]})
        self.assertEqual("uid=1; ", result[0])
        self.assertEqual(1, self._clicks(calls))
        # 请求没有发出去，说明没有点到，换一种方式再点。
        result, calls = self._run({**late, "moves": [{"on": "click", "to": "after"}]})
        self.assertEqual("uid=1; ", result[0])
        self.assertEqual(2, self._clicks(calls))

    def test_other_requests_do_not_count(self) -> None:
        result, calls = self._run({"fails": [{"on": "click", "times": 1, "error": "被遮挡"}], "sends": [{"on": "click", "method": "GET"}],
                                   "moves": [{"on": "click", "to": "after"}]})
        self.assertEqual("uid=1; ", result[0])
        self.assertEqual(2, self._clicks(calls))

    def test_credentials_stay_on_the_site(self) -> None:
        away = {"states": {"start": {"url": "https://other.example/login.php", "html": self.FORM}, "after": {"html": self.AFTER}}}
        result, calls = self._run(away, same_host=True)
        self.assertEqual((None, None, "登录页面不在站点自己的地址上，没有填写账号"), result)
        self.assertEqual([], [call for call in calls if call[0] in ("fill", "click")])
        moves = {"moves": [{"on": "click", "to": "after"}]}
        for page, options in ((moves, {"same_host": True}), ({**away, **moves}, {})):
            result, calls = self._run(page, **options)
            self.assertEqual("", result[2])
            self.assertEqual(2, sum(call[0] == "fill" for call in calls))


class PageContractTest(unittest.TestCase):
    """
    ``contracts/browser/page.json``：整个任务的启动参数、浏览器调用顺序、结果与日志。
    """

    def test_scenarios(self) -> None:
        document = contract("page")
        for case in document["scenarios"]:
            if case["operation"] == "login" and not HAVE_LXML:
                continue
            with self.subTest(case["name"]):
                self._replay(case, document["now"])

    def _replay(self, case: dict[str, Any], now: int) -> None:
        clock = FakeClock(now)
        context = ScenarioContext(case["page"])
        launches: list[dict[str, Any]] = []

        def launch_context(**kwargs: Any) -> Any:
            launches.append(kwargs)
            if case["page"].get("launch_error"):
                raise RuntimeError(case["page"]["launch_error"])
            return context

        module = ModuleType("cloakbrowser")
        module.launch_context = launch_context  # type: ignore[attr-defined]
        recorder = Recorder(case.get("captchas", []))
        params = {**{key: case.get(key) for key in ("operation", "url", "cookies", "ua", "proxy", "timeout", "humanize",
                                                    "human_preset", "username", "password")},
                  "two_step_code": case.get("code"), "headless": False, "limits": LIMITS}
        with mock.patch.dict(sys.modules, {"cloakbrowser": module}), \
                mock.patch.object(worker, "time", clock), \
                mock.patch.object(worker.Job, "_start_display", lambda _self: None):
            outcome = worker.Job(recorder, copy.deepcopy(params), clock.sleep).run()
        self.assertEqual({}, outcome)
        result = recorder.result
        if case["operation"] == "login" and result is not None:
            result = [result["cookie"], result["ua"], result["message"]]
        self.assertEqual(case["result"], result)
        self.assertEqual(case["launches"], launches)
        self.assertEqual(case["captcha_requests"], recorder.asked)
        # 有意差异：Python 版把 Cookie 设成整页请求头，这里只存给目标主机。
        calls = [["add_cookies", worker.site_cookies(call[1]["cookie"], case["url"])] if call[0] == "headers" else call
                 for call in case["calls"]]
        self.assertEqual(calls, context.calls)
        self.assertEqual(case["sleeps"], clock.sleeps)
        self.assertEqual(case["logs"], recorder.logs)
        self.assertEqual("launch", recorder.stages[0])
        self.assertEqual("close", recorder.stages[-1])


class SiteCookiesTest(unittest.TestCase):
    """
    站点 Cookie 只交给目标主机。
    """

    def test_split(self) -> None:
        def pairs(header: Any, url: str = "https://pt.example.org:8443/a/b.php?c=1") -> list[tuple[str, str, str]]:
            return [(item["name"], item["value"], item["url"]) for item in worker.site_cookies(header, url)]

        root = "https://pt.example.org:8443/"
        self.assertEqual([("uid", "1", root), ("pass", "a=b==", root)], pairs(" uid=1; pass=a=b==; "))
        self.assertEqual([("uid", "2", root), ("empty", "", root)], pairs("uid=1; empty=; uid=2; =x; flag"))
        self.assertEqual([("uid", "1", "http://[::1]:80/")], pairs("uid=1", "http://user:pw@[::1]:80/x"))
        for header, url in ((None, root), ("", root), ("uid=1", "about:blank")):
            self.assertEqual([], pairs(header, url))

    def test_refused_cookies_are_skipped(self) -> None:
        context = ScenarioContext({"states": {"start": {}}, "refused_cookies": ["bad"]})
        recorder = Recorder([])
        params = {"operation": "render", "url": "https://pt.example.org/", "limits": LIMITS,
                  "cookies": "uid=1; bad=synthetic-token; pass=2"}
        worker.Job(recorder, params)._set_cookies(context.new_page())
        stored = [call[1][0]["name"] for call in context.calls if call[0] == "add_cookies"]
        self.assertEqual(["uid", "pass"], stored)
        self.assertEqual(1, len(recorder.logs))
        self.assertNotIn("synthetic-token", str(recorder.logs))


class SecretsTest(unittest.TestCase):
    """
    日志与文案脱敏。
    """

    def test_every_form_is_hidden(self) -> None:
        secrets = worker.Secrets()
        secrets.add('pa"ss word')
        secrets.add_cookie("uid=7777; token=abcd; ")
        secrets.add(None)
        secrets.add(" ")
        text = secrets.clean('x pa"ss word y pa\\"ss word z pa%22ss%20word pa%22ss+word uid=7777 abcd')
        self.assertEqual("x *** y *** z *** *** uid=*** ***", text)


@unittest.skipUnless(Path("/proc/self/environ").exists(), "进程树清理依赖 Linux /proc")
class OrphanTest(unittest.TestCase):
    """
    主进程消失（连接断开）时，工作进程自己收掉整棵浏览器进程树再退出。
    """

    def test_tree_is_removed_when_host_disappears(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            ours, theirs = socket.socketpair()
            owner = f"orphan-{os.getpid()}-{time.monotonic_ns()}"
            process = subprocess.Popen(
                [sys.executable, "-I", "-B", str(HELPER / "browser_worker.py"), "--path", str(FIXTURES)],
                stdin=theirs, env={**os.environ, tree.OWNER_ENV: owner}, stderr=subprocess.DEVNULL)
            theirs.close()
            try:
                connection = rpc.Connection(ours, workers=1)
                pids = self._start_job(connection, directory)
                self.assertEqual(3, len(pids))
                self.assertIsNone(process.poll())
                ours.shutdown(socket.SHUT_RDWR)
                self.assertEqual(0, process.wait(timeout=20))
                self.assertEqual(set(), tree.owned_processes(owner, os.getpid()))
                self.assertEqual([], [pid for pid in pids if self._alive(pid)])
            finally:
                ours.close()
                if process.poll() is None:
                    process.kill()
                process.wait()
                tree.kill_tree(owner, os.getpid())

    @staticmethod
    def _alive(pid: int) -> bool:
        try:
            state = Path(f"/proc/{pid}/stat").read_bytes().rpartition(b")")[2].split()[0]
        except OSError:
            return False
        return state not in (b"Z", b"X")

    def _start_job(self, connection: Any, directory: str) -> list[int]:
        import threading

        threading.Thread(target=connection.serve, args=(lambda *_args: None,), daemon=True).start()
        params = {"operation": "render", "url": "https://pt.example.org/", "ua": "goto-hang", "human_preset": directory,
                  "headless": True, "timeout": 30, "humanize": True, "limits": LIMITS}

        def call() -> None:
            try:
                connection.call("run", params, 60)
            except Exception:  # noqa: BLE001
                pass

        threading.Thread(target=call, daemon=True).start()
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            found = [int(path.name[4:]) for path in Path(directory).glob("pid-*")]
            if len(found) == 3:
                return found
            time.sleep(0.02)
        return []


if __name__ == "__main__":
    unittest.main()
