"""备份、恢复到另一个库、网页重启、升级与回退。假定主流程已经跑过。

`ACCEPTANCE_NEXT_IMAGE` 指定升级到的镜像；不写时用同一个镜像重建容器，只核对配置与数据照旧。
"""

import json
import os
import time

import flow
from stack import Failed, docker

#: 业务数据表：恢复与升级前后逐表核对行数
TABLES = ["user", "systemconfig", "site", "subscribe", "subscribehistory", "downloadhistory", "downloadfiles", "transferhistory",
          "message", "mediaserveritem", "plugindata", "outboxmessage"]


def counts(stack, database=None):
    return {table: stack.value(f'SELECT count(*) FROM "{table}"', database) for table in TABLES}


def pages(stack):
    """几个页面首先要的数据，核对换库、换镜像前后一样。"""
    return {
        "整理历史": [(item["title"], item["dest"]) for item in stack.get("/history/transfer?page=1&count=30")["list"]],
        "站点": [(site["name"], site["url"]) for site in stack.get("/site/")],
        "下载器": [(item["name"], item["config"]["host"]) for item in stack.get("/system/setting/Downloaders")["value"]],
        "目录": [item["library_path"] for item in stack.get("/system/setting/Directories")["value"]],
        "媒体库总量": stack.get("/dashboard/statistic"),
    }


def healthy(stack, report, what):
    """登录、连得上外部服务，且后台没有留下失败的消息。"""
    stack.token = stack.login()
    for module in ("QbittorrentModule", "EmbyModule", "TelegramModule", "PostgreSQLModule"):
        tested = stack.http("GET", f"/system/moduletest/{module}").json()
        report.check(f"{what}：测试 {module}", tested["success"], tested["message"])
    report.equal(f"{what}：没有失败的后台消息", "0", stack.value("SELECT count(*) FROM outboxmessage WHERE status IN ('failed', 'dead')"))


def backend(stack):
    """主程序的进程号；辅助进程 `moviepilot fsworker` 不算。"""
    found = docker("exec", stack.name, "sh", "-c", "for p in /proc/[0-9]*; do [ \"$(tr '\\0' ' ' < $p/cmdline 2> /dev/null)\" = '/app/moviepilot ' ]"
                   " && echo ${p#/proc/}; done; true").split()
    return found[0] if len(found) == 1 else None


def found(stack):
    """搜得到要找的电影。没有搜到时接口会报错。"""
    try:
        results = flow.search(stack, flow.MOVIE)
    except Failed:
        return False
    return any(item["torrent_info"]["title"] == flow.FILM for item in results or [])


def run(stack, report):
    quiet = "SELECT count(*) FROM outboxmessage WHERE status <> 'completed'"
    stack.wait("后台消息投递完", lambda: stack.value(quiet) == "0", 100)
    before, shown = counts(stack), pages(stack)

    report.section("备份")
    began = time.time()
    made = stack.post("/system/database/backups")
    report.note(f"用时 {time.time() - began:.1f} 秒：{json.dumps(made, ensure_ascii=False)[:300]}")
    names = [item["name"] for item in stack.get("/system/database/backups")]
    report.equal("列出刚做的备份", 1, len(names))
    name = names[0]
    report.check("校验备份", stack.post(f"/system/database/backups/{name}/verify") is not None)
    path = next(stack.config.rglob(name))
    report.equal("备份文件只有自己能读", "600", oct(path.stat().st_mode)[-3:])
    report.note(f"备份在 /config/{path.relative_to(stack.config)}，{path.stat().st_size} 字节")

    report.section("恢复到另一个库")
    # 备份之后又变了的内容，恢复后不应存在
    site = stack.get("/site/")[1]
    stack.delete(f"/site/{site['id']}")
    code, seconds = stack.stop()
    report.equal("停止时正常退出", "0", code)
    report.note(f"停止用时 {seconds} 秒")
    # 没有固定登录密钥时每次启动都换一个（与 Python 版相同）；写上固定值，后面重启、换镜像都不应要求重新登录
    with open(stack.config / "app.env", "a", encoding="utf-8") as file:
        file.write("\nSECRET_KEY='acceptance-secret-key-0123456789abcdef'\n")
    origin, stack.database = stack.database, "restored"
    stack.sql("CREATE DATABASE restored", origin)
    began = time.time()
    command = ["run", "--rm", "--network", stack.name, *stack.app_env(), *stack.app_mounts(), stack.image, "database", "restore",
               name, "--confirm"]
    restored = docker(*command, check=False)
    report.check("恢复命令成功", restored.returncode == 0, (restored.stdout + restored.stderr)[-1500:])
    report.note(f"恢复用时 {time.time() - began:.1f} 秒：{restored.stdout.strip()[-300:]}")
    report.equal("各表行数与备份时相同", before, counts(stack))
    report.note(f"在恢复出来的库上启动，就绪 {stack.create()} 秒")
    healthy(stack, report, "恢复后")
    report.equal("恢复后页面数据与备份时相同", shown, pages(stack))
    report.equal("原来的库没有动", "1", stack.value("SELECT count(*) FROM site", origin))

    report.section("网页重启")
    aged = [stack.config / "temp" / name for name in ("torrents/aged", "DEFAULT/aged")]
    for path in aged:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"x")
        os.utime(path, (time.time() - 5 * 86400,) * 2)
    recent = len(list((stack.config / "temp/torrents").iterdir())) - 1
    started, process = docker("inspect", "-f", "{{.State.StartedAt}}", stack.name), backend(stack)
    began = time.time()
    report.check("受理重启", stack.http("GET", "/system/restart").json()["success"])
    stack.wait("换成新进程", lambda: backend(stack) not in (None, process), 120)
    stack.ready(began)
    report.note(f"从点重启到再次就绪 {time.time() - began:.1f} 秒")
    report.equal("容器没有重建", started, docker("inspect", "-f", "{{.State.StartedAt}}", stack.name))
    report.equal("重启前的登录仍然有效", 200, stack.http("GET", "/user/current").status)
    healthy(stack, report, "重启后")
    report.equal("重启后页面数据不变", shown, pages(stack))
    report.equal("只清掉过期的临时文件，登录状态一类的保留", (False, True, recent),
                 (aged[0].exists(), aged[1].exists(), len(list((stack.config / "temp/torrents").iterdir()))))
    aged[1].unlink()

    report.section("换镜像")
    old, new = stack.image, os.environ.get("ACCEPTANCE_NEXT_IMAGE", stack.image)
    token = stack.token
    for what, image in ((f"升级到 {new}", new), (f"退回 {old}", old)):
        code, seconds = stack.stop()
        ready = stack.create(image)
        report.note(f"{what}：停止 {seconds} 秒（退出码 {code}），新容器就绪 {ready} 秒")
        report.equal(f"{what}：原来的登录仍然有效", 200, stack.http("GET", "/user/current", token=token).status)
        healthy(stack, report, what)
        report.equal(f"{what}：页面数据不变", shown, pages(stack))
    report.equal("换来换去没有重复下载或整理", {key: before[key] for key in ("downloadhistory", "transferhistory")},
                 {key: value for key, value in counts(stack).items() if key in ("downloadhistory", "transferhistory")})
    # 站点认证在就绪之后由后台完成，之前搜索会报没有搜到资源。
    stack.wait("换镜像后能搜到资源", lambda: found(stack), 30)
    report.check("还能搜索", True)
