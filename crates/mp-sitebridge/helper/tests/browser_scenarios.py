"""
浏览器场景的替身页面：按 JSON 描述的状态机应答，并记录每次调用。

契约导出脚本（``scripts/export_browser_contract.py``）用它驱动 Python 版真实代码，回归测试用它驱动工作进程脚本，
两边逐条比较调用记录与结果。描述的写法：

- ``states``：``{名称: {"url", "html", "title", "cookies"}}``，``start`` 为初始状态；
- ``moves``：``[{"on": 调用名, "match": 首个参数包含的文本, "to": 状态}]``，依次取第一条匹配；
- ``fails``：``[{"on", "match", "times": 次数（缺省为一直）, "error": 异常文本}]``，先于 ``moves`` 判断；
- ``sends``：``[{"on", "match", "method"}]``，命中的调用发出一次请求（通知 ``on("request")`` 的监听），先于 ``fails`` 判断；
- ``elements``：``[{"match", "visible", "checked", "aria", "fails": 点击失败}]``，``query_selector`` 命中时返回。
"""

from __future__ import annotations

import copy
from typing import Any, Optional


class ScenarioElement:
    """
    页面元素。
    """

    def __init__(self, page: "ScenarioPage", selector: str, spec: dict[str, Any]) -> None:
        self._page, self._selector, self._spec = page, selector, spec

    def is_visible(self) -> bool:
        return bool(self._spec.get("visible", True))

    def is_checked(self) -> bool:
        return bool(self._spec.get("checked", False))

    def get_attribute(self, name: str) -> Optional[str]:
        return self._spec.get("aria") if name == "aria-checked" else None

    def click(self, **kwargs: Any) -> None:
        self._page.act("element.click", self._selector, **kwargs)


class ScenarioRequest:
    """
    页面发出的请求。
    """

    def __init__(self, method: str) -> None:
        self.method = method

    def is_navigation_request(self) -> bool:
        return False


class ScenarioContext:
    """
    浏览器上下文。
    """

    def __init__(self, spec: dict[str, Any]) -> None:
        self.spec = copy.deepcopy(spec)
        self.calls: list[Any] = []
        self.page = ScenarioPage(self)

    def new_page(self) -> "ScenarioPage":
        self.page.act("new_page")
        return self.page

    def add_cookies(self, cookies: list[dict[str, str]]) -> None:
        for cookie in cookies:
            if cookie["name"] in self.spec.get("refused_cookies", []):
                raise RuntimeError(f"Protocol error: Invalid cookie fields {cookie['value']}")
        self.page.act("add_cookies", cookies)

    def cookies(self) -> list[Any]:
        return self.page.state.get("cookies", [])

    def close(self) -> None:
        self.page.act("context.close")


class ScenarioPage:
    """
    页面状态机。
    """

    def __init__(self, context: ScenarioContext) -> None:
        self.context = context
        self._spec = context.spec
        self._name = self._spec.get("start", "start")
        self._listeners: list[Any] = []

    @property
    def state(self) -> dict[str, Any]:
        return self._spec["states"][self._name]

    @property
    def url(self) -> str:
        return str(self.state.get("url", ""))

    def act(self, call: str, *args: Any, **kwargs: Any) -> None:
        """
        记录调用，再按描述失败或切换状态。
        """
        self.context.calls.append([call, *args, *([kwargs] if kwargs else [])])

        def matches(rule: dict[str, Any]) -> bool:
            return rule["on"] == call and rule.get("match", "") in (str(args[0]) if args else "")

        for rule in self._spec.get("sends", []):
            if matches(rule):
                for listener in list(self._listeners):
                    listener(ScenarioRequest(rule.get("method", "POST")))
        for rule in self._spec.get("fails", []):
            if matches(rule) and rule.get("times", 1) > 0:
                if "times" in rule:
                    rule["times"] -= 1
                raise RuntimeError(rule["error"])
        for rule in self._spec.get("moves", []):
            if matches(rule) and rule.get("from", self._name) == self._name:
                self._name = rule["to"]
                return

    def on(self, _event: str, listener: Any) -> None:
        self._listeners.append(listener)

    def remove_listener(self, _event: str, listener: Any) -> None:
        self._listeners.remove(listener)

    def goto(self, url: str, **kwargs: Any) -> None:
        self.act("goto", url, **kwargs)

    def reload(self, **kwargs: Any) -> None:
        self.act("reload", **kwargs)

    def wait_for_load_state(self, state: str, **kwargs: Any) -> None:
        self.act("wait_for_load_state", state, **kwargs)

    def wait_for_selector(self, selector: str, **kwargs: Any) -> None:
        self.act("wait_for_selector", selector, **kwargs)

    def query_selector(self, selector: str) -> Optional[ScenarioElement]:
        self.act("query_selector", selector)
        for spec in self._spec.get("elements", []):
            if spec["match"] in selector:
                return ScenarioElement(self, selector, spec)
        return None

    def fill(self, selector: str, value: str) -> None:
        self.act("fill", selector, value)

    def click(self, selector: str, **kwargs: Any) -> None:
        self.act("click", selector, **kwargs)

    def evaluate(self, expression: str, *args: Any) -> Any:
        self.act("evaluate", " ".join(expression.split()), *args)
        return self._spec.get("script_click", True) if args else self._spec.get("ua", "Contract-Browser/1.0")

    def title(self) -> str:
        self.act("title")
        return str(self.state.get("title", ""))

    def content(self) -> str:
        self.act("content")
        return str(self.state.get("html", ""))

    def close(self) -> None:
        self.act("page.close")
