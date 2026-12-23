#!/usr/bin/env python3
"""
导出站点自动签到与站点自动更新的契约（工单 #105）：原 AutoSignIn 3.0.20、SiteRefresh 1.2，以及所有者现用的 AutoSignIn 2.6.1。

必须用 Python 仓的虚拟环境运行，只读各仓，不访问外网，不碰任何真实站点：

    /path/to/MoviePilot/.venv/bin/python scripts/export_signin_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/jxxghp/MoviePilot-Plugins --old-repo /path/to/thsrite/MoviePilot-Plugins \\
        --output-dir contracts/signin --pg-url postgresql://postgres@127.0.0.1:55432/postgres

插件源码从参数给出的仓库读取，复制到一次性目录里由 Python 主仓真实的插件运行时加载，不写进本仓。站点、插件配置与数据在一次性
PostgreSQL 库里。HTTP 客户端、浏览器仿真、验证码识别、专站连接检测、登录取 Cookie、站点资源与时钟都换成替身，按场景里的 ``web``
应答并记下请求；页面全部是手写的样本。随机数固定取第 ``random`` 个。

输出 ``scenarios.json``：

- ``plugins``：两个插件的登记信息与表单；
- ``scenarios``：3.0.20 与 SiteRefresh 的场景，逐步记录请求、应答、通知、事件、插件数据、配置与访问统计；
- ``old``：同样形式，由真实的 2.6.1 执行。``rollback`` 里的场景以 3.0.20 写下的配置与数据开始，说明退回去会怎样；
- ``pages``：页面样本与各项判断的结果；``failures``：失败原因的归类；``schedules``：周期的解析与随机时刻。

页面里的样式换成占位符。只有合成数据。
"""

from __future__ import annotations

import argparse
import atexit
import copy
import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_signin_contract.py"
SCRIPTS = Path(__file__).resolve().parent
SIGN, REFRESH = "AutoSignIn", "SiteRefresh"
NEW_SOURCES = {SIGN: "plugins.v3/autosignin", REFRESH: "plugins/siterefresh"}
OLD_SOURCES = {SIGN: "plugins.v2/autosignin"}
ORIGIN = {"new": "jxxghp/MoviePilot-Plugins", "old": "thsrite/MoviePilot-Plugins"}
UA = "contract-agent/1.0"

_spec = importlib.util.spec_from_file_location("export_plugin_contract", SCRIPTS / "export_plugin_contract.py")
framework = importlib.util.module_from_spec(_spec)  # type: ignore[arg-type]
sys.modules["export_plugin_contract"] = framework
_spec.loader.exec_module(framework)  # type: ignore[union-attr]
transfer = framework.transfer

# ---------------------------------------------------------------------------
# 页面样本
# ---------------------------------------------------------------------------
NAV = '<div id="info_block"><a href="userdetails.php?id=1">member</a> <a href="logout.php">退出</a></div>'
LOGIN = '<form action="takelogin.php"><input name="username"><input type="password" name="password"></form>'


def page(body: str = "", *, nav: str = NAV) -> str:
    return f"<html><head><title>站点</title></head><body>{nav}{body}</body></html>"


HOME, SIGNED_IN = page("<p>首页</p>"), page("<p>签到成功，连续 3 天</p><b>签到成功</b>")
EXPIRED = page(LOGIN, nav="")
CHALLENGE = "<html><head><title>Just a moment...</title></head><body>cf_chl_opt</body></html>"
SAMPLES = {
    "空": "", "纯文字": "已签到", "登录后首页": HOME, "登录页": EXPIRED, "人机验证": CHALLENGE, "签到成功": SIGNED_IN,
    "按钮": page('<form><input type="submit" value="签到"></form><p>签到成功</p>'), "按钮文字": page("<button>立即签到</button><b>今日已签到</b>"),
    "隐藏的成功": page('<div style="display:none">签到成功</div>'), "隐藏后面的字": page('<p><i style="display : none">x</i>签到成功</p>'), "属性隐藏": page("<p hidden>签到成功</p>"),
    "脚本里的成功": page("<script>var a='签到成功'</script>"), "注释里的成功": page("<!-- 签到成功 --><p><!-- x -->签到成功</p>"), "失败优先": page("<b>签到成功</b><p>签到失败</p>"),
    "尚未签到": page("<b>签到成功</b><span>您今天还未签到！</span>"), "单独的已签到": page("<td>已签到</td>"), "已签到的按钮": page('<input type="button" value="已签到">'),
    "已签到的链接": page('<a href="attendance.php">已签到</a>'), "已签到带奖励": page("<b>今日已签到（连续5天，今日获得20魔力值）</b>"), "获得魔力": page("<p>这是您的第 5 次签到，本次签到获得 10 个魔力值。</p>"),
    "今天已经签过": page("<p>您今天已经签到过了，请勿重复刷新。</p>"), "英文已签": page("<p>You have already attended 3 days, Continuous 2 days, this time you will get 10 bonus.</p>"),
    "英文重复": page("<p>You have already attend, no refresh please.</p>"), "繁体": page("<p>您今天已經簽到過了</p>"), "图例": page("<ul><li>已签到</li><li>未签到</li></ul>"),
    "退出按钮": "<html><body><button>退出登录</button></body></html>", "退出表单": '<html><body><form action="/logout"><button>x</button></form></body></html>',
    "退出事件": """<html><body><a onclick="location='signout'">x</a></body></html>""", "注销字样": "<html><body><p>logout</p></body></html>", "密码框优先": page('<input type="PASSWORD">'),
    "隐藏的密码框": page('<div style="visibility: hidden"><input type="password"></div>'), "拦截页": '<html><head><title>Attention Required! | Cloudflare</title></head><body><div class="cf-error-details">x</div></body></html>',
    "带防护脚本的正常页": page('<script src="/cdn-cgi/challenge-platform/scripts/x.js"></script>'), "中文验证页": "<html><head><title>安全验证</title></head><body>x</body></html>", "残缺": "<p>签到成功<b>", "空标签": "<html></html>",
}
MARKS = [["已签到"], ["签到成功"], [r"\d+点魔力值"], [r'<b style="color:green;">已签到</b>'], ["value=\"签到\""]]
MARKED = {
    "正文": "<p>已签到</p>", "属性": '<a title="已签到">x</a>', "绿字": '<b style="color:green;">已签到</b>', "否定": "<p>已签到</p><p>签到失败</p>", "数字": "<p>获得 #12 25点魔力值</p>",
    "像素": '<p style="width:12px">12px点魔力值</p>', "按钮": '<input type="submit" value="签到">', "脚本": "<script>已签到</script>",
}
FAILURES = [
    "", "签到失败，无法打开网站！；模拟登录失败，无法打开网站！", "签到失败，未识别到登录状态；模拟登录失败，Cookie已失效", "签到失败，未配置站点地址或Cookie", "签到失败，站点被Cloudflare防护，请打开站点浏览器仿真",
    "签到失败，状态码：404！；模拟登录失败，未识别到登录状态", "签到失败，状态码：403！；模拟登录失败，状态码：403！", "签到失败，状态码：502！", "签到失败，状态码：418！；模拟登录失败，状态码：302！", "签到失败，状态码：429！", "签到失败，状态码：401！",
    "签到失败：未获取到验证码", "签到失败，单站签到超时（超过 90 秒）", "签到失败，站点返回空页面", "签到失败，未确认签到结果", "签到失败，请检查站点连通性；登录失败，请检查站点连通性", "签到失败，获取签到参数失败", "签到失败，9点前不签到；模拟登录失败，未识别到登录状态",
    "签到失败，接口返回：某种  奇怪的\n说明。", "csrf-token 错误", "登录失败；签到失败，Unauthorized", "签到失败，缺少站点信息", "签到失败，" + "很长" * 100,
]

# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
ON = {"enabled": True, "notify": True, "rich_notify": True, "cron": "0 9 * * *", "onlyonce": False, "queue_cnt": 1, "sign_sites": ["all"], "login_sites": [],
      "retry_keyword": "错误|失败", "auto_cf": 0, "clean": False}
OLD_ON = {key: value for key, value in ON.items() if key != "rich_notify"}
OFF = {"enabled": False, "notify": True, "siteconf": ""}
RUN, PAGE_STEP = {"kind": "run"}, {"kind": "page"}
COMMAND = {"kind": "event", "event": "PluginAction", "data": {"action": "site_signin", "channel": "Telegram", "user": "10001"}}


def site(number: int, name: str, host: str, **rest: Any) -> dict[str, Any]:
    parts = host.split(".")
    domain = host if host == "u2.dmhy.org" else ".".join(parts[-2:])
    return {"id": number, "name": name, "domain": domain, "url": f"https://{host}/", "cookie": f"uid={number}; pass=contract-secret-{number}", "ua": None, "render": 0, "proxy": 0,
            "timeout": 15, "pri": number, "is_active": True, "public": 0, **rest}


def config(**changed: Any) -> dict[str, Any]:
    return {"kind": "config", "config": {**ON, **changed}}


def clock(now: str) -> dict[str, Any]:
    return {"kind": "clock", "now": now}


def web(**changed: Any) -> dict[str, Any]:
    return {"kind": "web", "web": changed["web"]}


def api(**query: str) -> dict[str, Any]:
    return {"kind": "api", "query": query}


def deleted(site_id: Any) -> dict[str, Any]:
    return {"kind": "event", "event": "SiteDeleted", "data": {"site_id": site_id}}


def scene(name: str, sites: list[Any], pages: dict[str, Any], *steps: dict[str, Any], now: str = "2026-03-05T10:00:00", saved: Any = None, data: Any = None, apis: Any = None,
          installed: Any = None, refresh: Any = None, random: int = 0, captcha: Any = None, logins: Any = None, custom: Any = None) -> dict[str, Any]:
    """``web`` 的键是方法与地址，值是依次给出的应答，最后一个一直沿用：文字是 200 的页面，``None`` 是没有应答。"""
    return {"name": name, "now": now, "installed": installed or [SIGN], "sites": sites, "web": pages, "config": ON if saved is None else saved, "refresh": refresh or OFF, "custom": custom,
            "data": data or {}, "apis": apis or {}, "random": random, "captcha": captcha or [], "logins": logins or [], "steps": list(steps)}


def status(code: int, html: str = "<html></html>") -> dict[str, Any]:
    return {"status": code, "text": html}


def reply(**value: Any) -> str:
    return json.dumps(value, ensure_ascii=False)


ALPHA, BETA, GAMMA = site(1, "甲站", "alpha.example"), site(2, "乙站", "beta.example"), site(3, "丙站", "gamma.example")
A_SIGN, B_SIGN, C_SIGN = (f"GET https://{host}.example/attendance.php" for host in ("alpha", "beta", "gamma"))
A_HOME, B_HOME, C_HOME = (f"GET https://{host}.example/" for host in ("alpha", "beta", "gamma"))
GOOD = {A_SIGN: SIGNED_IN, B_SIGN: HOME, C_SIGN: status(404), C_HOME: EXPIRED}

U2, U2_PAGE = site(5, "U2", "u2.dmhy.org"), "GET https://u2.dmhy.org/showup.php"
U2_FORM = page('<form><input name="year"></form><form action="?action=show"><table><tr><td><input type="hidden" name="req" value="r-1"><input type="hidden" name="hash" value="h-1"><input type="hidden" name="form" value="f-1">'
               '<input type="hidden" name="_csrf" value="c-1"></td>' + "".join(f'<td><input type="submit" name="captcha_{n}" value="答案{n}"></td>' for n in range(4)) + "</tr></table></form>")
U2_DONE = page("<p>視為簽到失敗</p><h3>感谢，今天已签到。</h3>")
U2_POST = "POST https://u2.dmhy.org/showup.php?action=show"
CHD, CHD_GET, CHD_POST = site(6, "彩虹岛", "ptchdbits.co"), "GET https://ptchdbits.co/bakatest.php", "POST https://ptchdbits.co/bakatest.php"
CHD_ASK = page('<form><table><tr><td class="text">[单选] 请问：下面哪个对？</td></tr></table><input type="hidden" name="questionid" value="17"><input type="radio" name="choice[]" value="1">'
               '<input type="radio" name="choice[]" value="2"><input type="radio" name="choice[]" value="4"></form>')
CHD_DONE = page("<p>今天已经签过到了</p>")
TTG, TTG_GET, TTG_POST = site(7, "听听歌", "totheglory.im"), "GET https://totheglory.im", "POST https://totheglory.im/signed.php"
TTG_HOME = page('<script>$.post("signed.php", {signed_timestamp: "1700000000", signed_token: "tok-1"})</script>')
BT, BT_HOME, BT_SIGN = site(8, "学校", "pt.btschool.club"), "GET https://pt.btschool.club", "GET https://pt.btschool.club/index.php?action=addbonus"
CLUB, CLUB_GET = site(9, "猫站", "pterclub.net"), "GET https://pterclub.net/attendance-ajax.php"
SKY, SKY_GET, SKY_NEW, SKY_POST = (site(10, "天空", "hdsky.me"), "GET https://hdsky.me", "POST https://hdsky.me/image_code_ajax.php", "POST https://hdsky.me/showup.php")
SKY_CODES = [reply(success=True, code=f"img-{n}") for n in range(1, 5)]
WRONG = reply(success=False, message="invalid_imagehash")


def special() -> list[dict[str, Any]]:
    """六个专用签到。"""
    def one(name: str, target: dict[str, Any], pages: dict[str, Any], **rest: Any) -> dict[str, Any]:
        home = f"GET {target['url']}"
        return scene(name, [target], {home: page("x", nav=""), **pages}, RUN, **rest)

    lost = {"GET https://pt.btschool.club/": EXPIRED}
    return [
        one("猫站：成功", CLUB, {CLUB_GET: reply(status="1", message="签到成功")}), one("猫站：已签到", CLUB, {CLUB_GET: reply(status="0", message="您今天已经签到过了，请勿重复刷新。")}),
        one("猫站：没有证据的 0", CLUB, {CLUB_GET: reply(status="0", message="系统繁忙")}), one("猫站：不是 JSON", CLUB, {CLUB_GET: page("x")}), one("猫站：没有应答", CLUB, {CLUB_GET: None}),
        one("猫站：失效", CLUB, {CLUB_GET: "login.php", "GET https://pterclub.net/": EXPIRED}),
        one("学校：成功", BT, {BT_HOME: HOME, BT_SIGN: SIGNED_IN}), one("学校：已签到", BT, {BT_HOME: SIGNED_IN}), one("学校：没有确认", BT, {BT_HOME: HOME, BT_SIGN: HOME}),
        one("学校：入口打不开", BT, {BT_HOME: HOME, BT_SIGN: status(500)}), one("学校：失效", BT, {BT_HOME: EXPIRED, **lost}), one("学校：打不开", BT, {BT_HOME: None, "GET https://pt.btschool.club/": None}),
        one("听听歌：成功", TTG, {TTG_GET: TTG_HOME, TTG_POST: "您已连续签到3天，奖励20积分"}), one("听听歌：重复", TTG, {TTG_GET: TTG_HOME, TTG_POST: "亲，您今天已签到过，不要太贪哦"}),
        one("听听歌：已签到", TTG, {TTG_GET: page('<b style="color:green;">已签到</b>')}), one("修正：听听歌没有参数", TTG, {TTG_GET: HOME}), one("听听歌：未知", TTG, {TTG_GET: TTG_HOME, TTG_POST: "x"}),
        one("听听歌：接口失败", TTG, {TTG_GET: TTG_HOME, TTG_POST: status(502)}),
        one("彩虹岛：成功", CHD, {CHD_GET: [CHD_ASK, CHD_DONE], CHD_POST: page("<p>回答正确，获得 25点魔力值</p>")}, random=2), one("彩虹岛：没有确认", CHD, {CHD_GET: CHD_ASK, CHD_POST: page("<p>25点魔力值</p>")}, random=1),
        one("彩虹岛：已签到", CHD, {CHD_GET: CHD_DONE}), one("彩虹岛：重复提交", CHD, {CHD_GET: CHD_ASK, CHD_POST: CHD_DONE}), one("修正：彩虹岛没有题目", CHD, {CHD_GET: HOME}), one("彩虹岛：看不懂", CHD, {CHD_GET: CHD_ASK, CHD_POST: page("x")}),
        one("彩虹岛：接口失败", CHD, {CHD_GET: CHD_ASK, CHD_POST: None}),
        one("U2：成功", U2, {U2_PAGE: [U2_FORM, U2_DONE], U2_POST: page("x")}, random=3), one("U2：第三次才看到", U2, {U2_PAGE: [U2_FORM, U2_FORM, U2_FORM, U2_DONE], U2_POST: page("x")}),
        one("U2：没有确认", U2, {U2_PAGE: U2_FORM, U2_POST: page("x")}), one("U2：已签到", U2, {U2_PAGE: U2_DONE}), one("U2：没有表单", U2, {U2_PAGE: HOME}), one("U2：接口失败", U2, {U2_PAGE: U2_FORM, U2_POST: status(503)}),
        one("U2：失效", U2, {U2_PAGE: EXPIRED, "GET https://u2.dmhy.org/": EXPIRED}),
        one("天空：成功", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: reply(success=True, message=100)}, captcha=["ABC123"]),
        one("天空：换图重试", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: [WRONG, reply(success=True, message=100)]}, captcha=["AB", "ABC123", "DEF456"]),
        one("天空：三次都不对", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: WRONG}, captcha=["ABC123"]), one("天空：识别不出", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES}, captcha=[""]),
        one("天空：已签到", SKY, {SKY_GET: page("<a>[已签到]</a>")}), one("天空：重复提交", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: reply(success=False, message="date_unmatch")}, captcha=["ABC123"]),
        one("天空：别的原因", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: reply(success=False, message="closed")}, captcha=["ABC123"]), one("天空：没有应答", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: None}, captcha=["ABC123"]),
        one("天空：不是 JSON", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: page("x")}, captcha=["ABC123"]), one("天空：服务异常", SKY, {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: status(500, "<p>出错  了</p>")}, captcha=["ABC123"]),
        one("天空：人机验证", SKY, {SKY_GET: CHALLENGE}), one("天空：取不到图", SKY, {SKY_GET: HOME, SKY_NEW: reply(success=False)}), one("天空：失效", SKY, {SKY_GET: page('<a href="login.php">x</a>', nav="")}),
    ]


def scenarios(old: dict[str, Any]) -> list[dict[str, Any]]:
    three = [ALPHA, BETA, GAMMA]
    both = {**ON, "login_sites": ["all"]}
    day = "2026-03-05"
    history = {f"签到-{day}": {"do": [1, 2], "retry": [2], "results": {"1": {"success": True, "message": "签到成功", "logged_in": True}, "2": {"success": False, "message": "签到失败，x", "logged_in": False}}},
               "签到-2026-02-20": {"do": [1], "retry": [], "results": {}}, "签到-2026-02-19": {"do": [1], "retry": []}, "登录-2025-01-01": {"do": [1]}, "2月19日": [{"site": "甲站", "status": "签到成功"}],
               "2月20日": [{"site": "甲站", "status": "签到成功"}], "别的": 1, "签到-坏的": 2}
    api_site = site(4, "接口站", "delta.example", cookie="", apikey="contract-api-key", schema="ContractApi")
    today = {"site": "甲站", "status": "签到成功", "site_id": 1, "type": "签到", "success": True, "logged_in": True}
    mixed = {"3月5日": [{"site": "旧名", "status": "签到成功", "site_id": 1}, {"site": "旧站", "status": "已签到"}, {"site": "旧站二", "status": "模拟登录成功"}, today | {"site": "改名前", "site_id": 2, "status": "登录成功，签到未确认", "success": False}],
             "3月4日": [{"site": "甲站", "status": "签到失败，x"}, {"site": "甲站", "status": "需要重试"}, {"site": "乙站", "status": "仿真签到成功"}, {"site": "丁站", "status": "奇怪的状态"}],
             f"签到-{day}": {"do": [1, 2, 3, 99], "retry": [3], "results": {"1": {"success": True, "message": "登录成功", "logged_in": True}, "2": {"success": False, "message": "今日已签到", "logged_in": False}}},
             "签到-2026-03-04": {"do": [1, 3], "retry": []}, "登录-2026-03-04": {"do": [1, 2, 3], "retry": [3], "results": {"2": {"success": False, "message": "", "logged_in": False}}}, f"登录-{day}": {"do": [2], "retry": [2]},
             "2月20日": [{"site": "甲站", "status": "签到成功", "type": "签到"}], "2月19日": [{"site": "太早", "status": "签到成功"}]}
    listed = {"enabled": True, "sites": [{"id": 1001, "name": "自定义站"}, {"id": 1002, "name": "甲站"}]}
    old_data, old_config = old["data"], old["config"]
    conf = {"enabled": True, "notify": True, "siteconf": "alpha.example|member-a|contract-pw-a|JBSWY3DPEHPK3PXP\nbeta.example|member-b|contract-pw-b"}
    failing = {"installed": [REFRESH], "refresh": conf}

    def event(number: Any) -> dict[str, Any]:
        return {"kind": "event", "event": "PluginAction", "data": {"action": "site_refresh", "site_id": number}}

    return [
        scene("三个站点", three, GOOD, RUN, PAGE_STEP, RUN, PAGE_STEP, clock("2026-03-06T10:00:00"), RUN, PAGE_STEP),
        scene("签到后登录", three, GOOD, RUN, PAGE_STEP, RUN, saved=both), scene("只登录", three, {A_HOME: HOME, B_HOME: status(502), C_HOME: EXPIRED}, RUN, PAGE_STEP, RUN, saved={**ON, "sign_sites": [], "login_sites": ["all"]}),
        scene("两组不同的站点", three, {**GOOD, C_HOME: HOME}, RUN, PAGE_STEP, saved={**ON, "sign_sites": [1], "login_sites": [1, 3]}),
        scene("命令", [ALPHA], GOOD, COMMAND, COMMAND, {"kind": "event", "event": "PluginAction", "data": {"action": "别的"}}, saved=both),
        scene("各种失败", [site(n, f"站{n}", f"s{n}.example") for n in range(1, 9)],
              {"GET https://s1.example/attendance.php": None, "GET https://s1.example/": None, "GET https://s2.example/attendance.php": CHALLENGE, "GET https://s2.example/": CHALLENGE, "GET https://s3.example/attendance.php": status(500), "GET https://s3.example/": status(500),
               "GET https://s4.example/attendance.php": "", "GET https://s4.example/": "", "GET https://s5.example/attendance.php": page("x", nav=""), "GET https://s5.example/": page("x", nav=""), "GET https://s6.example/attendance.php": EXPIRED, "GET https://s6.example/": EXPIRED,
               "GET https://s7.example/attendance.php": EXPIRED, "GET https://s7.example/": HOME, "GET https://s8.example/attendance.php": status(403, CHALLENGE), "GET https://s8.example/": page("<b>签到成功</b>")}, RUN, PAGE_STEP),
        scene("没有凭据", [site(1, "没有Cookie", "a.example", cookie="")], {}, RUN),
        scene("接口登录", [api_site, site(1, "有Cookie", "a.example", schema="ContractApi", apikey="contract-api-key")], {"GET https://a.example/attendance.php": status(404)}, RUN, PAGE_STEP, saved=both, apis={"4": [True, "连接成功"], "1": [True, ""]}),
        scene("接口登录失败", [api_site], {}, RUN, apis={"4": [False, "密钥无效"]}),
        scene("浏览器仿真", [site(1, "仿真站", "a.example", render=1), site(2, "仿真登录", "b.example", render=1), site(3, "仿真验证", "c.example", render=1), {**BT, "render": 1}],
              {"RENDER https://a.example/attendance.php": SIGNED_IN, "RENDER https://b.example/attendance.php": "", "RENDER https://b.example/": HOME, "RENDER https://c.example/attendance.php": CHALLENGE, "RENDER https://c.example/": EXPIRED, BT_HOME.replace("GET", "RENDER"): HOME, BT_SIGN.replace("GET", "RENDER"): SIGNED_IN}, RUN),
        scene("地址与 UA", [site(1, "带签到地址", "a.example", url="https://a.example/attendance.php", ua="own-agent/2", timeout=None), site(2, "带路径", "b.example", url="https://b.example/index.php", timeout=0)],
              {"GET https://a.example/attendance.php": status(404), "GET https://a.example/": HOME, "GET https://b.example/attendance.php": page("x", nav=""), "GET https://b.example/index.php": HOME}, RUN),
        scene("公开站点不签到", [ALPHA, site(2, "公开", "open.example", public=1)], GOOD, RUN),
        scene("接着今天的历史", three, {**GOOD, B_SIGN: SIGNED_IN}, RUN, PAGE_STEP, data=history, saved={**ON, "sign_sites": [1, 2]}), scene("清理本日缓存", [ALPHA, BETA], {**GOOD, B_SIGN: SIGNED_IN}, RUN, RUN, data=history, saved={**both, "clean": True}),
        scene("重试关键词", [ALPHA, BETA, GAMMA], GOOD, RUN, RUN, saved={**ON, "retry_keyword": "未确认|成功$"}), scene("没有重试关键词", [ALPHA, BETA], GOOD, RUN, RUN, saved={**ON, "retry_keyword": ""}),
        scene("不发通知", [ALPHA], GOOD, RUN, COMMAND, saved={**ON, "notify": False}), scene("纯文本通知", [ALPHA, GAMMA], GOOD, RUN, saved={**ON, "rich_notify": False}), scene("没有写样式", [ALPHA], GOOD, RUN, saved=OLD_ON),
        scene("时段内外", [ALPHA], GOOD, RUN, clock("2026-03-05T12:00:00"), RUN, clock("2026-03-05T18:30:00"), RUN, COMMAND, saved={**ON, "cron": "2.5/12-17"}),
        scene("立即运行一次", [ALPHA], GOOD, {**config(onlyonce=True), "once": True}, {**config(onlyonce=True, enabled=False), "once": True}, clock("2026-03-06T08:00:00"), {**config(onlyonce=True, enabled=False), "once": True}),
        scene("数据页", three, {}, PAGE_STEP, config(sign_sites=[2, 3], login_sites=[1]), PAGE_STEP, data=mixed), scene("没有数据", [ALPHA], {}, PAGE_STEP, config(sign_sites=[], login_sites=[]), PAGE_STEP),
        scene("同名站点", [ALPHA, {**BETA, "name": "甲站"}], {A_SIGN: SIGNED_IN, B_SIGN: SIGNED_IN}, RUN, PAGE_STEP), scene("自定义站点", [ALPHA], GOOD, PAGE_STEP, config(sign_sites=[1, 1001]), PAGE_STEP, custom=listed, saved={**ON, "sign_sites": [1001, 1, 77]}),
        scene("过滤已删除的站点", [BETA, {**ALPHA, "pri": 9}], {}, config(sign_sites=[1, 2, 7]), saved={**ON, "sign_sites": [1, 7, 2], "login_sites": [7], "queue_cnt": None}), scene("没有配置", [ALPHA], GOOD, PAGE_STEP, saved={}),
        scene("删除站点", [ALPHA, BETA], {}, deleted(1), deleted(2), saved={**ON, "sign_sites": [1, 2], "login_sites": [1, 2]}), scene("删除全部", [ALPHA, BETA], {}, deleted(None), saved={**ON, "sign_sites": [1], "login_sites": [2]}), scene("全部时删除", [ALPHA], {}, deleted(1)),
        scene("接口", [ALPHA, BETA, GAMMA], GOOD, api(url="https://alpha.example/x"), api(url="beta.example"), api(url="https://gamma.example/"), api(url="https://none.example/"), api(url=""), api(), saved={**ON, "enabled": True}),
        *special(),
        scene("自动更新：登录成功", [ALPHA, BETA], {A_HOME: EXPIRED}, event(1), logins=[True], **failing), scene("自动更新：登录失败", [ALPHA, BETA], {A_HOME: EXPIRED, B_HOME: EXPIRED}, event(1), event(2), logins=[False], **failing),
        scene("自动更新：不通知", [BETA], {B_HOME: EXPIRED}, event(2), logins=[True], installed=[REFRESH], refresh={**conf, "notify": False}), scene("自动更新：没有配置", [ALPHA], {A_HOME: EXPIRED}, event(1), event(None), event(77), installed=[REFRESH], refresh={**conf, "siteconf": ""}),
        scene("自动更新：没有启用", [ALPHA], {A_HOME: EXPIRED}, event(1), installed=[REFRESH], refresh={**conf, "enabled": False}), scene("自动更新：别的动作", [ALPHA], {A_HOME: EXPIRED}, {"kind": "event", "event": "PluginAction", "data": {"action": "site_signin", "site_id": 1}}, **failing),
        # 下面的场景里原插件的结果不对。
        scene("修正：接着 2.6.1 的历史", old["sites"], old["web"], RUN, PAGE_STEP, saved=old_config, data=old_data),
        scene("修正：U2 九点以前", [U2], {U2_PAGE: [U2_FORM, U2_DONE], U2_POST: page("x"), "GET https://u2.dmhy.org/": HOME}, RUN, clock("2026-03-05T09:30:00"), RUN, now="2026-03-05T08:59:00"),
        scene("修正：只剩一组站点", [ALPHA, BETA], {}, deleted(1), saved={**ON, "sign_sites": [1], "login_sites": [2]}), scene("修正：全部站点已删", [ALPHA, BETA], {}, deleted("*"), saved={**ON, "sign_sites": [1], "login_sites": [2]}),
        scene("修正：没有匹配的账号", [GAMMA], {C_HOME: EXPIRED}, event(3), logins=[True], **failing), scene("修正：域名只对上一部分", [ALPHA], {A_HOME: EXPIRED}, event(1), logins=[True], installed=[REFRESH], refresh={**conf, "siteconf": "a|member-x|contract-pw-x"}),
        scene("修正：Cookie 仍然有效", [ALPHA], {A_HOME: HOME}, event(1), logins=[True], **failing), scene("修正：一天登录很多次", [ALPHA], {A_HOME: EXPIRED}, event(1), event(1), event(1), logins=[False], **failing),
        scene("修正：密码里有竖线", [ALPHA], {A_HOME: EXPIRED}, event(1), logins=[True], installed=[REFRESH], refresh={**conf, "siteconf": "alpha.example|member-a|half|other-half"}),
    ]


def old_scenarios() -> list[dict[str, Any]]:
    """2.6.1 自己的场景；第一个留下的配置与数据就是所有者库里的样子。"""
    pages = {A_SIGN: SIGNED_IN, A_HOME: HOME, B_SIGN: HOME, C_SIGN: status(404), C_HOME: page("x", nav=""), CLUB_GET: reply(status="1", message="签到成功"), "GET https://pterclub.net/attendance.php": HOME,
             BT_HOME: HOME, BT_SIGN: HOME, "GET https://pt.btschool.club/": HOME, "GET https://u2.dmhy.org/": HOME, U2_PAGE: U2_FORM, U2_POST: "<script>window.location.href = 'showup.php';</script>"}
    sites = [ALPHA, BETA, GAMMA, BT, U2]
    chosen = [item["id"] for item in sites]
    return [
        scene("所有者的数据", sites, pages, clock("2026-03-04T10:00:00"), RUN, clock("2026-03-05T10:00:00"), RUN, PAGE_STEP, now="2026-03-04T10:00:00", saved={**OLD_ON, "sign_sites": chosen, "login_sites": [1, 3]}),
        scene("没有配置", [ALPHA], GOOD, PAGE_STEP, saved={}),
        scene("通用签到", [ALPHA, BETA, GAMMA], GOOD, RUN, saved={**OLD_ON, "sign_sites": [1, 2, 3]}),
        scene("登录", [ALPHA, BETA, GAMMA], {A_HOME: HOME, B_HOME: page("x", nav=""), C_HOME: status(502)}, RUN, saved={**OLD_ON, "sign_sites": [], "login_sites": [1, 2, 3]}),
        scene("猫站", [CLUB], {"GET https://pterclub.net/attendance.php": HOME}, RUN, saved={**OLD_ON, "sign_sites": [9]}),
        scene("彩虹岛", [CHD], {CHD_GET: CHD_ASK, CHD_POST: page("<p>25点魔力值</p>")}, RUN, saved={**OLD_ON, "sign_sites": [6]}),
        scene("天空：验证码不对", [SKY], {SKY_GET: HOME, SKY_NEW: SKY_CODES, SKY_POST: WRONG}, RUN, saved={**OLD_ON, "sign_sites": [10]}, captcha=["ABC123"]),
        scene("U2 九点以前", [U2], {}, RUN, now="2026-03-05T08:59:00", saved={**OLD_ON, "sign_sites": [5]}),
        scene("接口", [GAMMA], GOOD, api(url="https://gamma.example/"), saved={**OLD_ON, "sign_sites": [3]}),
        scene("删除一组站点", [ALPHA, BETA], {}, deleted(1), saved={**OLD_ON, "sign_sites": [1], "login_sites": [2]}),
    ]


def rollback_scenarios(new: list[Any]) -> list[dict[str, Any]]:
    """退回 2.6.1：配置与数据是 3.0.20 写下的，与 Rust 版写下的相同（由 Rust 端的对拍保证）。"""
    by_name = {item["name"]: item for item in new}

    def after(name: str, origin: str, *steps: Any) -> dict[str, Any]:
        item = by_name[origin]
        result = item["steps"][0]["result"]
        return scene(name, item["sites"], item["web"], *steps, saved=result["config"][SIGN], data=result["data"][SIGN])

    return [after("逐个选择的站点", "两组不同的站点", PAGE_STEP, RUN, PAGE_STEP), after("选了全部", "三个站点", PAGE_STEP, RUN)]


SCHEDULES = ["0 9 * * *", " 5 1 * * 1 ", "2.3/9-23", "4", "0.5", " 6 ", "2/9", "2/0-23", "2/a-b", "x", "2.5/12-17", "0 9 * *", "99 9 * * *", "1/2/3"]
PLANS = [("2026-03-05T08:00:00", 0), ("2026-03-05T08:00:00", 240), ("2026-03-05T12:00:00", 0), ("2026-03-05T14:59:00", 239), ("2026-03-05T18:30:00", 100), ("2026-03-05T20:30:00", 0), ("2026-03-05T22:59:00", 0), ("2026-03-05T23:10:00", 7)]
SAVED_TIMES = [None, [], [{"hour": 9, "minute": 5}, {"hour": 9, "minute": 5}, {"hour": 8, "minute": 0}], [{"hour": 24, "minute": 0}, {"hour": 1}, {"minute": 3}, {"hour": 23, "minute": 59}]]


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
class Web:
    """站点的替身：按场景应答，记下请求。"""

    def __init__(self) -> None:
        self.pages: dict[str, Any] = {}
        self.captcha: list[str] = []
        self.requests: list[Any] = []

    def load(self, pages: dict[str, Any], captcha: list[str]) -> None:
        self.pages = {key: list(value) if isinstance(value, list) else [value] for key, value in pages.items()}
        self.captcha = list(captcha)

    def fetch(self, method: str, url: str, record: dict[str, Any]) -> Any:
        self.requests.append({"method": method, "url": url, **record})
        replies = self.pages.get(f"{method} {url}")
        if replies is None:
            raise AssertionError(f"没有准备 {method} {url}")
        return replies.pop(0) if len(replies) > 1 else replies[0]


class Reply:
    """HTTP 应答。"""

    def __init__(self, value: Any) -> None:
        value = {"status": 200, "text": value} if isinstance(value, str) else value
        self.status_code, self.text, self.reason = value["status"], value["text"], ""
        self.content, self.encoding, self.apparent_encoding, self.headers = self.text.encode(), "utf-8", "utf-8", {}

    def json(self) -> Any:
        return json.loads(self.text)

    def __bool__(self) -> bool:
        return self.status_code < 400  # noqa: PLR2004


class Notice:
    """主仓没有 ``app.sdk.notification``，这里给出字段相同的数据类。"""

    def __init__(self, **values: Any) -> None:
        self.__dict__.update(values)


def notification_module() -> Any:
    from types import ModuleType  # noqa: PLC0415

    def kind(*names: str) -> Any:
        def build(*values: Any, **named: Any) -> Notice:
            return Notice(**dict(zip(names, values)), **named)
        return build

    module = ModuleType("app.sdk.notification")
    module.NotificationBlock = kind("title", "text", "collapsed")  # type: ignore[attr-defined]
    module.NotificationField = kind("label", "value")  # type: ignore[attr-defined]
    module.NotificationContent = kind("title", "fields", "blocks", "footer")  # type: ignore[attr-defined]
    module.PluginNotificationSample = module.PluginNotificationType = kind()  # type: ignore[attr-defined]
    return module


class OnceScheduler:
    """插件自带的一次性调度器：记下任务，配置保存后立即执行。"""

    pending: list[Any] = []
    running = False

    def __init__(self, *_: Any, **__: Any) -> None:
        pass

    def add_job(self, func: Any, *_: Any, **__: Any) -> None:
        self.pending.append(func)

    def get_jobs(self) -> list[Any]:
        return self.pending

    def print_jobs(self) -> None:
        pass

    def start(self) -> None:
        pass

    def remove_all_jobs(self) -> None:
        pass


def child_plugins(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    import shutil  # noqa: PLC0415

    sources: dict[str, str] = payload["sources"]

    def copy_plugins(root: Path) -> None:
        for name, source in sources.items():
            shutil.copytree(source, root / name.lower(), ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "tests"))

    framework.SOURCES, framework.write_plugins = {name.lower(): "" for name in sources}, copy_plugins
    sys.modules["app.sdk.notification"] = notification_module()
    parts = framework.assemble(payload)
    parts["level"]["value"] = 2

    import datetime as real  # noqa: PLC0415
    import random as dice  # noqa: PLC0415
    import time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from apscheduler.schedulers import background  # noqa: PLC0415
    from sqlalchemy import text as sql  # noqa: PLC0415

    from app.adapters.external import ocr  # noqa: PLC0415
    from app.adapters.network import browser, http  # noqa: PLC0415
    from app.application.configuration import get_configured_system_config  # noqa: PLC0415
    from app.application.site import sites as site_resources  # noqa: PLC0415
    from app.chain import site as site_chain  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.runtime import scheduling  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.events import eventmanager  # noqa: PLC0415
    from app.runtime.extensions.plugin.manager import PluginManager  # noqa: PLC0415
    from app.schemas.types import EventType, SystemConfigKey  # noqa: PLC0415

    type(settings).USER_AGENT = property(lambda _self: UA)  # type: ignore[assignment]
    background.BackgroundScheduler = OnceScheduler  # type: ignore[misc]
    manager, configured, fake = PluginManager(), get_configured_system_config(), Web()
    current: dict[str, Any] = {"messages": [], "events": [], "logins": []}

    def request(self: Any, headers: Any = None, ua: Any = None, cookies: Any = None, timeout: Any = None, referer: Any = None, **_: Any) -> None:
        headers = headers or {}
        self.record = {"cookie": cookies or headers.get("Cookie"), "ua": ua or headers.get("User-Agent"), "referer": referer or headers.get("Referer"), "timeout": timeout or 20}

    def get(self: Any, url: str, **_: Any) -> Any:
        found = fake.fetch("GET", url, self.record)
        return None if found is None else Reply(found)

    def post(self: Any, url: str, data: Any = None, **_: Any) -> Any:
        form = [[key, item] for key, value in (data or {}).items() for item in (value if isinstance(value, list) else [value])]
        found = fake.fetch("POST", url, {**self.record, "form": form})
        return None if found is None else Reply(found)

    http.RequestUtils.__init__, http.RequestUtils.get_res, http.RequestUtils.post_res = request, get, post  # type: ignore[method-assign]
    http.RequestUtils.update_headers = lambda *_: None  # type: ignore[method-assign]

    def render(_self: Any, url: str, cookies: Any = None, ua: Any = None, timeout: Any = None, **_: Any) -> Any:
        return fake.fetch("RENDER", url, {"cookie": cookies, "ua": ua, "referer": None, "timeout": timeout})

    def captcha(_self: Any, image_url: str = "", cookie: Any = None, ua: Any = None, **_: Any) -> str:
        fake.requests.append({"method": "CAPTCHA", "url": image_url, "cookie": cookie, "ua": ua, "referer": None, "timeout": None})
        return fake.captcha.pop(0) if len(fake.captcha) > 1 else fake.captcha[0]

    browser.PlaywrightHelper.get_page_source, ocr.OcrHelper.get_captcha_text = render, captcha  # type: ignore[method-assign]
    dice.randint = lambda low, high: low + current["random"] % (high - low + 1)
    time.sleep = lambda _seconds: None

    class Clock(real.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            fixed = cls.fromisoformat(current["now"])
            return fixed if tz is None else fixed.replace(tzinfo=tz)

        @classmethod
        def today(cls) -> Any:
            return cls.now()

    scheduling.datetime = SimpleNamespace(datetime=Clock, timedelta=real.timedelta)  # type: ignore[attr-defined]

    class Sites:
        """站点资源：合并好的索引器。"""

        @staticmethod
        def get_indexers() -> list[Any]:
            return sorted(copy.deepcopy(current["sites"]), key=lambda item: item["pri"])

        @staticmethod
        def get_indexer(domain: str) -> Any:
            return next((item for item in Sites.get_indexers() if item["domain"] == domain), None)

    class Chain:
        @staticmethod
        def update_cookie(site_info: Any, username: str, password: str, two_step_code: Any = None) -> tuple[bool, str]:
            replies = current["replies"]
            current["logins"].append({"site": site_info.id, "username": username, "password": password, "code": two_step_code or ""})
            return (replies.pop(0) if len(replies) > 1 else replies[0]), "消息"

        @staticmethod
        def run_module(method: str, site: Any = None, **_: Any) -> Any:
            assert method == "test_site"
            found = current["apis"].get(str(site["id"]))
            return SimpleNamespace(supported=found is not None, success=found and found[0], message=found and found[1])

    site_resources.SitesHelper = Sites  # type: ignore[misc]
    site_chain.SiteChain = Chain  # type: ignore[misc,assignment]

    def execute(statement: str, values: Any = None) -> None:
        with SessionFactory() as session:
            session.execute(sql(statement), values if values is not None else {})
            session.commit()

    def fetch(statement: str) -> list[Any]:
        with SessionFactory() as session:
            return [dict(item) for item in session.execute(sql(statement)).mappings()]

    def message(**values: Any) -> None:
        rich = values.get("rich_content")
        if rich is not None:
            rich = {"title": rich.title, "fields": [[item.label, item.value] for item in rich.fields], "blocks": [[item.title, item.text] for item in rich.blocks], "footer": rich.footer}
        mtype = values.get("mtype")
        current["messages"].append({"mtype": mtype and mtype.value, "title": values.get("title"), "text": values.get("text"), "channel": values.get("channel"), "userid": values.get("userid"), "rich": rich})

    def plugin(name: str) -> Any:
        """运行中的插件；类与模块里的外部依赖换成替身。"""
        running = manager.running_plugins[name]
        package = type(running).__module__
        for module in [module for key, module in list(sys.modules.items()) if key == package or key.startswith(f"{package}.")]:
            if isinstance(getattr(module, "datetime", None), type):
                module.datetime = Clock
            elif hasattr(module, "datetime"):
                module.datetime = SimpleNamespace(datetime=Clock, timedelta=real.timedelta)
            for attribute, fake_class in (("SitesHelper", Sites), ("SiteChain", Chain), ("BackgroundScheduler", OnceScheduler)):
                if hasattr(module, attribute):
                    setattr(module, attribute, fake_class)
        running.post_message, running.chain = message, Chain
        running.eventmanager = SimpleNamespace(send_event=lambda event, data: current["events"].append({"event": event.value, "data": data}))
        return running

    def start(item: dict[str, Any]) -> None:
        for table in ("plugindata", "plugininstance", "site", "sitestatistic"):
            execute(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        for entry in item["sites"]:
            execute("INSERT INTO site (id, name, domain, url, pri, cookie, ua, apikey, proxy, render, timeout, is_active, public) OVERRIDING SYSTEM VALUE"
                    " VALUES (:id, :name, :domain, :url, :pri, :cookie, :ua, :apikey, :proxy, :render, :timeout, :is_active, :public)", {"apikey": None, **entry})
        configs = {SIGN: item["config"], REFRESH: item["refresh"], "CustomSites": item["custom"]}
        for name, value in configs.items():
            if value is None or (name in NEW_SOURCES and name not in item["installed"]):
                continue
            execute("INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, created_at, updated_at)"
                    " VALUES (:id, :id, false, true, CAST(:config AS json), :now, :now)", {"id": name, "config": json.dumps(value), "now": "2026-01-01T00:00:00+00:00"})
        for key, value in item["data"].items():
            execute("INSERT INTO plugindata (plugin_id, key, value) VALUES (:id, :key, CAST(:value AS json))", {"id": SIGN, "key": key, "value": json.dumps(value)})
        current.update(now=item["now"], sites=item["sites"], apis=item["apis"], random=item["random"], replies=list(item["logins"]))
        fake.load(item["web"], item["captcha"])
        OnceScheduler.pending.clear()
        configured.set(SystemConfigKey.UserInstalledPlugins, item["installed"])
        manager.start()
        for name in item["installed"]:
            plugin(name)

    def shown_page() -> Any:
        shown = json.loads(json.dumps(plugin(SIGN).get_page(), ensure_ascii=False, default=str))
        for element in shown or []:
            if element.get("component") == "style":
                element["text"] = "<style>"
        return shown

    def once() -> None:
        pending, OnceScheduler.pending[:] = list(OnceScheduler.pending), []
        for func in pending:
            func()

    def perform(item: dict[str, Any], step: dict[str, Any]) -> dict[str, Any]:
        kind, shown = step["kind"], None
        if kind == "page":
            shown = shown_page()
        elif kind == "run":
            # 时段在登记定时服务时才读出来。
            services = plugin(SIGN).get_service()
            (services[0]["func"] if services else plugin(SIGN).sign_in)()
        elif kind == "event":
            event, data = getattr(EventType, step["event"]), step["data"]
            if data.get("action") == "site_signin" and SIGN in item["installed"]:
                plugin(SIGN).sign_in(SimpleNamespace(event_data=data))
            else:
                try:
                    eventmanager.send_event_strict(event, dict(data))
                except ValueError as error:
                    shown = {"error": type(error).__name__}
        elif kind == "api":
            url = step["query"].get("url")
            if url is None:
                shown = {"missing": True}
            else:
                answer = plugin(SIGN).signin_by_domain(url=url, apikey=framework.API_TOKEN)
                shown = {"success": answer.success, "message": answer.message, "data": answer.data}
        elif kind == "clock":
            current["now"] = step["now"]
        elif kind == "config":
            manager.save_plugin_config(SIGN, copy.deepcopy(step["config"]))
            manager.init_plugin(SIGN, copy.deepcopy(step["config"]))
            plugin(SIGN)
            once()
        else:
            raise AssertionError(kind)
        taken = {name: list(current[name]) for name in ("messages", "events", "logins")}
        for name in taken:
            current[name].clear()
        requests, fake.requests = fake.requests, []
        installed = item["installed"]
        return {"shown": shown, "requests": requests, **taken, "enabled": {name: bool(manager.get_plugin_state(name)) for name in installed},
                "data": {name: {row["key"]: row["value"] for row in fetch(f"SELECT key, value FROM plugindata WHERE plugin_id = '{name}' ORDER BY id")} for name in installed},  # noqa: S608  固定的标识
                "config": {name: fetch(f"SELECT config_data FROM plugininstance WHERE instance_id = '{name}'")[0]["config_data"] for name in installed},  # noqa: S608
                "statistics": {row["domain"]: [row["success"] or 0, row["fail"] or 0] for row in fetch("SELECT domain, success, fail FROM sitestatistic ORDER BY domain")}}

    eventmanager.start()
    items = (rollback_scenarios(payload["new"]) if payload.get("rollback") else scenarios(payload["old"]) if payload["kind"] == "new" else old_scenarios())
    described, result, samples = {}, [], {}
    for item in items:
        start(item)
        for name in item["installed"]:
            if name not in described:
                running = plugin(name)
                form, model = running.get_form()
                described[name] = {"manifest": {key: getattr(running, key) for key in (
                    "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}, "form": form, "model": model,
                    "commands": [{key: value for key, value in command.items() if key != "event"} for command in running.get_command() or []]}
        steps = [{"step": step, "result": perform(item, step)} for step in item["steps"]]
        assert "没有准备" not in json.dumps(steps, ensure_ascii=False), item["name"]
        result.append({**item, "steps": steps})
        if payload["kind"] == "new" and not samples:
            samples = describe_rules(plugin(SIGN), current)
        manager.stop()
        manager._plugin_registry._runtime_statuses.clear()  # noqa: SLF001
    eventmanager.stop()
    return {"plugins": described, "scenarios": result, "samples": samples}


def describe_rules(running: Any, current: dict[str, Any]) -> dict[str, Any]:
    """逐项记下 3.0.20 的判断。"""
    package = type(running).__module__
    rules, notices, handler = (sys.modules[f"{package}.{name}"] for name in ("result", "notification", "sites"))
    result_of = handler._ISiteSigninHandler.sign_in_result  # noqa: SLF001
    checks = ("is_challenge_page", "has_login_form", "has_login_evidence", "has_signin_evidence")
    pages = [{"name": name, "html": html, **{check: bool(getattr(rules, check)(html)) for check in checks}} for name, html in SAMPLES.items()]
    marks = [{"html": html, "marks": mark, "found": bool(result_of(html, mark))} for html in MARKED.values() for mark in MARKS]
    failures = [{"message": message, "category": notices._failure_reason(message)} for message in FAILURES]  # noqa: SLF001
    crons, plans, saved = [], [], []
    for cron in SCHEDULES:
        running._cron, running._enabled, running._start_time, running._end_time = cron, True, None, None  # noqa: SLF001
        services = [{"id": service["id"], "name": service["name"], "trigger": str(service["trigger"]), "hours": service["kwargs"].get("hours")} for service in running.get_service()]
        crons.append({"cron": cron, "services": services, "window": [running._start_time, running._end_time] if services and running._start_time else None})  # noqa: SLF001
    from datetime import datetime  # noqa: PLC0415
    for now, offset in PLANS:
        current.update(now=now, random=offset)
        times = running._create_random_schedule(datetime.fromisoformat(now))  # noqa: SLF001
        plans.append({"now": now, "random": offset, "times": [f"{time.hour:02}:{time.minute:02}" for time in times]})
    for raw in SAVED_TIMES:
        times = running._parse_random_schedule("2026-03-05", raw)  # noqa: SLF001
        saved.append({"times": raw, "kept": [f"{time.hour:02}:{time.minute:02}" for time in times]})
    return {"pages": pages, "marks": marks, "failures": failures, "schedules": {"crons": crons, "plans": plans, "saved": saved}}


CHILDREN = {"plugins": child_plugins}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo")
    parser.add_argument("--old-repo")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t105")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        result = CHILDREN[args.child](json.loads(sys.stdin.read()))
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not all((args.output_dir, args.pg_url, args.plugin_repo, args.old_repo)):
        parser.error("需要 --output-dir、--pg-url、--plugin-repo 与 --old-repo")
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    env = {"RESOURCE_SECRET_KEY": framework.SECRET, "MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix}

    def run(kind: str, repo: str, sources: dict[str, str], **extra: Any) -> dict[str, Any]:
        paths = {name: str(Path(repo, path).resolve()) for name, path in sources.items()}
        return transfer._run_child("plugins", python_repo, {"kind": kind, "sources": paths, **extra}, env)  # noqa: SLF001

    old = run("old", args.old_repo, OLD_SOURCES)
    owner = old["scenarios"][0]
    last = owner["steps"][-1]["result"]
    seed = {"sites": owner["sites"], "web": owner["web"], "config": last["config"][SIGN], "data": last["data"][SIGN]}
    new = run("new", args.plugin_repo, NEW_SOURCES, old=seed)
    back = run("old", args.old_repo, OLD_SOURCES, rollback=True, new=new["scenarios"])

    def origin(kind: str, repo: str, sources: dict[str, str]) -> dict[str, Any]:
        sha = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
        return {"repo": ORIGIN[kind], "sha": sha, "paths": sources}

    count = sum(len(item["steps"]) for item in new["scenarios"])
    meta = transfer._meta(python_repo, {  # noqa: SLF001
        "generator": GENERATOR, "plugin": origin("new", args.plugin_repo, NEW_SOURCES), "old": origin("old", args.old_repo, OLD_SOURCES), "scenarios": len(new["scenarios"]), "steps": count})
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    data = {"meta": meta, "api_token": framework.API_TOKEN, "ua": UA, "plugins": new["plugins"], **new["samples"], "scenarios": new["scenarios"],
            "old": {"plugin": old["plugins"][SIGN]["manifest"], "scenarios": old["scenarios"], "rollback": back["scenarios"]}}
    (output / "scenarios.json").write_text(json.dumps(data, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{len(new['scenarios'])} 个场景，{count} 步；2.6.1 另有 {len(old['scenarios'])} 个")
    return 0


if __name__ == "__main__":
    sys.exit(main())
