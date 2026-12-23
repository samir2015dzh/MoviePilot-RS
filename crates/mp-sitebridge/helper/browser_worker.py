"""
浏览器工作进程：执行一次页面渲染或站点登录后退出（由 Rust ``mp-sitebridge`` 的 ``browser`` 模块拉起）。

不放进站点资源辅助进程，理由：

- 同步 Playwright 绑定创建它的线程，一次操作可达数分钟，会占满辅助进程处理资源包调用的线程；
- 浏览器驱动崩溃或卡死时要整棵强杀，不能连带认证状态所在的辅助进程；
- 平时没有浏览器任务，不必常驻 ``cloakbrowser``、``playwright`` 占用的内存。

连接是标准输入上的 socketpair，协议同 ``_sitebridge_rpc.py``。主进程调用一次 ``run``；工作进程发出：

- 通知 ``browser.phase``：当前阶段 ``stage`` 与时限 ``timeout``（秒），主进程据此计时，超时即强杀整棵进程树；
- 通知 ``browser.result``：操作结果，在关闭浏览器之前发出，关闭失败不影响已取得的结果；
- 请求 ``browser.captcha``：下载并识别验证码图片；
- 通知 ``log``：日志，已去掉凭据。

``cloakbrowser`` 只在执行任务时导入。
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import socket
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Callable, Iterator, Optional
from urllib.parse import quote, quote_plus, urlsplit

HELPER_DIR = Path(__file__).resolve().parent
# -I 模式不把脚本目录放进 sys.path，协议与登录模块要显式加入。
if str(HELPER_DIR) not in sys.path:
    sys.path.insert(0, str(HELPER_DIR))

import _browser_tree as tree  # noqa: E402
import _sitebridge_rpc as rpc  # noqa: E402

#: 挑战页与加载中页面的标题片段。
CHALLENGE_TITLES = ("just a moment", "请稍候", "loading")
_PLAIN = (str, bytes, int, float, bool, list, tuple, dict, type(None))


def site_cookies(header: Any, url: str) -> list[dict[str, str]]:
    """
    把 Cookie 请求头拆成只属于 ``url`` 所在主机的浏览器 Cookie；同名时后者有效，没有名称的条目忽略。
    """
    parts = urlsplit(url)
    if not header or not parts.hostname:
        return []
    pairs = (item.partition("=") for item in str(header).split(";"))
    values = {name.strip(): value.strip() for name, mark, value in pairs if mark and name.strip()}
    host = parts.netloc.rpartition("@")[2]
    return [{"name": name, "value": value, "url": f"{parts.scheme}://{host}/"} for name, value in values.items()]


class BrowserUnavailable(Exception):
    """
    解释器环境缺少浏览器仿真需要的包。
    """


class Secrets:
    """
    日志与返回文案的脱敏：登记过的凭据及其转义形式一律替换。
    """

    def __init__(self) -> None:
        self._values: set[str] = set()

    def add(self, value: Any) -> None:
        """
        登记一个凭据；Cookie 文本同时登记每个值。
        """
        if not isinstance(value, str) or not value.strip():
            return
        text = value.strip()
        for form in (value, text, json.dumps(text)[1:-1], json.dumps(text, ensure_ascii=False)[1:-1],
                     quote(text, safe=""), quote_plus(text)):
            self._values.add(form)

    def add_cookie(self, header: Any) -> None:
        """
        登记 Cookie 请求头及其中每个值。
        """
        self.add(header)
        for item in str(header or "").split(";"):
            self.add(item.partition("=")[2])

    def clean(self, text: Any) -> str:
        """
        替换文本里的凭据。
        """
        result = str(text)
        for value in sorted(self._values, key=len, reverse=True):
            result = result.replace(value, "***")
        return result


class Clock:
    """
    向主进程报告当前阶段与时限；工作进程自己不计时，卡死时也能被外部强杀。
    """

    def __init__(self, notify: Callable[[str, dict[str, Any]], None], limits: dict[str, float]) -> None:
        self._notify = notify
        self._limits = limits
        self._depth = 0
        self.stage = "launch"

    def enter(self, stage: str) -> None:
        """
        进入新阶段：启动与关闭整段计时，其余阶段在两次浏览器操作之间按空闲时限计时。
        """
        self.stage = stage
        self._report("operation" if stage == "launch" else "close" if stage == "close" else "idle")

    def _report(self, limit: str) -> None:
        self._notify("browser.phase", {"stage": self.stage, "timeout": self._limits[limit]})

    @contextmanager
    def operation(self) -> Iterator[None]:
        """
        单次浏览器操作的时限；关闭阶段共用一次宽限，不因嵌套操作延长。
        """
        timed = self.stage != "close" and self._depth == 0
        self._depth += 1
        if timed:
            self._report("operation")
        try:
            yield
        finally:
            self._depth -= 1
            if timed:
                self._report("idle")


class Watched:
    """
    Playwright 对象的计时代理：每次方法调用都有时限，返回的页面、元素与上下文同样受控。
    """

    def __init__(self, target: Any, clock: Clock) -> None:
        self._target = target
        self._clock = clock

    def _wrap(self, value: Any) -> Any:
        return value if isinstance(value, _PLAIN) else Watched(value, self._clock)

    def __getattr__(self, name: str) -> Any:
        value = getattr(self._target, name)
        if not callable(value):
            return self._wrap(value)

        def invoke(*args: Any, **kwargs: Any) -> Any:
            with self._clock.operation():
                return self._wrap(value(*args, **kwargs))

        return invoke


class Job:
    """
    一次浏览器任务。
    """

    def __init__(self, connection: Any, params: dict[str, Any], sleep: Callable[[float], None] = time.sleep) -> None:
        self._connection = connection
        self._params = params
        self._sleep = sleep
        self._secrets = Secrets()
        self._display: Optional[Any] = None
        self._clock = Clock(connection.notify, params["limits"])
        proxy = params.get("proxy") or {}
        for value in (params.get("password"), params.get("two_step_code"), proxy.get("username"),
                      proxy.get("password")):
            self._secrets.add(value)
        self._secrets.add_cookie(params.get("cookies"))

    def log(self, level: str, message: str) -> None:
        """
        写一条已脱敏的日志。
        """
        self._connection.notify("log", {"level": level, "message": self._secrets.clean(message)})

    def run(self) -> dict[str, Any]:
        """
        执行任务。操作失败按 Python 版记日志并返回空结果，只有环境缺包时返回 ``unavailable``。
        """
        operation = self._render if self._params["operation"] == "render" else self._login
        try:
            operation()
        except BrowserUnavailable as error:
            return {"unavailable": self._secrets.clean(error)}
        except Exception as error:  # noqa: BLE001
            self.log("error", f"CloakBrowser初始化失败: {error}")
        finally:
            self._stop_display()
        return {}

    def _launch(self) -> Any:
        self._clock.enter("launch")
        headless = bool(self._params.get("headless"))
        try:
            from cloakbrowser import launch_context
        except ImportError as error:
            raise BrowserUnavailable(f"未安装 cloakbrowser（{error}）") from error
        if not headless:
            self._start_display()
        return Watched(launch_context(
            headless=headless,
            proxy=self._params.get("proxy"),
            user_agent=self._params.get("ua"),
            humanize=self._params.get("humanize"),
            human_preset=self._params.get("human_preset"),
        ), self._clock)

    def _start_display(self) -> None:
        """
        容器内的有界面浏览器需要虚拟显示；由后端分配空闲编号，随本次任务结束。
        """
        if not Path("/.dockerenv").exists():
            return
        try:
            from pyvirtualdisplay import Display
        except ImportError as error:
            raise BrowserUnavailable(f"未安装 pyvirtualdisplay（{error}）") from error
        self._display = Display(visible=False, size=(1024, 768))
        self._display.start()

    def _stop_display(self) -> None:
        if self._display is not None:
            try:
                self._display.stop()
            except Exception as error:  # noqa: BLE001
                self.log("warning", f"停止虚拟显示失败：{error}")

    def _with_page(self, failure: str, body: Callable[[Any], None]) -> None:
        """
        打开页面执行 ``body``；操作异常按 ``failure`` 记日志，页面关闭失败也要尝试关闭整个实例。
        """
        context = None
        page = None
        try:
            context = self._launch()
            self._clock.enter("page")
            page = context.new_page()
            body(page)
        except BrowserUnavailable:
            raise
        except Exception as error:  # noqa: BLE001
            self.log("error", f"{failure}: {error}")
        finally:
            self._clock.enter("close")
            try:
                if page is not None:
                    page.close()
            finally:
                if context is not None:
                    context.close()

    def _finish(self, result: Any) -> None:
        self._connection.notify("browser.result", {"value": result})

    def _set_cookies(self, page: Any) -> None:
        """
        把站点 Cookie 存进浏览器，只发给目标主机。

        Python 版设成整页请求头，页面引用的外部图片、脚本主机也会收到。浏览器不接受的条目跳过，不影响其余条目。
        """
        cookies = site_cookies(self._params.get("cookies"), self._params["url"])
        if not cookies:
            return
        try:
            page.context.add_cookies(cookies)
            return
        except Exception:  # noqa: BLE001
            pass
        skipped = 0
        for cookie in cookies:
            try:
                page.context.add_cookies([cookie])
            except Exception:  # noqa: BLE001
                skipped += 1
        if skipped:
            self.log("warning", f"浏览器不接受 {skipped} 个站点 Cookie，已跳过")

    def _render(self) -> None:
        """
        ``PlaywrightHelper.get_page_source`` 的浏览器部分。
        """
        timeout = self._params["timeout"]

        def read(page: Any) -> None:
            self._set_cookies(page)
            page.goto(self._params["url"], wait_until="load", timeout=timeout * 1000)
            # 部分挑战页会持续轮询，无法进入 networkidle；加载后按标题判断是否仍需等待。
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                try:
                    title = (page.title() or "").strip().lower()
                except Exception:  # noqa: BLE001
                    title = ""
                if title and not any(mark in title for mark in CHALLENGE_TITLES):
                    break
                self._sleep(2)
            # 页面跳转中 content() 可能失败，重试几次。
            source = None
            for _attempt in range(5):
                try:
                    source = page.content()
                    if source:
                        break
                except Exception:  # noqa: BLE001
                    source = None
                    self._sleep(2)
            self._finish(source)

        self._with_page("获取网页源码失败", read)

    def _login(self) -> None:
        """
        ``PlaywrightHelper.action`` 加 ``CookieHelper`` 的登录回调。
        """
        try:
            from _browser_login import SiteLogin
        except ImportError as error:
            raise BrowserUnavailable(f"未安装 lxml（{error}）") from error

        params = self._params
        timeout = params["timeout"]

        def login(page: Any) -> None:
            self._set_cookies(page)
            page.goto(params["url"], wait_until="domcontentloaded", timeout=timeout * 1000)
            try:
                # 登录页的统计与长连接请求可能持续存在，不应阻断已就绪表单的处理。
                page.wait_for_load_state("networkidle", timeout=min(timeout, 15) * 1000)
            except Exception:  # noqa: BLE001
                pass
            self._clock.enter("callback")
            cookie, ua, message = SiteLogin(self._captcha, self.log, self._sleep).run(
                page,
                url=params["url"],
                username=params["username"],
                password=params["password"],
                two_step_code=params.get("two_step_code"),
                timeout=timeout,
                same_host=bool(params.get("same_host")),
                on_secret=self._secrets.add_cookie,
            )
            self._finish({"cookie": cookie, "ua": ua, "message": self._secrets.clean(message)})

        self._with_page("网页操作失败", login)

    def _captcha(self, url: str, cookie: str, ua: str) -> str:
        return str(self._connection.call("browser.captcha", {"url": url, "cookie": cookie, "ua": ua}, 120) or "")


def _take_connection() -> socket.socket:
    """
    取走标准输入上的 socket；标准输出改指标准错误，避免浏览器与第三方库误用。
    """
    sock = socket.socket(fileno=os.dup(0))
    null = os.open(os.devnull, os.O_RDONLY)
    os.dup2(null, 0)
    os.close(null)
    os.dup2(2, 1)
    return sock


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="MoviePilot 浏览器工作进程")
    parser.add_argument("--path", action="append", default=[], help="额外的模块目录（只供测试放替身 cloakbrowser）")
    args = parser.parse_args(argv)
    sys.path[:0] = args.path
    try:
        # 自成会话：浏览器后代不会落进主进程的会话，清理时可以按会话收口。
        os.setsid()
    except OSError:
        pass
    connection = rpc.Connection(_take_connection(), workers=1)
    connection.notify(
        "hello",
        {"pid": os.getpid(), "python": platform.python_version()},
    )

    def handle(method: str, params: dict[str, Any]) -> Any:
        if method != "run":
            raise ValueError(f"未知方法 {method}")
        return Job(connection, params).run()

    # 读循环在主线程：任务线程卡在浏览器调用里时，也能立即发现主进程已经断开。
    connection.serve(handle)
    tree.kill_tree(os.environ.get(tree.OWNER_ENV, ""), os.getpid())
    os._exit(0)


if __name__ == "__main__":
    sys.exit(main())
