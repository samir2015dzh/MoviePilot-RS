"""订阅：新增后自动搜索、定时刷新、自动下载、整理、订阅完成，以及洗版。假定主流程已经跑过（第 1 集与电影在库里）。"""

from concurrent.futures import ThreadPoolExecutor

import flow

AIRING = "星港日志"
SECOND, AIR_FIRST, AIR_SECOND = flow.SECOND, "Harbor.Log.S01E01.2026.1080p.WEB-DL.H264-GRP1", "Harbor.Log.S01E02.2026.1080p.WEB-DL.H264-GRP1"
BETTER = "Distant.Lights.2022.2160p.BluRay.x265-GRP2"
#: 等自动搜索开始的时间：新订阅先留一分钟给用户改设置（与 Python 版相同）
SEARCH = 150


def subscribe(stack, name, year, kind, media_id, season=None, **extra):
    body = {"name": name, "year": year, "type": kind, "media_source": "themoviedb", "media_id": str(media_id), "season": season,
            "best_version": 0, **extra}
    return stack.http("POST", "/subscribe/", body)


def tasks(stack, name):
    return [task for task in stack.stand("state")["tasks"] if name in task["name"]]


def downloads(stack, what, name, seconds=SEARCH, count=1):
    """等下载器里出现 `count` 个名字含 `name` 的任务。"""
    return stack.wait(what, lambda: len(tasks(stack, name)) >= count and tasks(stack, name), seconds, 1)


def transferred(stack, title, count):
    query = f"SELECT count(*) FROM transferhistory WHERE status AND title = '{title}'"

    def done():
        stack.job("transfer")
        return int(stack.value(query)) >= count

    stack.stand("finish")
    return stack.wait(f"{title} 整理 {count} 次", done, 90, 3)


def refresh(stack):
    stack.job("subscribe_refresh")


def run(stack, report):
    report.section("订阅：新增后自动搜索并完成")
    show = flow.SHOW
    with ThreadPoolExecutor(6) as pool:
        replies = list(pool.map(lambda _: subscribe(stack, show, "2023", "电视剧", 202, 1), range(6)))
    report.note(f"同时提交 6 次：{sorted({(reply.status, reply.text[:90]) for reply in replies})}")
    report.equal("只建了一条订阅", "1", stack.value(f"SELECT count(*) FROM subscribe WHERE name = '{show}'"))
    flow.publish(stack, SECOND, f"{show} 第2集", size=2 << 20)
    downloads(stack, "自动搜索到第 2 集并下载", SECOND)
    report.equal("第 1 集没有再下载", 1, len(tasks(stack, flow.FIRST)))
    transferred(stack, show, 2)
    stack.wait("订阅完成", lambda: stack.value(f"SELECT count(*) FROM subscribe WHERE name = '{show}'") == "0", 60)
    report.equal("完成后转入历史", "1", stack.value(f"SELECT count(*) FROM subscribehistory WHERE name = '{show}'"))
    report.check("第 2 集入库", any("S01E02" in name and name.endswith(".mkv") for name in stack.files()), stack.files())
    stack.wait("订阅完成的消息", lambda: [row for row in stack.stand("state")["sent"] if "完成订阅" in row["text"] and show in row["text"]], 60)
    report.check("发了订阅完成的消息", True)

    report.section("订阅：在播剧集靠定时刷新")
    subscribe(stack, AIRING, "2026", "电视剧", 203, 1).data
    stack.wait("第一次搜索结束", lambda: stack.value(f"SELECT state FROM subscribe WHERE name = '{AIRING}'") == "R", SEARCH, 1)
    flow.publish(stack, AIR_FIRST, f"{AIRING} 第1集")
    refresh(stack)
    downloads(stack, "刷新后下载第 1 集", AIR_FIRST, 60)
    for _ in range(3):
        refresh(stack)
    report.equal("连续刷新不重复下载", 1, len(tasks(stack, AIR_FIRST)))
    transferred(stack, AIRING, 1)
    flow.publish(stack, AIR_SECOND, f"{AIRING} 第2集", site="pt-two.test")
    refresh(stack)
    downloads(stack, "刷新后下载第 2 集", AIR_SECOND, 60)
    transferred(stack, AIRING, 2)
    lack = f"SELECT lack_episode, state FROM subscribe WHERE name = '{AIRING}'"
    stack.wait("订阅进度更新", lambda: stack.sql(lack) == [["6", "R"]], 60)
    report.equal("还缺 6 集、继续订阅", [["6", "R"]], stack.sql(lack))
    added = len(stack.stand("state")["added"])
    refresh(stack)
    subid = stack.value(f"SELECT id FROM subscribe WHERE name = '{AIRING}'")
    with ThreadPoolExecutor(4) as pool:
        codes = {reply.status for reply in pool.map(lambda _: stack.http("GET", f"/subscribe/search/{subid}"), range(4))}
    report.equal("连点 4 次搜索都受理", {200}, codes)
    stack.wait("搜索任务做完", lambda: stack.value(
        "SELECT count(*) FROM subscriptionsearchtask WHERE state IN ('queued', 'running')") == "0", SEARCH, 1)
    report.equal("已有的集不再提交给下载器", added, len(stack.stand("state")["added"]))

    report.section("洗版")
    movie = flow.MOVIE
    stack.post("/system/setting/UserFilterRuleGroups", [{"name": "画质", "rule_string": " 4K > 1080P ", "media_type": "", "category": ""}])
    subscribe(stack, movie, "2022", "电影", 301, best_version=1, filter_groups=["画质"]).data
    old = f"电影/{movie} (2022)/{movie} (2022) - 1080p.mkv"
    report.check("洗版前库里是 1080p", old in stack.files(), stack.files())
    flow.publish(stack, BETTER, f"{movie} 4K", site="pt-two.test", category=401, size=5 << 20)
    downloads(stack, "洗版找到更好的版本并下载", BETTER)
    report.equal("已有的 1080p 不再下载", 1, len(tasks(stack, flow.FILM)))
    transferred(stack, movie, 2)
    stack.wait("洗版订阅完成", lambda: stack.value(f"SELECT count(*) FROM subscribe WHERE name = '{movie}'") == "0", 60)
    report.note("洗版后电影目录：" + "；".join(name for name in stack.files() if movie in name))
    report.check("4K 版本入库", any("2160p" in name and name.endswith(".mkv") for name in stack.files()), stack.files())
