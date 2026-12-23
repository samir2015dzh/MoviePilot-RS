"""
替身 ``cloakbrowser``：接口与 ``cloakbrowser==0.6.5`` 在 MoviePilot 里的用法一致，不启动真浏览器。

``launch_context`` 拉起一棵会一直存活的假进程树：主进程自成会话（同 Playwright 启动 Chromium），后代的环境被清空
（同 Chromium 渲染进程改写环境区），用来检验进程树清理。测试用两个不解释含义的参数传递场景：

- ``human_preset``：记录目录，每个假进程写 ``pid-<pid>``，操作记录写 ``calls.jsonl``；
- ``user_agent``：行为，见各处 ``mode`` 判断；``None`` 为正常页面。
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

TREE = """
import os, subprocess, sys, time
code, directory, depth = sys.argv[1], sys.argv[2], int(sys.argv[3])
open(f"{directory}/pid-{os.getpid()}", "w").close()
if depth:
    subprocess.Popen([sys.executable, "-I", "-c", code, code, directory, str(depth - 1)], env={})
time.sleep(600)
"""
LOGIN = (
    '<html><body><form><input name="username"><input name="password" type="password">{extra}'
    '<input type="submit" value="登录"></form></body></html>'
)
CAPTCHA = '<input name="imagestring"><img alt="captcha" src="/image.php?h=1">'
HOME = '<html><head><title>首页</title></head><body><a href="/logout.php">退出</a></body></html>'


class Element:
    def is_visible(self) -> bool:
        return True


class Page:
    def __init__(self, context: "Context") -> None:
        self.context = context
        self.mode = context.mode
        self.url = "about:blank"
        self.titles = ["Just a moment...", "请稍候…", "首页"] if self.mode == "challenge" else ["首页"]
        self.submitted = False

    def _record(self, *call: Any) -> None:
        self.context.record("page", *call)

    def on(self, _event: str, _listener: Any) -> None:
        return None

    def remove_listener(self, _event: str, _listener: Any) -> None:
        return None

    def goto(self, url: str, **kwargs: Any) -> None:
        self._record("goto", url, kwargs)
        self.url = "https://other.example/login.php" if self.mode == "login-away" else url
        if self.mode == "goto-hang":
            time.sleep(600)
        if self.mode == "goto-fail":
            raise RuntimeError(f"net::ERR_CONNECTION_REFUSED {self.context.secret}")
        if self.mode == "crash":
            os.kill(os.getpid(), signal.SIGKILL)

    def wait_for_load_state(self, state: str, **_kwargs: Any) -> None:
        if state == "networkidle" and not self.submitted:
            raise TimeoutError("networkidle")

    def wait_for_selector(self, _selector: str, **_kwargs: Any) -> None:
        return None

    def title(self) -> str:
        return self.titles.pop(0) if len(self.titles) > 1 else self.titles[0]

    def content(self) -> str:
        if self.mode in ("login", "login-away", "login-captcha", "login-leak", "login-hang") and not self.submitted:
            return LOGIN.format(extra=CAPTCHA if self.mode == "login-captcha" else "")
        return HOME

    def query_selector(self, selector: str) -> Any:
        return Element() if "imagestring" in selector else None

    def fill(self, selector: str, value: str) -> None:
        self._record("fill", selector, value)
        if self.mode == "login-hang":
            time.sleep(600)
        if self.mode == "login-leak" and "password" in selector:
            sys.stderr.write(f"driver: fill {value}\n")
            raise RuntimeError(f'Page.fill: Timeout 30000ms exceeded.\nCall log:\n  - fill("{value}")')

    def click(self, selector: str, **_kwargs: Any) -> None:
        self._record("click", selector)
        self.submitted = True

    def evaluate(self, _expression: str, *_args: Any) -> str:
        return "Fake-Browser/1.0"

    def close(self) -> None:
        self._record("close")


class Context:
    def __init__(self, mode: str, directory: Path, secret: str) -> None:
        self.mode = mode
        self.directory = directory
        self.secret = secret

    def record(self, *call: Any) -> None:
        with open(self.directory / "calls.jsonl", "a", encoding="utf-8") as stream:
            stream.write(json.dumps(call, ensure_ascii=False) + "\n")

    def new_page(self) -> Page:
        return Page(self)

    def add_cookies(self, cookies: list[dict[str, str]]) -> None:
        self.record("context", "add_cookies", cookies)

    def cookies(self) -> list[dict[str, str]]:
        return [{"name": "uid", "value": "1001"}, {"name": "pass", "value": "session-token"}]

    def close(self) -> None:
        self.record("context", "close")
        if self.mode == "close-hang":
            time.sleep(600)
        if self.mode == "close-fail":
            raise RuntimeError("关闭失败")


def launch_context(*, headless: bool, proxy: Any, user_agent: Any, humanize: bool, human_preset: str) -> Context:
    directory = Path(human_preset)
    # 沿用上一层的标准错误会让测试进程等不到管道关闭，假进程不需要输出。
    subprocess.Popen([sys.executable, "-I", "-c", TREE, TREE, human_preset, "2"], start_new_session=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while len(list(directory.glob("pid-*"))) < 3:
        time.sleep(0.01)
    mode = str(user_agent or "")
    if mode == "launch-hang":
        time.sleep(600)
    if mode == "launch-fail":
        raise RuntimeError("许可无效")
    context = Context(mode, directory, str((proxy or {}).get("password") or ""))
    context.record("launch", {"headless": headless, "proxy": proxy, "user_agent": user_agent, "humanize": humanize})
    return context
