#!/usr/bin/env python3
"""
从 Python 版导出浏览器仿真契约（工单 #70）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_browser_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/browser \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

不启动真浏览器、不联网：``launch_context`` 换成按状态机应答的替身页面
（``crates/mp-sitebridge/helper/tests/browser_scenarios.py``，与回归测试共用），站点 HTTP、FlareSolverr 与 OCR
换成排队应答的替身，时钟固定、休眠只记录。页面、地址与凭据都是合成的。

- ``login.json``：登录表单识别、验证码源、页面问题、错误文案、TOTP 与完整登录流程（``CookieHelper``）；
- ``page.json``：``PlaywrightHelper`` 渲染页面与执行登录回调时的启动参数和浏览器调用顺序；
- ``network.json``：FlareSolverr、验证码下载与 OCR 的请求；
- ``api.json``：``GET|POST /site/cookie/{site_id}``。
"""

from __future__ import annotations

import argparse
import copy
import importlib.util
import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_browser_contract.py"
SCRIPTS = Path(__file__).resolve().parent
SCENARIO_MODULE = SCRIPTS.parent / "crates/mp-sitebridge/helper/tests/browser_scenarios.py"


def _load(name: str, path: Path | None = None) -> Any:
    spec = importlib.util.spec_from_file_location(name, path or SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access = _load("export_site_access_contract")
scenarios = _load("browser_scenarios", SCENARIO_MODULE)
site_contract = access.site_contract
transfer = access.transfer
site = access.site
PRINCIPALS = access.PRINCIPALS

NOW = 1_767_225_600
SECRET = "JBSWY3DPEHPK3PXP"
URL = "https://pt.example.org/"
LOGIN_URL = "https://pt.example.org/login.php"
USER, PASSWORD = "member", "synthetic-pass"
PROXY = {"server": "http://proxy.test:3128"}
AUTH_PROXY = {"server": "http://proxy.test:3128", "username": "pu", "password": "pp"}
FS, OCR = "http://solver.test:8191", "http://ocr.test:9300"
COOKIES = [{"name": "uid", "value": "7"}, {"name": "pass", "value": "abc"}]
LOGGED_IN = '<html><body><a href="logout.php">退出</a></body></html>'


def page(body: str) -> str:
    return f"<html><body>{body}</body></html>"


def form(extra: str = "", submit: str = '<input type="submit" value="Login">',
         user: str = '<input type="text" name="username">',
         password: str = '<input type="password" name="password">') -> str:
    return page(f'<form action="takelogin.php">{user}{password}{extra}{submit}</form>')


CAPTCHA = '<input name="imagestring"><img alt="CAPTCHA" src="image.php?x=1">'
HOME = page('<a href="login.php">登录</a>')

FORMS = [
    form(), page(""), page("<p>x</p>"), HOME,
    form(user='<input name="txt_email">', password='<input type="password">'),
    form(user='<input id="form_item_username">', password='<input id="form_item_password" type="password">'),
    form(user='<input placeholder="请输入用户名">'), form(user='<input placeholder="邮箱地址">'),
    form(user='<input type="text" name="MyUserField">'), form(user='<input type="hidden" name="myuser"><input type="email" name="z">'),
    form(user='<input name="z">'), form(user='<input type="text" name="z">'), form(user=""),
    form(password=""), form(password='<input type="PASSWORD" name="pw">'),
    page('<input name="username" type="text"><form><input name="q" type="text"></form>'
         '<form><input name="email"><input type="password" name="pw"><button type="submit">Go</button></form>'),
    page('<form><input name="username"><button type="submit">S</button></form>'
         '<form><input name="username"><input type="password" name="password"></form>'),
    page('<form><input type="password" name="password"></form><form><input name="user_email"><input type="password" id="p2"></form>'),
    page('<input type="text" name="z"><input type="password" name="q">'), page('<input type="email" name="z"><input type="password">'),
    page('<input type="text" name="z">'),
    form(CAPTCHA), form('<input name="captcha"><img alt="captcha" src="/c.png">'), form('<input name="captcha">'),
    form('<img alt="captcha" src="/c.png">'), form('<input id="form_item_captcha"><img src="/api/getCaptcha?1">'),
    form('<input placeholder="驗證碼"><img id="LAY-user-get-vercode" src="v">'), form('<input name="MyVerifyCode"><img class="VerifyImg" src="v2">'),
    form('<input placeholder="请输入验证码"><img title="Captcha" src="https://other.example/c">'),
    form('<input type="hidden" name="captcha_id"><img alt="captcha" src="/c.png">'),
    form('<input name="two_step_code">'), form('<input name="2fa_secret">'), form('<input name="otp">'),
    form(submit='<button type="submit">x</button>'), form(submit='<button lay-filter="login">x</button>'),
    form(submit='<button lay-filter="formLogin">x</button>'), form(submit='<input type="button" value="登录">'),
    form(submit='<input id="submit-btn">'), form(submit='<button type="button"> LogIn now </button>'),
    form(submit='<button type="button">马上 登入</button>'), form(submit='<input type="button" value="LOGIN">'), form(submit=""),
    page('<a href="https://other.example/login">a</a><a href="/account/SignIn?x=1">b</a>'), page('<a href="//pt.example.org/login">a</a>'),
    page('<a href="http://pt.example.org/login">a</a>'), page('<a href="javascript:login()">a</a>'), page('<a href="?do=login">a</a>'),
]
ISSUES = [["", ""], ["<p>ok</p>", URL], ["<div class='CF-Turnstile'></div>", URL], ["<p>x</p>", "https://x.example/cdn-cgi/challenge-platform"],
          ["captcha   verification\ntoken is missing", URL], ["<h1>502 Bad\n Gateway</h1>", URL], ["503 Service Unavailable", URL],
          ["404 Not Found", URL], ["没有找到站点", URL], ["站点不存在", URL], ["域名未绑定", URL], ["Site Not Found cloudflare", URL],
          ["cloudflare", ""], ["cf-chl-widget", None], ["无法连接到站点", URL]]
ERRORS = ["", page(""), page('<table class="main"><tr><td class="text">用户名或密码 错误 <b>!</b> 请重试</td></tr></table>'),
          page('<div role="alert">密码错误</div><div class="Error-Box">密码错误<span>还剩 3 次</span></div>'),
          page('<div class="alert alert-danger">\n a \n b </div>'), page('<p class="message">提示</p>'),
          page(f'<p class="error">{"长" * 600}</p>'), page("<p>无</p>"), "plain text", "<!-- x -->"]
COOKIE_LISTS = [[], [None, "x", 1], [{"name": "a"}], [{"value": "b"}], COOKIES, [{"name": "", "value": ""}],
                [{"name": "n", "value": 5}, {"name": "m", "value": None}, {"name": "z", "value": "a=b; c"}]]
LOGGED = ["", "text", page(""), LOGGED_IN, page('<a data-url="x/logout">x</a>'), page('<a href="mybonus.php">x</a>'),
          page('<a onclick="logout()">x</a>'), page('<a href="usercp.php">x</a>'), page('<a lay-on="logout">x</a>'),
          page('<form action="/logout"></form>'), page('<div class="user-info-side"></div>'), page('<a id="myitem">x</a>'),
          page('<a href="logout.php">x</a><input type="password">'), page('<a href="index.php">x</a>'), "<!-- c -->"]
TOTP = [[None, NOW], ["", NOW], ["123456", NOW], ["short", NOW], ["123456789012345", NOW], [SECRET, NOW], [SECRET, NOW + 29],
        [SECRET, NOW + 30], [SECRET, 59], ["GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", 59], ["GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", 1111111109],
        ["not base32 at all!", NOW], ["jbswy3dpehpk3pxp", NOW], ["JBSWY3DPEHPK3PXPA", NOW]]


def machine(html_text: str, after: Any = LOGGED_IN, url: str = LOGIN_URL, after_url: str = URL, **extra: Any) -> dict[str, Any]:
    """登录页提交后进入 ``after``。"""
    return {"start": "login",
            "states": {"login": {"url": url, "html": html_text, "title": "登录", "cookies": [{"name": "sid", "value": "anon"}]},
                       "after": {"url": after_url, "html": after, "title": "首页", "cookies": COOKIES}},
            "moves": [{"on": "click", "match": "submit", "to": "after"}], **extra}


def flow(name: str, spec: dict[str, Any], **extra: Any) -> dict[str, Any]:
    return {"name": name, "url": URL, "username": USER, "password": PASSWORD, "code": None, "timeout": 30,
            "captchas": [], "page": spec, **extra}


def flows() -> list[dict[str, Any]]:
    home = machine(form())
    home["states"]["home"] = {"url": URL, "html": HOME, "title": "x"}
    home["start"] = "home"
    home["moves"].append({"on": "goto", "match": "login", "to": "login"})
    lazy = copy.deepcopy(home)
    lazy["states"]["home"]["html"] = page("<div id=app></div>")
    lazy["moves"][-1] = {"on": "wait_for_selector", "match": "password", "to": "login"}
    dead = copy.deepcopy(home)
    dead["states"]["login"]["html"] = page("<p>502 Bad Gateway</p>")
    odd = copy.deepcopy(home)
    odd["states"]["login"]["html"] = page("<p>空</p>")
    remember = '<input type="checkbox" name="remember">'
    captcha = form(CAPTCHA)
    nested = machine(form(user='<input name="otp"><input name="username">'), after=form(user='<input name="otp">'),
                     after_url="https://pt.example.org/verify.php")
    nested["states"]["done"] = {"url": URL, "html": LOGGED_IN, "cookies": COOKIES}
    nested["moves"].insert(0, {"on": "click", "match": "submit", "from": "after", "to": "done"})
    verify = copy.deepcopy(nested)
    verify["states"]["login"]["html"] = form()
    late = machine(form(), after=page("<p>跳转中</p>"))
    late["states"]["done"] = {"url": URL, "html": LOGGED_IN, "cookies": COOKIES}
    late["moves"].append({"on": "content", "from": "after", "to": "done"})
    return [
        flow("plain", machine(form())), flow("follow_login_link", home), flow("lazy_form", lazy), flow("login_link_dead", dead),
        flow("login_link_without_form", odd),
        flow("login_link_unreachable", {**copy.deepcopy(home), "fails": [{"on": "goto", "error": "net::ERR_FAILED"}]}, timeout=None),
        flow("no_username", machine(form(user=""))), flow("no_password", machine(page('<input name="username">'))),
        flow("no_submit", machine(form(submit=""))), flow("captcha_without_image", machine(form('<input name="captcha">'))),
        flow("challenge", machine(page('<div class="cf-turnstile"></div>'))), flow("empty_page", machine("")),
        flow("comment_page", machine("<!-- x -->")),
        flow("content_recovers", machine(form(), fails=[{"on": "content", "times": 2, "error": "page is navigating"}])),
        flow("content_never", machine(form(), fails=[{"on": "content", "error": "page is navigating"}])),
        flow("load_state_fails", machine(form(), fails=[{"on": "wait_for_load_state", "match": "domcontentloaded", "error": "slow"}])),
        flow("remember_box", machine(form(remember), elements=[{"match": "remember"}])),
        flow("remember_checked", machine(form(remember), elements=[{"match": "remember", "checked": True}])),
        flow("remember_aria", machine(form(), elements=[{"match": 'role="checkbox"', "aria": "false"}])),
        flow("remember_click_fails", machine(form(remember), elements=[{"match": "remember"}],
                                             fails=[{"on": "element.click", "error": "covered"}])),
        flow("captcha_first_try", machine(captcha, elements=[{"match": "imagestring"}]), captchas=["AB12"]),
        flow("captcha_third_try", machine(captcha, elements=[{"match": "imagestring"}]), captchas=["", None, "CD34"]),
        flow("captcha_exhausted", machine(captcha, elements=[{"match": "imagestring"}]), captchas=["", "", ""]),
        flow("captcha_reload", machine(captcha, elements=[{"match": "imagestring"}], script_click=False,
                                       fails=[{"on": "click", "match": "img", "error": "covered"}]), captchas=["", "EF56"]),
        flow("captcha_hidden", machine(captcha, elements=[{"match": "imagestring", "visible": False}])),
        flow("captcha_element_missing", machine(captcha), captchas=["GH78"]),
        flow("two_step_field", machine(form('<input name="otp">')), code="654321"),
        flow("two_step_secret", machine(form('<input name="two_step_code">')), code=SECRET),
        flow("two_step_unused", machine(form()), code="654321"), flow("two_step_bad_secret", machine(form('<input name="otp">')), code="?" * 20),
        flow("verify_page", nested, code="654321"), flow("verify_without_code", nested),
        flow("verify_fill_fails", {**copy.deepcopy(verify), "fails": [{"on": "fill", "match": "otp", "error": "detached"}]},
             code="654321"), flow("verify_page_only", verify, code=SECRET),
        flow("click_forced", machine(form(), fails=[{"on": "click", "times": 1, "error": "overlay"}])),
        flow("click_element", machine(form(), elements=[{"match": "submit"}], fails=[{"on": "click", "times": 2, "error": "overlay"}],
                                      moves=[{"on": "element.click", "to": "after"}])),
        flow("click_script", machine(form(), fails=[{"on": "click", "times": 2, "error": "overlay"}],
                                     moves=[{"on": "evaluate", "match": "document.evaluate", "to": "after"}])),
        flow("click_never", machine(form(), script_click=False, fails=[{"on": "click", "error": "overlay"}])),
        flow("fill_fails", machine(form(), fails=[{"on": "fill", "match": "password", "error": "detached"}])),
        flow("idle_timeout", machine(form(), fails=[{"on": "wait_for_load_state", "match": "networkidle", "error": "Timeout 30000ms"}])),
        flow("rejected", machine(form(), after=form('<div class="error">用户名或密码错误</div>'))),
        flow("rejected_silently", machine(form(), after=form())), flow("challenged_after", machine(form(), after=page("cloudflare"))),
        flow("late_redirect", late), flow("result_unreadable", machine(form(), after="")),
        flow("agent_unreadable", machine(form(), fails=[{"on": "evaluate", "error": "closed"}])),
        flow("no_cookies", {**machine(form()), "states": {**machine(form())["states"],
                                                         "after": {"url": URL, "html": LOGGED_IN, "cookies": []}}}),
    ]


def view(title: str = "种子", html_text: str = "<html>ok</html>", **extra: Any) -> dict[str, Any]:
    return {"start": "view", "states": {"view": {"url": URL, "html": html_text, "title": title}}, **extra}


def page_scenarios() -> list[dict[str, Any]]:
    def render(name: str, spec: dict[str, Any], **extra: Any) -> dict[str, Any]:
        return {"name": name, "operation": "render", "url": URL, "cookies": None, "ua": None, "proxy": None, "timeout": 20, "page": spec, **extra}

    def login(name: str, spec: dict[str, Any], **extra: Any) -> dict[str, Any]:
        return {**flow(name, spec), "operation": "login", "proxy": None, **extra}

    solved = view("Just a moment...")
    solved["states"]["done"] = {"url": URL, "html": "<html>done</html>", "title": "首页"}
    solved["moves"] = [{"on": "title", "to": "waiting"}, ]
    solved["states"]["waiting"] = {"url": URL, "html": "x", "title": "请稍候…"}
    solved["moves"] = [{"on": "title", "from": "view", "to": "waiting"}, {"on": "title", "from": "waiting", "to": "done"}]
    return [
        render("plain", view()), render("cookies_ua_proxy", view(), cookies="uid=1; pass=2", ua="UA/1", proxy=AUTH_PROXY),
        render("empty_cookies", view(), cookies="", ua=""), render("challenge_passes", solved),
        render("challenge_stays", view("Just a moment..."), timeout=5), render("no_title", view(""), timeout=3),
        render("title_fails_once", view(fails=[{"on": "title", "times": 1, "error": "navigating"}])),
        render("content_fails_twice", view(fails=[{"on": "content", "times": 2, "error": "navigating"}])),
        render("content_fails", view(fails=[{"on": "content", "error": "navigating"}])),
        render("content_empty", view(html_text="")), render("goto_fails", view(fails=[{"on": "goto", "error": "net::ERR_FAILED"}])),
        render("page_fails", view(fails=[{"on": "new_page", "error": "closed"}])),
        render("page_close_fails", view(fails=[{"on": "page.close", "error": "stuck"}])),
        render("context_close_fails", view(fails=[{"on": "context.close", "error": "stuck"}])),
        render("launch_fails", view(launch_error="no display")), render("not_humanized", view(), humanize=False, human_preset="careful"),
        login("login", machine(form())), login("login_proxy", machine(form()), proxy=PROXY, timeout=5),
        login("login_never_idle", machine(form(), fails=[{"on": "wait_for_load_state", "match": "networkidle", "times": 1, "error": "busy"}])),
        login("login_goto_fails", machine(form(), fails=[{"on": "goto", "error": "net::ERR_FAILED"}])),
        login("login_rejected", machine(form(), after=form('<div class="error">密码错误</div>'))),
        login("login_close_fails", machine(form(), fails=[{"on": "context.close", "error": "stuck"}])),
        login("login_captcha", machine(form(CAPTCHA), elements=[{"match": "imagestring"}]), captchas=["AB12"]),
    ]


def network_scenarios() -> list[dict[str, Any]]:
    ok = {"status": "ok", "solution": {"url": URL, "status": 200, "response": "<html>solved</html>", "userAgent": "Solver/1",
                                       "cookies": [{"name": "cf_clearance", "value": "z"}, {"name": None, "value": "q"},
                                                   {"value": "r"}, {"name": "n", "value": None}, {"name": "", "value": 1}]}}
    created = access.reply({"status": "ok"})
    failed = access.reply({"status": "error", "message": "boom"})

    def one(name: str, operation: str = "render", emulation: str = "flaresolverr", replies: Any = (), **extra: Any) -> dict[str, Any]:
        return {"name": name, "operation": operation, "emulation": emulation, "solver": FS + "/", "url": URL, "cookies": "a=1; b=2",
                "ua": "UA/1", "proxy": None, "timeout": 20, "replies": list(replies), **extra}

    solved = access.reply(ok)
    result = []
    for operation in ("render", "login"):
        result += [one(f"{operation}_{name}", operation, **spec) for name, spec in {  # type: ignore[arg-type]
            "browser": {"emulation": "cloakbrowser"}, "other_emulation": {"emulation": "Playwright", "proxy": AUTH_PROXY},
            "solved": {"replies": [solved]}, "upper_case": {"emulation": "FlareSolverr", "replies": [solved]},
            "no_solver": {"solver": None}, "empty_solver": {"solver": ""}, "proxy": {"proxy": PROXY, "replies": [solved]},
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
        }.items()]
    result += [one("render_no_cookies", cookies="", replies=[solved]), one("render_odd_cookies", cookies="a; b=; =c; d=1=2", replies=[solved])]
    return result


def captcha_scenarios() -> list[dict[str, Any]]:
    image = {"status": 200, "headers": {"content-type": "image/png"}, "body": "synthetic-image"}
    return [{"name": name, "host": host, "replies": replies} for name, host, replies in (
        ("recognized", OCR, [image, access.reply({"result": "AB12"})]), ("trailing_slash", OCR + "//", [image, access.reply({"result": "AB12"})]),
        ("no_result", OCR, [image, access.reply({"result": None})]), ("missing_result", OCR, [image, access.reply({})]),
        ("image_unreachable", OCR, [{"fail": True}]), ("image_not_found", OCR, [{**image, "status": 404}]),
        ("image_empty", OCR, [{**image, "body": ""}]), ("ocr_unreachable", OCR, [image, {"fail": True}]),
        ("ocr_error", OCR, [image, access.reply({"result": "X"}, 500)]), ("ocr_not_json", OCR, [image, access.html("<html>")]))]


def api_scenarios() -> list[dict[str, Any]]:
    seed = [*site_contract._rows_sql("site", [  # noqa: SLF001
        site(1, "示例站", "pt.example.org", URL, cookie="old", ua="old-ua", timeout=20),
        site(2, "代理站", "proxy.example", "https://proxy.example/", proxy=1, timeout=0),
        site(3, "无超时站", "slow.example", "https://slow.example/", timeout=None),
        site(4, "无地址站", "empty.example", "", cookie="keep"), site(5, "无域名站", None, "https://nodomain.example/")])]
    good = {"result": ["uid=7; ", "Browser/1", ""]}

    def req(path: str, user: str = "manager", method: str = "GET", query: Any = None, body: Any = None, reply: Any = None) -> dict[str, Any]:
        if method == "GET" and query is None:
            query = {"username": USER, "password": PASSWORD}
        if method == "POST" and body is None:
            body = {"username": USER, "password": PASSWORD}
        return {"method": method, "path": path, "user": user, "query": query, "body": body, "reply": reply or good}

    both = [req(f"/site/cookie/{path}", method=method, **extra) for method in ("GET", "POST") for path, extra in (
        ("1", {}), ("1", {"user": "admin"}), ("1", {"user": "viewer"}), ("2", {}), ("3", {}), ("4", {}), ("5", {}), ("99", {}), ("x", {}),
        ("1", {"reply": {"result": [None, None, "登录失败：密码错误"]}}), ("1", {"reply": {"result": ["", "UA", "说明"]}}),
        ("1", {"reply": {"result": None}}), ("1", {"reply": {"result": ["c=1; ", "", ""]}}), ("1", {"reply": {"result": ["c=1; ", None, "附言"]}}),
        ("1", {"reply": {**good, "delete": 1}}))]
    gets = [req("/site/cookie/1", query=q) for q in (
        {}, {"username": USER}, {"password": PASSWORD}, {"username": "", "password": PASSWORD}, {"username": USER, "password": ""},
        {"username": USER, "password": PASSWORD, "code": "123456"}, {"username": USER, "password": PASSWORD, "code": ""})]
    posts = [req("/site/cookie/1", method="POST", body=b) for b in (
        {}, [], {"username": USER}, {"username": None, "password": 1}, {"username": "", "password": PASSWORD},
        {"username": USER, "password": ""}, {"username": USER, "password": PASSWORD, "code": "123456"},
        {"username": USER, "password": PASSWORD, "code": None}, {"username": USER, "password": PASSWORD, "code": 1},
        {"username": USER, "password": PASSWORD, "extra": 1})]
    return [{"name": "cookie", "seed": seed, "requests": [*both, *gets, *posts]}]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class Clock:
    """固定时钟：休眠只推进读数并记录。"""

    def __init__(self) -> None:
        self.now, self.sleeps = float(NOW), []  # type: ignore[var-annotated]

    def time(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


class Logs:
    """记录日志级别与文本。"""

    def __init__(self) -> None:
        self.lines: list[list[str]] = []

    def __getattr__(self, level: str) -> Any:
        return lambda message, *args, **_k: self.lines.append(
            ["warning" if level == "warn" else level, str(message) % args if args else str(message)])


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
    """真实 ``CookieHelper``、``PlaywrightHelper`` 与组合根适配器，换掉时钟、日志、HTTP 与浏览器启动函数。"""

    def __init__(self, python_repo: str) -> None:
        self.settings = access._setup(python_repo)  # noqa: SLF001
        from app.adapters.network import browser  # noqa: PLC0415
        from app.application.security import cookie, twofactor  # noqa: PLC0415
        from app.startup.composition import site as composition  # noqa: PLC0415

        access.FakeHttp = RecordingHttp
        self.http = access._install_http()  # noqa: SLF001
        self.browser, self.cookie, self.composition = browser, cookie, composition
        self.runtime = {"BROWSER_EMULATION": "cloakbrowser", "CLOAKBROWSER_HUMANIZE": True, "CLOAKBROWSER_HUMAN_PRESET": "default",
                        "FLARESOLVERR_URL": None, "OCR_HOST": OCR}
        browser.get_runtime_setting = self.runtime.get
        sys.modules["app.adapters.external.ocr"].get_runtime_setting = self.runtime.get  # type: ignore[attr-defined]
        browser.uuid = SimpleNamespace(uuid4=lambda: "<session>")
        browser.launch_browser_context = self.launch
        self.modules = (browser, cookie, twofactor)
        self.helper = cookie.CookieHelper

    def reset(self, spec: dict[str, Any] | None = None, replies: Any = ()) -> None:
        self.clock, self.logs = Clock(), Logs()
        for module in self.modules:
            module.time, module.logger = self.clock, self.logs
        self.context = scenarios.ScenarioContext(spec or view())
        self.launches: list[dict[str, Any]] = []
        self.http.replies, self.http.requests = list(replies), []

    def launch(self, headless: bool = True, **kwargs: Any) -> Any:
        self.launches.append({"headless": headless, **kwargs})
        if self.context.spec.get("launch_error"):
            raise RuntimeError(self.context.spec["launch_error"])
        return self.context

    def login(self, spec: dict[str, Any], browser: Any) -> tuple[Any, list[Any]]:
        answers, asked = list(spec["captchas"]), []

        def fetch(url: str, cookie: str, ua: str) -> bytes:
            asked.append([url, cookie, ua])
            return b"image"

        self.cookie.configure_cookie_ports(browser=browser, http=SimpleNamespace(fetch=fetch),
                                           ocr=SimpleNamespace(recognize=lambda _image: answers.pop(0) or ""))
        result = self.helper().get_site_cookie_ua(url=spec["url"], username=spec["username"], password=spec["password"],
                                                  two_step_code=spec["code"], proxies=spec.get("proxy"), timeout=spec["timeout"])
        return result and list(result), asked

    def seen(self) -> dict[str, Any]:
        return {"calls": self.context.calls, "sleeps": self.clock.sleeps, "logs": self.logs.lines}


def child_login(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"])
    from lxml import etree  # noqa: PLC0415

    from app.application.security.twofactor import TwoFactorAuth  # noqa: PLC0415
    from app.domain.site import SiteUtils  # noqa: PLC0415

    helper = harness.helper
    harness.reset()

    def parsed(text: str) -> dict[str, Any]:
        tree = etree.HTML(text)
        return {"html": text, "fields": list(helper._find_login_fields(tree)), "captcha": list(helper._find_captcha_source(tree)),  # noqa: SLF001
                "twostep": helper._first_xpath(tree, "twostep"), "submit": helper._first_xpath(tree, "submit"),  # noqa: SLF001
                "login_url": helper._find_login_page_url(tree, URL)}  # noqa: SLF001

    def totp(code: Any, now: int) -> dict[str, Any]:
        harness.reset()
        harness.clock.now = now
        return {"code": code, "now": now, "result": TwoFactorAuth(code).get_code() or "", "logs": harness.logs.lines}

    results = []
    for spec in flows():
        harness.reset(spec["page"])
        port = SimpleNamespace(action=lambda **kwargs: kwargs["callback"](harness.context.page))
        result, asked = harness.login(spec, port)
        results.append({**spec, "result": result, "captcha_requests": asked, **harness.seen()})
    return {
        "forms": [parsed(text) for text in FORMS],
        "issues": [{"html": h, "url": u, "result": helper._page_issue(h, u)} for h, u in ISSUES],  # noqa: SLF001
        "errors": [{"html": h, "result": helper._error_message(h)} for h in ERRORS],  # noqa: SLF001
        "cookies": [{"cookies": c, "result": helper.parse_cookies(c)} for c in COOKIE_LISTS],
        "logged_in": [{"html": h, "result": SiteUtils.is_logged_in(h)} for h in LOGGED],
        "totp": [totp(code, now) for code, now in TOTP], "flows": results, "now": NOW,
    }


def child_page(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"])
    results = []
    for spec in page_scenarios():
        harness.reset(spec["page"])
        spec = {"humanize": True, "human_preset": "default", **spec}  # noqa: PLW2901
        harness.runtime.update({"CLOAKBROWSER_HUMANIZE": spec["humanize"], "CLOAKBROWSER_HUMAN_PRESET": spec["human_preset"]})
        asked: list[Any] = []
        if spec["operation"] == "render":
            result = harness.composition._SiteBrowserAdapter().render(  # noqa: SLF001
                url=spec["url"], cookies=spec["cookies"], ua=spec["ua"], proxies=spec["proxy"], timeout=spec["timeout"])
        else:
            result, asked = harness.login(spec, harness.composition._CookieBrowserAdapter())  # noqa: SLF001
        results.append({**spec, "result": result, "captcha_requests": asked, "launches": harness.launches, **harness.seen()})
    return {"scenarios": results, "now": NOW}


def child_network(payload_: dict[str, Any]) -> dict[str, Any]:
    harness = Harness(payload_["python_repo"])
    results = []
    for spec in network_scenarios():
        harness.reset(view(), spec["replies"])
        harness.runtime.update({"BROWSER_EMULATION": spec["emulation"], "FLARESOLVERR_URL": spec["solver"]})
        if spec["operation"] == "render":
            result = harness.composition._SiteBrowserAdapter().render(  # noqa: SLF001
                url=spec["url"], cookies=spec["cookies"], ua=spec["ua"], proxies=spec["proxy"], timeout=spec["timeout"])
        else:
            result = harness.composition._CookieBrowserAdapter().action(  # noqa: SLF001
                url=spec["url"], callback=lambda _page: ("c=1; ", "UA", ""), proxies=spec["proxy"], timeout=spec["timeout"])
        engine = None
        if harness.launches:
            launch, calls = harness.launches[0], harness.context.calls
            engine = {"headless": launch["headless"], "humanize": launch["humanize"], "human_preset": launch["human_preset"],
                      "ua": launch["user_agent"], "proxy": launch["proxy"],
                      "cookies": next((c[1]["cookie"] for c in calls if c[0] == "headers"), None),
                      "timeout": next(c[2]["timeout"] // 1000 for c in calls if c[0] == "goto")}
        results.append({**spec, "result": result, "engine": engine, "requests": harness.http.requests})
    captchas = []
    for spec in captcha_scenarios():
        harness.reset(view(), spec["replies"])
        harness.runtime["OCR_HOST"] = spec["host"]
        composition = harness.composition

        def recognize() -> str:
            content = composition._CaptchaHttpAdapter().fetch(url=URL + "image.php", cookie="a=1; ", ua="UA/1")  # noqa: SLF001
            return composition._CaptchaOcrAdapter().recognize(content) if content else ""  # noqa: SLF001

        try:
            result, failed = recognize(), False
        except ValueError:
            result, failed = None, True
        captchas.append({**spec, "result": result, "failed": failed, "requests": harness.http.requests})
    return {"scenarios": results, "captchas": captchas, "user_agent": harness.settings.USER_AGENT}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = access.Runtime(payload_)
    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import site as site_deps  # noqa: PLC0415
    from app.api.endpoints import site as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.security import cookie  # noqa: PLC0415
    from app.chain import site as chain_site  # noqa: PLC0415

    state: dict[str, Any] = {}
    endpoint.SiteChain = runtime.site_chain  # type: ignore[assignment]
    chain_site.ensure_site_rss = lambda domain, *_a, **_k: state["rss"].append(domain)
    original = cookie.CookieHelper.get_site_cookie_ua

    def login(self: Any, **kwargs: Any) -> Any:
        state["kwargs"] = kwargs
        return original(self, **kwargs)

    cookie.CookieHelper.get_site_cookie_ua = login  # type: ignore[method-assign]

    def action(*, url: str, callback: Any, proxies: Any, timeout: int) -> Any:  # noqa: ARG001
        kwargs = state["kwargs"]
        state["logins"].append({"url": url, "username": kwargs["username"], "password": kwargs["password"],
                                "code": kwargs["two_step_code"], "proxy": bool(proxies), "timeout": timeout})
        reply = state["reply"]
        if reply.get("delete"):
            with runtime.engine.begin() as conn:
                conn.execute(text(f"DELETE FROM site WHERE id = {int(reply['delete'])}"))
        return reply["result"] and tuple(reply["result"])

    cookie.configure_cookie_ports(browser=SimpleNamespace(action=action), http=SimpleNamespace(), ocr=SimpleNamespace())  # type: ignore[arg-type]

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/site")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[site_deps.get_site_sync_query_service] = lambda: runtime.query_service
    client = TestClient(app, raise_server_exceptions=False)
    results = []
    for scenario in api_scenarios():
        exchanges = []
        for request in scenario["requests"]:
            runtime.reset(scenario)
            state.update(reply=request["reply"], logins=[], rss=[])
            response = client.request(request["method"], "/api/v1" + request["path"], params=request["query"],
                                      json=request["body"] if request["method"] == "POST" else None,
                                      headers={"x-contract-user": request["user"]})
            with runtime.engine.connect() as conn:
                rows = [dict(r) for r in conn.execute(text("SELECT id, cookie, ua FROM site ORDER BY id")).mappings()]
            exchanges.append({"request": request, "response": {"status": response.status_code, "json": response.json()},
                              "logins": state["logins"], "rss": state["rss"], "sites": rows})
        results.append({"name": scenario["name"], "seed": scenario["seed"], "exchanges": exchanges})
    runtime.engine.dispose()
    return {"principals": PRINCIPALS, "scenarios": results}


CHILDREN = {"login": child_login, "page": child_page, "network": child_network, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t70")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def write(mode: str, data: dict[str, Any], items: int) -> None:
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{mode}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        print(f"{mode}：{items} 项")

    for mode in ("login", "page", "network"):
        data = transfer._run_child(mode, python_repo)  # noqa: SLF001
        write(mode, data, sum(len(v) for v in data.values() if isinstance(v, list)))
    data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
        "api", python_repo, {"db_url": url}, env))
    write("api", data, sum(len(s["exchanges"]) for s in data["scenarios"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
