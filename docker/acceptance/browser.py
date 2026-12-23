"""经真实前端：在页面上建立管理员、逐页看三种身份、做主要操作。需要 node、全局的 Playwright 与 Chromium。

截图与逐页记录写进 `ACCEPTANCE_OUTPUT`（不写时在一次性目录里，结束即删）。
"""

import os
import subprocess
from pathlib import Path

import flow
from stack import ADMIN, HERE, PASSWORD

#: 普通用户：一个只能看与订阅，一个有管理权限
USERS = {"reader": {"discovery": True, "search": True, "subscribe": True, "manage": False},
         "manager": {"discovery": True, "search": True, "subscribe": True, "manage": True}}


def output(stack):
    folder = Path(os.environ.get("ACCEPTANCE_OUTPUT", stack.work / "pages")).resolve()
    folder.mkdir(exist_ok=True)
    return folder


def node(stack, report, script, folder, identity, *args):
    command = ["node", HERE / script, f"{stack.address[0]}:3000", output(stack) / folder, identity, *args]
    result = subprocess.run(command, capture_output=True, text=True)
    for line in (result.stdout + result.stderr).strip().splitlines():
        report.note(line[:600])
    return result.returncode == 0


def initialize(stack, report):
    """在页面上建立管理员，代替接口。"""
    report.section("页面：首次打开")
    report.check("在页面上建立管理员并登录", node(stack, report, "operate.mjs", "initialize", f"{ADMIN}:{PASSWORD}", "--initialize"))
    stack.token = stack.login()


def widgets(stack, report):
    """插件都启用时：数据页、仪表盘挂件与设置弹窗。"""
    report.section("页面：插件的数据页、挂件与设置")
    report.check("数据页、挂件与设置都正常", node(stack, report, "operate.mjs", "plugins", f"{ADMIN}:{PASSWORD}", "--plugins"))


def run(stack, report):
    report.section("页面：逐页查看")
    for name, permissions in USERS.items():
        stack.post("/user/", {"name": name, "password": PASSWORD, "is_active": True, "is_superuser": False, "permissions": permissions})
    for name in (ADMIN, *USERS):
        report.note(f"身份 {name}")
        report.check(f"{name}：逐页看完", node(stack, report, "pages.mjs", name, f"{name}:{PASSWORD}"))
    report.section("页面：主要操作")
    flow.publish(stack, flow.SECOND, f"{flow.SHOW} 第2集", size=2 << 20)
    report.check("主要操作都成功", node(stack, report, "operate.mjs", "operate", f"{ADMIN}:{PASSWORD}"))
