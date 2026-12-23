"""在四个时刻用 `docker kill` 与 `docker stop` 各停一次，再启动同一个容器：事情不丢、不重复做，磁盘上没有半个文件。

四个时刻：下载已经提交给下载器但还没有得到答复、整理复制到一半、后台消息正在投递、订阅搜索排着队。
"""

import threading
import time

import flow
from stack import TELEGRAM_TOKEN, Failed

BIG = 5 << 29
#: 搜索任务的租约 15 分钟：被杀的进程没有机会交还，新进程等它过期再接手
LEASE = 16 * 60
ENDS = ("kill", "stop")
SEND = [f"/bot{TELEGRAM_TOKEN}/{method}" for method in ("sendMessage", "sendPhoto")]
WORDS = {"kill": ("断电", "Blackout"), "stop": ("停机", "Shutdown")}


def show(stack, number, english, name, episodes=1):
    stack.stand("show", id=number, name=name, english=english, year=2024, episodes=episodes)
    return f"{english.replace(' ', '.')}.S01E01.2024.1080p.WEB-DL.H264-GRP1"


def end(stack, report, how):
    if how == "kill":
        stack.kill()
    else:
        report.note("docker stop：退出码 {}，用时 {} 秒".format(*stack.stop()))


def again(stack, report):
    report.note(f"再次启动到就绪 {stack.start()} 秒")
    stack.token = stack.login()


def tasks(stack, name):
    return [task for task in stack.stand("state")["tasks"] if name in task["name"]]


def background(action):
    """在后台发出请求；主程序会在应答前被停掉，连接出错属于预期。"""
    result = {}

    def work():
        try:
            reply = action()
            result["reply"] = f"{reply.status} {reply.text[:200]}"
        except Exception as error:  # noqa: BLE001
            result["reply"] = type(error).__name__

    thread = threading.Thread(target=work, daemon=True)
    thread.start()
    return thread, result


def submitting(stack, report, how):
    report.section(f"提交下载时 docker {how}")
    name, english = f"{WORDS[how][0]}提交录", f"{WORDS[how][1]} Submit"
    release = show(stack, 7100 + ENDS.index(how), english, name)
    flow.publish(stack, release, f"{name} 第1集")
    media = next(item for item in stack.get(f"/media/search?title={flow.quoted(name)}") if item["title"] == name)
    found = flow.pick(flow.search(stack, release.split(".S01")[0].replace(".", " ")), release)
    # 下载器已经收下，答复还没有送到
    stack.stand("gate", path="/api/v2/torrents/add", after=True)
    thread, result = background(lambda: flow.download(stack, found, media))
    if not stack.stand("wait-gate", path="/api/v2/torrents/add", seconds=60)["arrived"]:
        raise Failed("提交没有走到下载器")
    end(stack, report, how)
    stack.stand("open", path="/api/v2/torrents/add")
    thread.join(30)
    report.note(f"被打断的请求得到：{result.get('reply')}")
    report.equal("下载器里有这个任务", 1, len(tasks(stack, release)))
    again(stack, report)
    history = f"SELECT count(*) FROM downloadhistory WHERE title = '{name}'"
    try:
        stack.wait("补上下载记录", lambda: stack.value(history) == "1", 150, 2)
        report.check("重新启动后自己补上了下载记录", True)
    except Failed:
        report.note("重新启动后 150 秒内没有自己补上下载记录")
    # 重启之后搜索结果里的下载地址不再有效，用户要重新搜索
    stale = flow.download(stack, found, media)
    report.note(f"用重启前的搜索结果下载：{stale.status} {stale.text[:200]}")
    found = flow.pick(flow.search(stack, release.split(".S01")[0].replace(".", " ")), release)
    reply = flow.download(stack, found, media)
    report.note(f"重新搜索后再点一次下载：{reply.status} {reply.text[:200]}")
    report.equal("下载器里仍只有一个任务", 1, len(tasks(stack, release)))
    report.equal("下载记录只有一条", "1", stack.value(history))
    flow.finish_and_transfer(stack, 1 + int(stack.value("SELECT count(*) FROM transferhistory WHERE status")))
    report.equal("下载完成后照常入库一次", "1", stack.value(f"SELECT count(*) FROM transferhistory WHERE status AND title = '{name}'"))


def copying(stack, report, how):
    report.section(f"整理复制到一半时 docker {how}")
    name, english = f"{WORDS[how][0]}复制录", f"{WORDS[how][1]} Copy"
    release = show(stack, 7200 + ENDS.index(how), english, name)
    stack.post("/system/setting/Directories", [{**item, "transfer_type": "copy"} for item in flow.DIRECTORIES])
    flow.publish(stack, release, f"{name} 第1集", size=BIG)
    media = next(item for item in stack.get(f"/media/search?title={flow.quoted(name)}") if item["title"] == name)
    flow.download(stack, flow.pick(flow.search(stack, release.split(".S01")[0].replace(".", " ")), release), media).data  # noqa: B018
    stack.stand("finish")
    root = stack.media / "library/电视剧"

    def partial():
        return [(path.name, path.stat().st_size) for path in root.rglob("*") if name in str(path) and path.is_file() and path.stat().st_size > 1 << 22]

    thread, _ = background(lambda: stack.http("GET", "/system/runscheduler?jobid=transfer", timeout=300))
    found = stack.wait("开始复制", partial, 60, 0.02)
    end(stack, report, how)
    left = partial()
    report.note(f"停下前看到 {found}，停下后 {left}，完整大小 {BIG}")
    halfway = bool(left) and left[0][1] < BIG
    if how == "kill":
        report.check("确实停在复制途中", halfway or (left and "mp" in left[0][0].lower()), left)
    thread.join(30)
    again(stack, report)
    done = f"SELECT count(*) FROM transferhistory WHERE status AND title = '{name}'"

    def transferred():
        stack.job("transfer")
        return stack.value(done) != "0"

    stack.wait("重新启动后整理完成", transferred, 240, 3)
    time.sleep(3)
    target = next(path for path in root.rglob("*.mkv") if name in str(path))
    source = stack.media / "downloads/tv" / f"{release}.mkv"
    report.equal("文件完整", (BIG, source.open("rb").read(1 << 20)), (target.stat().st_size, target.open("rb").read(1 << 20)))
    report.equal("整理成功的记录只有一条", "1", stack.value(done))
    folder = [str(path.relative_to(root)) for path in root.rglob("*") if name in str(path) and path.is_file()]
    report.check("没有残留的临时文件", all(path.endswith((".mkv", ".nfo", ".png", ".jpg")) and not path.rsplit("/", 1)[-1].startswith(".") for path in folder)
                 and sum(path.endswith(".mkv") for path in folder) == 1, folder)
    report.equal("没有失败的整理记录", "0", stack.value(f"SELECT count(*) FROM transferhistory WHERE NOT status AND title = '{name}'"))
    for path in (source, target):
        path.unlink()
    stack.post("/system/setting/Directories", flow.DIRECTORIES)


def delivering(stack, report, how, accepted):
    report.section(f"消息投递中 docker {how}（渠道{'已经收下，答复没送到' if accepted else '还没有收到'}）")
    name, english = f"{WORDS[how][0]}消息{'后' if accepted else '前'}录", f"{WORDS[how][1]} Notice {'After' if accepted else 'Before'}"
    show(stack, 7300 + 2 * ENDS.index(how) + accepted, english, name)
    # 前面场景的通知先发完，停住的才是这一条
    stack.wait("前面的消息投递完", lambda: stack.value("SELECT count(*) FROM outboxmessage WHERE status <> 'completed'") == "0", 200, 1)
    for path in SEND:
        stack.stand("gate", path=path, after=accepted)
    # 订阅的通知当场发送，渠道不答复时请求也不返回
    thread, _ = background(lambda: stack.http("POST", "/subscribe/", {
        "name": name, "year": "2024", "type": "电视剧", "season": 1, "media_source": "themoviedb",
        "media_id": str(7300 + 2 * ENDS.index(how) + accepted), "best_version": 0}))
    stack.wait("开始投递", lambda: any(stack.stand("wait-gate", path=path, seconds=0.2)["arrived"] for path in SEND), 90, 0.2)

    def sent():
        return [row for row in stack.stand("state")["sent"] if name in row["text"] and "订阅" in row["text"]]

    waiting = stack.sql("SELECT topic, status FROM outboxmessage WHERE status <> 'completed'")
    end(stack, report, how)
    for path in SEND:
        stack.stand("open", path=path, drop=not accepted)
    thread.join(30)
    report.note(f"停下时未完成的后台消息：{waiting}")

    before = len(sent())
    again(stack, report)
    try:
        stack.wait("消息送到", lambda: len(sent()) > (before if accepted else 0), 200, 1)
    except Failed:
        pass
    stack.wait("后台消息投递完", lambda: stack.value("SELECT count(*) FROM outboxmessage WHERE status <> 'completed'") == "0", 200, 1)
    if accepted:
        # 停机等在途请求的 60 秒里，渠道的代码会在读超时后自己重试，与 Python 版相同
        time.sleep(35)
        report.note(f"渠道在停下前收到 {before} 次，重新启动后又收到 {len(sent()) - before} 次")
        report.check("停下前已经收下", before >= 1, sent())
        report.equal("没有得到答复，重新启动后补发一次，不再多发", 1, len(sent()) - before)
    else:
        report.equal("消息送到且只有一次", 1, len(sent()))
    for (subid,) in stack.sql(f"SELECT id FROM subscribe WHERE name = '{name}'"):
        stack.delete(f"/subscribe/{subid}")


def searching(stack, report, how):
    report.section(f"订阅搜索排队时 docker {how}")
    names = []
    for index, (word, extra) in enumerate((("Alpha", "甲"), ("Beta", "乙"), ("Gamma", "丙"))):
        number, name = 7400 + 10 * ENDS.index(how) + index, f"{WORDS[how][0]}排队{extra}录"
        release = show(stack, number, f"{WORDS[how][1]} Queue {word}", name)
        names.append((name, release))
        flow.publish(stack, release, f"{name} 第1集")
    stack.stand("gate", path="/torrents.php", after=True)
    for index, (name, _) in enumerate(names):
        stack.post("/subscribe/", {"name": name, "year": "2024", "type": "电视剧", "season": 1, "media_source": "themoviedb",
                                   "media_id": str(7400 + 10 * ENDS.index(how) + index), "best_version": 0})
    stack.wait("第一次搜索到达站点", lambda: stack.stand("wait-gate", path="/torrents.php", seconds=5)["arrived"], 120)
    report.note(f"停下时的队列：{stack.sql('SELECT state, count(*) FROM subscriptionsearchtask GROUP BY 1')}")
    end(stack, report, how)
    stack.stand("open", path="/torrents.php")
    report.note(f"停下后的队列：{stack.sql('SELECT state, count(*) FROM subscriptionsearchtask GROUP BY 1')}")
    again(stack, report)
    began = time.time()

    def downloaded():
        return all(tasks(stack, release) for _, release in names)

    stack.wait("三个订阅都搜索并下载", downloaded, LEASE + 180 if how == "kill" else 180, 2)
    report.note(f"重新启动后 {time.time() - began:.0f} 秒三个都已下载")
    report.equal("每个只下载一次", [1, 1, 1], [len(tasks(stack, release)) for _, release in names])
    added = [row["name"] for row in stack.stand("state")["added"]]
    report.equal("没有重复提交给下载器", [1, 1, 1], [added.count(release) for _, release in names])
    stack.stand("finish")

    def completed():
        stack.job("transfer")
        return stack.value(f"SELECT count(*) FROM subscribe WHERE name LIKE '{WORDS[how][0]}排队%'") == "0"

    stack.wait("三个订阅都完成", completed, 180, 3)
    report.equal("各入库一次", "3", stack.value(f"SELECT count(*) FROM transferhistory WHERE status AND title LIKE '{WORDS[how][0]}排队%'"))


def run(stack, report):
    for how in ENDS:
        submitting(stack, report, how)
        copying(stack, report, how)
        delivering(stack, report, how, accepted=False)
        delivering(stack, report, how, accepted=True)
        searching(stack, report, how)
    report.equal("没有失败的后台消息", "0", stack.value("SELECT count(*) FROM outboxmessage WHERE status IN ('failed', 'dead')"))
