#!/usr/bin/env python3
"""镜像直接接管官方版的库：真实迁移建库并写入数据与没做完的队列 → 切换前检查 → 启动 → 队列做完 → 官方版读回。

    python3 docker/acceptance/takeover.py <镜像> <官方版镜像> [--keep] [--trace]

官方版镜像要带固定的版本号（如 `jxxghp/moviepilot-v3:3.3.9`），只用它里面的代码，不启动它的服务。
"""

import json
import os
import sys

sys.dont_write_bytecode = True

import flow  # noqa: E402
import lifecycle  # noqa: E402
from stack import DB_PASSWORD, GID, HERE, UID, Failed, Report, Stack, docker, main_guard  # noqa: E402

EPISODE = "library/电视剧/长夜列车 (2023)/Season 1/长夜列车 - S01E01 - 第 1 集.mkv"


def python(stack, official, command, *args):
    """用官方版镜像里的代码连一次性库；容器在验收的隔离网络里，用完即删。"""
    env = {"PYTHONPATH": "/app", "PYTHONDONTWRITEBYTECODE": "1", "CONFIG_DIR": "/tmp/config", "HOME": "/tmp", "DB_TYPE": "postgresql",
           "DB_POSTGRESQL_HOST": "postgres", "DB_POSTGRESQL_PORT": "5432", "DB_POSTGRESQL_DATABASE": stack.database,
           "DB_POSTGRESQL_USERNAME": "moviepilot", "DB_POSTGRESQL_PASSWORD": DB_PASSWORD, "TZ": "Asia/Shanghai"}
    result = docker("run", "--rm", "--network", stack.name, *(part for key, value in env.items() for part in ("-e", f"{key}={value}")),
                    "-v", f"{HERE}:/acceptance:ro", "-v", f"{stack.media}:/media:ro", "--entrypoint", "/opt/venv/bin/python3", official,
                    "/acceptance/python_library.py", command, *args, check=False)
    if result.returncode:
        raise Failed(f"官方版 {command} 失败：{(result.stdout + result.stderr)[-1500:]}")
    return json.loads(result.stdout.strip().splitlines()[-1])


def precheck(stack):
    mounts = stack.app_mounts(":ro")
    result = docker("run", "--rm", "--network", stack.name, *stack.app_env(), *mounts, stack.image, "precheck", "--json", check=False)
    return result.returncode, json.loads(result.stdout)


def prepare(stack, report, official):
    report.section("官方版的库")
    film = stack.media / "downloads/movie/Distant.Lights.2022.1080p.BluRay.x264-GRP2.mkv"
    source = stack.media / f"downloads/tv/{flow.FIRST}.mkv"
    for path, size in ((film, 2 << 20), (source, 3 << 20)):
        path.parent.mkdir(exist_ok=True)
        path.write_bytes(os.urandom(size))
    (stack.media / EPISODE).parent.mkdir(parents=True)
    os.link(source, stack.media / EPISODE)
    for path in (stack.media, *stack.media.rglob("*")):
        os.chown(path, UID, GID)
    python(stack, official, "build", "/media/" + str(film.relative_to(stack.media)))
    (stack.config / "app.env").write_text("TMDB_API_KEY='" + "0" * 32 + "'\nSUPERUSER='acceptance'\nAPI_TOKEN='acceptance-api-key-0123456789'\n"
                                          "SUBSCRIBE_SEARCH=true\nREMOVED_SETTING='x'\n")
    report.note(f"队列：{stack.sql('SELECT topic, status FROM outboxmessage')} 搜索 {stack.sql('SELECT state FROM subscriptionsearchtask')} "
                f"整理 {stack.sql('SELECT state FROM transferpending')}")
    flow.publish(stack, flow.SECOND, f"{flow.SHOW} 第2集", size=2 << 20)


def run(stack, report, official):
    prepare(stack, report, official)
    before = lifecycle.counts(stack)
    report.section("切换前检查")
    code, found = precheck(stack)
    report.check("检查查完", code in (0, 1), code)
    report.note("；".join(f"{item.get('title') or item.get('name')}：{item.get('status') or item.get('result')}" for item in found.get("items", found.get("checks", []))))
    report.equal("检查不改数据", before, lifecycle.counts(stack))

    report.section("镜像接管")
    report.note(f"从启动到就绪 {stack.create()} 秒")
    stack.token = stack.login()
    report.check("旧用户用原来的口令登录", bool(stack.token))
    shown = lifecycle.pages(stack)
    report.equal("站点、下载器与目录都在", (["甲站", "乙站"], ["qb"], 2),
                 ([name for name, _ in shown["站点"]], [name for name, _ in shown["下载器"]], len(shown["目录"])))
    listed = stack.get("/history/transfer?page=1&count=100")
    report.equal("整理历史都在", True, listed["total"] >= 61)
    failed = stack.get("/history/transfer?page=1&count=100&status=false")
    report.equal("失败的整理历史", 6, failed["total"])
    report.check("订阅在列表里", any(item["name"] == flow.SHOW for item in stack.get("/subscribe/")))
    report.equal("订阅历史", ["旧剧"], [item["name"] for item in stack.get("/subscribe/history/" + flow.quoted("电视剧") + "?page=1&count=30")])
    rules = stack.get("/system/setting/UserFilterRuleGroups")["value"]
    report.equal("过滤规则组", ["日常"], [item["name"] for item in rules])

    report.section("做完旧库里的队列")
    # 官方版的订阅统计上报，Rust 版不做，也不改动没发完的
    unsent = "SELECT count(*) FROM outboxmessage WHERE status <> 'completed' AND topic NOT LIKE '%.report'"
    reports = "SELECT count(*) FROM outboxmessage WHERE status = 'pending' AND topic LIKE '%.report'"
    stack.wait("后台消息投递完", lambda: stack.value(unsent) == "0", 120)
    notices = [row for row in stack.stand("state")["sent"] if "来自旧库" in row["text"]]
    report.equal("新增订阅的通知只发一次", 1, len(notices))
    movie = "电影/远山灯火 (2022)/远山灯火 (2022) - 1080p.mkv"
    stack.wait("没开始的整理做完", lambda: movie in stack.files(), 120, 1)
    stack.wait("整理队列清空", lambda: stack.value("SELECT count(*) FROM transferpending") == "0", 60)
    report.equal("只整理一次", "1", stack.value(f"SELECT count(*) FROM transferhistory WHERE title = '{flow.MOVIE}'"))
    stack.wait("排队的订阅搜索做完", lambda: any(flow.SECOND in task["name"] for task in stack.stand("state")["tasks"]), 120, 1)
    names = [task["name"] for task in stack.stand("state")["tasks"]]
    report.check("只下载缺的第 2 集", len(names) == 1 and flow.SECOND in names[0], names)
    flow.finish_and_transfer(stack, 57, "第 2 集入库")
    stack.wait("订阅完成", lambda: stack.value("SELECT count(*) FROM subscribe") == "0", 60)
    stack.wait("后台消息投递完", lambda: stack.value(unsent) == "0", 120)
    after = lifecycle.counts(stack)
    report.note(f"行数变化：{ {key: (before[key], after[key]) for key in before if before[key] != after[key]} }")
    report.equal("旧插件的数据没有动", {"旧插件": [1, 2, 3]}, json.loads(stack.value("SELECT value FROM plugindata WHERE plugin_id = 'RemovedPlugin'")))

    report.equal("没发完的统计上报原样留着", "1", stack.value(reports))

    report.section("官方版读回")
    code, seconds = stack.stop()
    report.equal("停止时正常退出", "0", code)
    report.note(f"停止用时 {seconds} 秒")
    report.check("停止后没有占着的租约", stack.value("SELECT count(*) FROM transferpending WHERE lease_token IS NOT NULL") == "0")
    back = python(stack, official, "read")
    report.check("版本核对与迁移都通过，口令还能校验", back["password"])
    report.equal("官方版读到的行数与数据库一致", {key: int(value) for key, value in lifecycle.counts(stack).items()},
                 {key: back["counts"][key] for key in lifecycle.TABLES})
    report.check("读到 Rust 版写的整理历史", {flow.MOVIE, flow.SHOW} <= {row[0] for row in back["history"]}, back["history"])
    report.equal("订阅已完成", [], back["subscriptions"])
    report.check("后台消息都已完成", all(status == "completed" for topic, status in back["outbox"] if not topic.endswith(".report")), back["outbox"])
    report.note(f"官方版逐行读过的表：{ {key: value for key, value in back['counts'].items() if value} }")


def main():
    names = [part for part in sys.argv[1:] if not part.startswith("--")]
    if len(names) != 2:
        print(__doc__)
        return 2
    stack = Stack(names[0], subnet=os.environ.get("ACCEPTANCE_SUBNET", "11.113.0.0/24"), keep="--keep" in sys.argv)
    report = Report()

    def work():
        stack.prepare()
        run(stack, report, names[1])

    return main_guard(stack, report, work)


if __name__ == "__main__":
    sys.exit(main())
