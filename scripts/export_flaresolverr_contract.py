#!/usr/bin/env python3
"""
从 Python 版导出 FlareSolverr 与验证码识别的请求契约（工单 #70，#118 去掉内置浏览器以后只留这一部分）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_flaresolverr_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/flaresolverr

不启动浏览器、不联网：站点 HTTP、FlareSolverr 与 OCR 换成排队应答的替身，休眠不等待，地址与凭据都是合成的。

- ``network.json``：``scenarios`` 是 ``PlaywrightHelper.get_page_source`` 发给 FlareSolverr 的请求；``engine`` 不为空说明
  Python 没有得到结果、改用了内置浏览器（替身恒回同一页）。``captchas`` 是验证码下载与 OCR 的请求。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_flaresolverr_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access = _load("export_site_access_contract")
transfer = access.transfer

URL = "https://pt.example.org/"
PROXY = {"server": "http://proxy.test:3128"}
AUTH_PROXY = {"server": "http://proxy.test:3128", "username": "pu", "password": "pp"}
FS, OCR = "http://solver.test:8191", "http://ocr.test:9300"


def network_scenarios() -> list[dict[str, Any]]:
    ok = {"status": "ok", "solution": {"url": URL, "status": 200, "response": "<html>solved</html>", "userAgent": "Solver/1",
                                       "cookies": [{"name": "cf_clearance", "value": "z"}, {"name": None, "value": "q"},
                                                   {"value": "r"}, {"name": "n", "value": None}, {"name": "", "value": 1}]}}
    created = access.reply({"status": "ok"})
    failed = access.reply({"status": "error", "message": "boom"})

    def one(name: str, emulation: str = "flaresolverr", replies: Any = (), **extra: Any) -> dict[str, Any]:
        return {"name": f"render_{name}", "operation": "render", "emulation": emulation, "solver": FS + "/", "url": URL, "cookies": "a=1; b=2",
                "ua": "UA/1", "proxy": None, "timeout": 20, "replies": list(replies), **extra}

    solved = access.reply(ok)
    return [one(name, **spec) for name, spec in {  # type: ignore[arg-type]
        "solved": {"replies": [solved]}, "upper_case": {"emulation": "FlareSolverr", "replies": [solved]},
        "proxy": {"proxy": PROXY, "replies": [solved]},
        "auth_proxy": {"proxy": AUTH_PROXY, "replies": [created, solved, created]},
        "user_only_proxy": {"proxy": {**PROXY, "username": "pu"}, "replies": [created, solved, {"fail": True}]},
        "session_refused": {"proxy": AUTH_PROXY, "replies": [failed, created]},
        "session_silent": {"proxy": AUTH_PROXY, "replies": [{"fail": True}, created]},
        "solve_fails_in_session": {"proxy": AUTH_PROXY, "replies": [created, failed, created]},
        "refused": {"replies": [failed]}, "unreachable": {"replies": [{"fail": True}]},
        "http_error": {"replies": [access.reply(ok, 500)]}, "not_json": {"replies": [access.html("<html>")]},
        "empty_object": {"replies": [access.reply({})]}, "no_solution": {"replies": [access.reply({"status": "ok"})]},
        "empty_solution": {"replies": [access.reply({"status": "ok", "solution": {}})]},
        "bare_solution": {"replies": [access.reply({"status": "ok", "solution": {"status": 200}})]},
        "default_timeout": {"timeout": 0, "replies": [solved]},
        "no_cookies": {"cookies": "", "replies": [solved]}, "odd_cookies": {"cookies": "a; b=; =c; d=1=2", "replies": [solved]},
    }.items()]


def captcha_scenarios() -> list[dict[str, Any]]:
    image = {"status": 200, "headers": {"content-type": "image/png"}, "body": "synthetic-image"}
    return [{"name": name, "host": host, "replies": replies} for name, host, replies in (
        ("recognized", OCR, [image, access.reply({"result": "AB12"})]), ("trailing_slash", OCR + "//", [image, access.reply({"result": "AB12"})]),
        ("no_result", OCR, [image, access.reply({"result": None})]), ("missing_result", OCR, [image, access.reply({})]),
        ("image_unreachable", OCR, [{"fail": True}]), ("image_not_found", OCR, [{**image, "status": 404}]),
        ("image_empty", OCR, [{**image, "body": ""}]), ("ocr_unreachable", OCR, [image, {"fail": True}]),
        ("ocr_error", OCR, [image, access.reply({"result": "X"}, 500)]), ("ocr_not_json", OCR, [image, access.html("<html>")]))]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class RecordingHttp(access.FakeHttp):
    """在站点访问契约的替身上补记原始字节正文。"""

    def take(self, client: Any, method: str, url: str, options: dict[str, Any]) -> Any:
        raw = options.get("data")
        if isinstance(raw, bytes):
            options = {**options, "data": None}
        spec = super().take(client, method, url, options)
        if isinstance(raw, bytes):
            self.requests[-1]["body"] = {"bytes": raw.decode()}
        return spec


class Harness:
    """真实的 ``PlaywrightHelper`` 与组合根适配器，换掉时钟、HTTP 与浏览器启动函数。"""

    def __init__(self, python_repo: str) -> None:
        self.settings = access._setup(python_repo)  # noqa: SLF001
        from app.adapters.network import browser  # noqa: PLC0415
        from app.startup.composition import site as composition  # noqa: PLC0415

        access.FakeHttp = RecordingHttp
        self.http = access._install_http()  # noqa: SLF001
        self.composition = composition
        self.runtime = {"BROWSER_EMULATION": "flaresolverr", "CLOAKBROWSER_HUMANIZE": True, "CLOAKBROWSER_HUMAN_PRESET": "default",
                        "FLARESOLVERR_URL": None, "OCR_HOST": OCR}
        browser.get_runtime_setting = self.runtime.get
        sys.modules["app.adapters.external.ocr"].get_runtime_setting = self.runtime.get  # type: ignore[attr-defined]
        browser.uuid = SimpleNamespace(uuid4=lambda: "<session>")
        browser.launch_browser_context = self.launch
        browser.time = SimpleNamespace(time=lambda: 0.0, sleep=lambda _seconds: None)

    def reset(self, replies: Any) -> None:
        self.engine: dict[str, Any] | None = None
        self.http.replies, self.http.requests = list(replies), []

    def launch(self, headless: bool, **options: Any) -> Any:
        """内置浏览器的替身：记下参数，恒回同一页。"""
        engine = {"headless": headless, "humanize": options["humanize"], "human_preset": options["human_preset"],
                  "ua": options["user_agent"], "proxy": options["proxy"], "cookies": None, "timeout": None}
        self.engine = engine
        page = SimpleNamespace(
            set_extra_http_headers=lambda headers: engine.update(cookies=headers["cookie"]),
            goto=lambda _url, timeout, **_: engine.update(timeout=timeout // 1000),
            title=lambda: "种子", content=lambda: "<html>ok</html>", close=lambda: None)
        return SimpleNamespace(new_page=lambda: page, close=lambda: None)


def child_network(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"])
    composition = harness.composition
    results = []
    for spec in network_scenarios():
        harness.reset(spec["replies"])
        harness.runtime.update({"BROWSER_EMULATION": spec["emulation"], "FLARESOLVERR_URL": spec["solver"]})
        result = composition._SiteBrowserAdapter().render(  # noqa: SLF001
            url=spec["url"], cookies=spec["cookies"], ua=spec["ua"], proxies=spec["proxy"], timeout=spec["timeout"])
        results.append({**spec, "result": result, "engine": harness.engine, "requests": harness.http.requests})
    captchas = []
    for spec in captcha_scenarios():
        harness.reset(spec["replies"])
        harness.runtime["OCR_HOST"] = spec["host"]

        def recognize() -> str:
            content = composition._CaptchaHttpAdapter().fetch(url=URL + "image.php", cookie="a=1; ", ua="UA/1")  # noqa: SLF001
            return composition._CaptchaOcrAdapter().recognize(content) if content else ""  # noqa: SLF001

        try:
            result, failed = recognize(), False
        except ValueError:
            result, failed = None, True
        captchas.append({**spec, "result": result, "failed": failed, "requests": harness.http.requests})
    return {"scenarios": results, "captchas": captchas}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=["network"])
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        result = child_network({"python_repo": python_repo})
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0
    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    data = transfer._run_child("network", python_repo)  # noqa: SLF001
    items = sum(len(part) for part in data.values())
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
    (output / "network.json").write_text(
        json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"network：{items} 项")
    return 0


if __name__ == "__main__":
    sys.exit(main())
