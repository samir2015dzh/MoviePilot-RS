#!/usr/bin/env python3
"""连续运行：不断订阅、搜索、下载、整理、发消息和翻页，隔一分钟记录一次资源占用。

    python3 docker/acceptance/soak.py <镜像> <小时数> <记录文件> [--keep]

记录文件每行一个 JSON；`python3 docker/acceptance/soak.py --summary <记录文件>` 打印汇总。要在容器所在的主机上以 root 运行，
因为各进程的内存与句柄直接读主机的 /proc。
"""

import json
import os
import random
import sys
import threading
import time
from pathlib import Path

sys.dont_write_bytecode = True

import flow  # noqa: E402
from stack import Failed, Report, Stack, docker, main_guard  # noqa: E402

FIRST_WORDS = "Amber Birch Cedar Dune Ember Fjord Grove Haven Ivory Jade Karst Lunar Maple North Ocean Pearl Quartz Raven Silver Tidal".split()
LAST_WORDS = "Falcon Garden Harvest Island Journey Kingdom Lantern Meadow Nomad Orchard Passage Quarry River Signal Temple Valley".split()
HEAD, TAIL = "琥白雪沙烬峡林港象翠岩月枫北海珠晶鸦银潮", "隼园获岛旅国灯甸牧果廊场河号殿谷"
EPISODES = 4


def children(root):
    """容器主进程与它的全部后代。"""
    parents = {}
    for path in Path("/proc").glob("[0-9]*"):
        try:
            parents[int(path.name)] = int((path / "stat").read_text().rsplit(")", 1)[1].split()[1])
        except (OSError, ValueError):
            continue
    found = {root}
    while more := {pid for pid, parent in parents.items() if parent in found} - found:
        found |= more
    return found


def processes(root):
    """按程序名合计内存（KB）、句柄与线程数。"""
    total = {}
    for pid in children(root):
        path = Path("/proc") / str(pid)
        try:
            status = dict(line.split(":", 1) for line in (path / "status").read_text().splitlines() if ":" in line)
            name = status["Name"].strip() + (" fsworker" if b"fsworker" in (path / "cmdline").read_bytes() else "")
            row = total.setdefault(name, {"count": 0, "rss": 0, "anon": 0, "fds": 0, "threads": 0})
            row["count"] += 1
            row["rss"] += int(status.get("VmRSS", "0").split()[0])
            row["anon"] += int(status.get("RssAnon", "0").split()[0])
            row["threads"] += int(status["Threads"])
            row["fds"] += len(os.listdir(path / "fd"))
        except (OSError, KeyError):
            continue
    return total


def size(folder):
    total = count = 0
    for path in folder.rglob("*"):
        try:
            if path.is_file():
                total, count = total + path.stat().st_size, count + 1
        except OSError:
            continue
    return [total, count]


def sample(stack, began, work):
    root = int(docker("inspect", "-f", "{{.State.Pid}}", stack.name))
    tables = [row[0] for row in stack.sql("SELECT tablename FROM pg_tables WHERE schemaname = 'public'")]
    counts = " UNION ALL ".join(f"SELECT '{name}', count(*) FROM \"{name}\"" for name in tables)
    memory = Path(f"/proc/{root}/cgroup").read_text().strip().split("::")[-1]
    current = Path("/sys/fs/cgroup") / memory.lstrip("/") / "memory.current"
    return {"minutes": round((time.time() - began) / 60, 1), "processes": processes(root),
            "cgroup": int(current.read_text()) if current.exists() else None,
            "connections": int(stack.value("SELECT count(*) FROM pg_stat_activity WHERE datname = 'moviepilot' AND pid <> pg_backend_pid()")),
            "idle_in_transaction": int(stack.value("SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%'")),
            "database": int(stack.value("SELECT pg_database_size('moviepilot')")),
            "rows": {name: int(count) for name, count in stack.sql(counts) if int(count)},
            "logs": size(stack.config / "logs"), "temp": size(stack.config / "temp"), "cache": size(stack.config / "cache"),
            "config": size(stack.config), "restarts": int(docker("inspect", "-f", "{{.RestartCount}}", stack.name)), **work}


class Load:
    """一轮轮的业务操作与翻页。出错只计数并记下最近的原因，不让运行停下。"""

    def __init__(self, stack):
        self.stack, self.work, self.stopping = stack, {"rounds": 0, "requests": 0, "errors": 0}, threading.Event()
        self.reasons = []

    def attempt(self, what, action):
        try:
            self.work["requests"] += 1
            return action()
        except Exception as error:  # noqa: BLE001 连续运行里任何一步失败都只记录
            self.work["errors"] += 1
            self.reasons = [*self.reasons[-49:], f"{time.strftime('%H:%M:%S')} {what}：{str(error)[:300]}"]
            return None

    def series(self):
        """每四分钟一部新剧：订阅，逐集发布，刷新，下载，整理，直到订阅完成。"""
        number = 0
        while not self.stopping.is_set():
            english = f"{FIRST_WORDS[number % 20]} {LAST_WORDS[number // 20 % 16]}"
            name = f"{HEAD[number % 20]}色{TAIL[number // 20 % 16]}记"
            media_id, number = 5000 + number, number + 1
            stack = self.stack
            self.attempt("登记剧集", lambda: stack.stand("show", id=media_id, name=name, english=english, year=2025, episodes=EPISODES))
            self.attempt("订阅", lambda: stack.post("/subscribe/", {"name": name, "year": "2025", "type": "电视剧", "season": 1,
                                                                  "media_source": "themoviedb", "media_id": str(media_id), "best_version": 0}))
            for episode in range(1, EPISODES + 1):
                release = f"{english.replace(' ', '.')}.S01E{episode:02}.2025.1080p.WEB-DL.H264-GRP1"
                self.attempt("发布", lambda: flow.publish(stack, release, f"{name} 第{episode}集", site=random.choice(("pt-one.test", "pt-two.test"))))
                if self.stopping.wait(50):
                    return
                self.attempt("刷新", lambda: stack.job("subscribe_refresh"))
                self.stopping.wait(5)
                self.attempt("整理", lambda: stack.job("transfer"))
            self.attempt("裁剪", lambda: stack.stand("trim", keep=60))
            self.work["rounds"] += 1

    def browse(self):
        """像开着的页面一样轮询，并翻看各页。"""
        stack, often = self.stack, ["/dashboard/cpu", "/dashboard/memory", "/dashboard/downloader", "/dashboard/schedule", "/download/", "/system/message"]
        pages = ["/dashboard/statistic", "/dashboard/storage", "/dashboard/system", "/history/transfer?page=1&count=30", "/subscribe/",
                 "/site/", "/plugin/", "/system/env", "/user/", "/media/search?title=" + flow.quoted(flow.SHOW), "/transfer/queue/page",
                 "/subscribe/execution/batches", "/message/web?page=1&count=20", "/search/title?keyword=Night", "/mediaserver/latest?server=" + flow.quoted("家里"),
                 "/system/img/1?imgurl=" + flow.quoted("https://image.tmdb.org/t/p/w500/poster202.jpg")]
        turn = 0
        while not self.stopping.wait(3):
            path = often[turn % len(often)] if turn % 3 else pages[turn // 3 % len(pages)]
            turn += 1
            if turn % 400 == 0:
                stack.token = self.attempt("登录", stack.login) or stack.token
            if path == "/system/message":
                self.attempt("实时消息", lambda: self.stream(path))
                continue
            reply = self.attempt(path, lambda: stack.http("GET", path))
            if reply is not None and reply.status >= 400:
                self.attempt(path, lambda: (_ for _ in ()).throw(Failed(f"{reply.status} {reply.text[:200]}")))

    def stream(self, path):
        """接上实时消息读几秒后断开，看断开后会不会留下连接。"""
        import http.client
        connection = http.client.HTTPConnection(*self.stack.address, timeout=4)
        try:
            connection.request("GET", f"/api/v1{path}", headers={"Cookie": self.stack.cookie})
            reply = connection.getresponse()
            if reply.status != 200:
                raise Failed(f"{reply.status}")
            reply.read1(200)
        except TimeoutError:
            pass
        finally:
            connection.close()


def summary(path):
    rows = [json.loads(line) for line in Path(path).read_text().splitlines()]
    rows = [row for row in rows if "processes" in row]
    marks = [rows[0], *(min(rows, key=lambda row: abs(row["minutes"] - minute)) for minute in range(30, int(rows[-1]["minutes"]), 30)), rows[-1]]
    names = sorted({name for row in rows for name in row["processes"]}, key=lambda name: -rows[-1]["processes"].get(name, {}).get("rss", 0))
    print("分钟 | " + " | ".join(f"{name} 内存/匿名/句柄" for name in names) + " | 容器内存 | 数据库连接 | 数据库 | 日志 | 临时 | 轮次 | 请求 | 出错")
    for row in marks:
        cells = [f"{row['processes'].get(name, {}).get('rss', 0) / 1024:.0f}M/{row['processes'].get(name, {}).get('anon', 0) / 1024:.0f}M/{row['processes'].get(name, {}).get('fds', 0)}" for name in names]
        print(f"{row['minutes']:.0f} | " + " | ".join(cells) + f" | {(row['cgroup'] or 0) / (1 << 20):.0f}M | {row['connections']} | "
              f"{row['database'] / (1 << 20):.1f}M | {row['logs'][0] / (1 << 20):.1f}M | {row['temp'][0] / (1 << 20):.1f}M/{row['temp'][1]} | {row['rounds']} | {row['requests']} | {row['errors']}")
    print("表行数：", "；".join(f"{name} {rows[0]['rows'].get(name, 0)}→{count}" for name, count in rows[-1]["rows"].items()))


def main():
    if "--summary" in sys.argv:
        summary(sys.argv[-1])
        return 0
    image, hours, target = sys.argv[1], float(sys.argv[2]), Path(sys.argv[3])
    stack = Stack(image, subnet=os.environ.get("ACCEPTANCE_SUBNET", "11.111.0.0/24"), keep="--keep" in sys.argv)
    report = Report()

    def work():
        stack.prepare()
        report.note(f"从启动到就绪 {stack.create()} 秒")
        flow.initialize(stack, report)
        flow.configure(stack, report)
        stack.stand("auto", seconds=5)
        load, began = Load(stack), time.time()
        threads = [threading.Thread(target=target, daemon=True) for target in (load.series, load.browse)]
        for thread in threads:
            thread.start()
        with target.open("w") as out:
            while time.time() - began < hours * 3600:
                try:
                    row = sample(stack, began, load.work)
                except Exception as error:  # noqa: BLE001 某一次读数失败不影响后面的
                    row = {"minutes": round((time.time() - began) / 60, 1), "failed": str(error)[:300]}
                out.write(json.dumps({**row, "reasons": load.reasons}, ensure_ascii=False) + "\n")
                out.flush()
                load.reasons = []
                time.sleep(max(0, 60 - (time.time() - began) % 60))
        load.stopping.set()
        for thread in threads:
            thread.join(90)
        report.equal("后台消息都投递了", "0", stack.value("SELECT count(*) FROM outboxmessage WHERE status IN ('failed', 'dead')"))
        report.equal("停止时正常退出", "0", stack.stop()[0])
        summary(target)

    return main_guard(stack, report, work)


if __name__ == "__main__":
    sys.exit(main())
