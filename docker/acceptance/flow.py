"""主流程：首次建立管理员、登录、改设置 → 搜索 → 下载 → 整理 → 通知媒体库 → 发消息，经页面用的接口操作。

每个函数都假定前面的已经做过；`docker/acceptance/run.py` 按场景组合它们。
"""

import json
import time
import urllib.parse

from stack import ADMIN, API_KEY, COOKIE, PASSWORD, SECRETS, TELEGRAM_TOKEN

SHOW, MOVIE = "长夜列车", "远山灯火"
FIRST = "Night.Train.S01E01.2023.1080p.WEB-DL.H264-GRP1"
SECOND = "Night.Train.S01E02.2023.1080p.WEB-DL.H264-GRP1"
FILM = "Distant.Lights.2022.1080p.BluRay.x264-GRP2"
SWITCHES = ["资源下载", "整理入库", "订阅", "站点", "媒体服务器", "手动处理", "插件", "其它"]
QB = {"name": "qb", "type": "qbittorrent", "default": True, "enabled": True, "path_mapping": [],
      "config": {"host": "http://qb.acceptance.test", "username": "admin", "password": "qb-test-password"}}
EMBY = {"name": "家里", "type": "emby", "enabled": True, "sync_libraries": ["all"],
        "config": {"host": "http://emby.acceptance.test", "apikey": "emby-test-api-key-0000", "username": "", "play_host": ""}}
TELEGRAM = {"id": "tg-1", "name": "电报", "type": "telegram", "enabled": True, "switchs": SWITCHES,
            "config": {"TELEGRAM_TOKEN": TELEGRAM_TOKEN, "TELEGRAM_CHAT_ID": "chat-admin"}}


def directory(name, kind, folder, **changes):
    return {"name": name, "priority": 0, "storage": "local", "library_storage": "local", "media_type": kind, "media_category": "",
            "download_path": f"/media/downloads/{folder}", "library_path": f"/media/library/{kind}", "monitor_type": "downloader",
            "monitor_mode": "fast", "download_type_folder": False, "download_category_folder": False, "library_type_folder": False,
            "library_category_folder": False, "transfer_type": "link", "overwrite_mode": "latest", "renaming": True,
            "scraping": True, "notify": True, **changes}


DIRECTORIES = [directory("电视剧", "电视剧", "tv"), directory("电影", "电影", "movie", priority=1)]


def quoted(text):
    return urllib.parse.quote(text, safe="")


def initialize(stack, report):
    """首次建立管理员并登录；第二次建立被拒绝。"""
    report.section("首次建立管理员与登录")
    report.equal("还没有管理员", False, stack.get("/login/initialization", token="")["initialized"])
    form = {"username": ADMIN, "password": PASSWORD, "confirm_password": PASSWORD, "api_key": API_KEY}
    stack.post("/login/initialization", form, token="")
    again = stack.http("POST", "/login/initialization", {**form, "username": "other"}, token="")
    report.check("不能再次建立管理员", not (again.status == 200 and again.json()["success"]), again.text[:200])
    stack.token = stack.login()
    report.equal("登录后的身份", (ADMIN, True), tuple(stack.get("/user/current")[key] for key in ("name", "is_superuser")))
    report.equal("没有凭据时拒绝", 401, stack.http("GET", "/user/current", token="").status)


def configure(stack, report, directories=None):
    """接上下载器、媒体服务器、通知渠道与站点，建目录与规则；各自的“测试”都成功。"""
    report.section("设置")
    stack.post("/system/env", {"TMDB_API_KEY": "0" * 32})
    stack.post("/system/setting/Downloaders", [QB])
    stack.post("/system/setting/MediaServers", [EMBY])
    stack.post("/system/setting/Directories", directories or DIRECTORIES)
    saved = stack.post("/notification/config", [TELEGRAM])
    report.check("保存渠道的响应不带凭据", TELEGRAM_TOKEN not in json.dumps(saved), "响应里有机器人令牌")
    # 认证在启动后由辅助进程在后台完成，登录应答里的等级随之变为 2
    stack.wait("站点认证", lambda: stack.login() and stack.level >= 2, 60)
    for number, host in enumerate(("pt-one.test", "pt-two.test"), 1):
        stack.post("/site/", {"url": f"https://{host}/", "cookie": COOKIE, "pri": number, "is_active": True, "ua": "acceptance",
                              "rss": f"https://{host}/torrentrss.php"})
    sites = stack.get("/site/")
    report.equal("站点", ["甲站", "乙站"], [site["name"] for site in sites])
    for key in ("IndexerSites", "RssSites"):
        stack.post(f"/system/setting/{key}", [site["id"] for site in sites])
    for site in sites:
        tested = stack.http("GET", f"/site/test/{site['id']}").json()
        report.check(f"测试站点 {site['name']}", tested["success"], tested["message"])
    for module in ("QbittorrentModule", "EmbyModule", "TelegramModule", "TheMovieDbModule", "PostgreSQLModule"):
        tested = stack.http("GET", f"/system/moduletest/{module}").json()
        report.check(f"测试 {module}", tested["success"], tested["message"])
    kept = {item["name"]: item for item in stack.get("/system/setting/Directories")["value"]}
    report.equal("目录设置读回来不变", {item["name"]: item["library_path"] for item in directories or DIRECTORIES},
                 {name: item["library_path"] for name, item in kept.items()})


def solver(stack, report):
    """站点开着「用 FlareSolverr 打开」：没有填地址时说明原因、不改用普通请求；填了就经 FlareSolverr 打开。"""
    report.section("用 FlareSolverr 打开站点")
    site = next(site for site in stack.get("/site/") if site["name"] == "乙站")

    def visits():
        return len(stack.stand("requests", contains="pt-two.test")["requests"])

    def settle():
        """保存站点会在后台刷新一次站点数据与图标，等它们过去再清空记录。"""
        stack.wait("后台的站点刷新结束", lambda: visits() == (time.sleep(2) or visits()), 60)

    def tested():
        settle()
        stack.stand("requests", clear=True)
        found = stack.http("GET", f"/site/test/{site['id']}").json()
        direct = [row for row in stack.stand("requests")["requests"] if row[1] == "pt-two.test"]
        return found["success"], found["message"], direct

    stack.put("/site/", {**site, "render": 1})
    success, message, direct = tested()
    report.check("没有填地址时说明原因", not success and "没有配置 FlareSolverr" in message, message)
    report.equal("没有改用普通请求", [], direct)
    stack.post("/system/env", {"FLARESOLVERR_URL": "http://solver.acceptance.test"})
    success, message, direct = tested()
    report.check("填了地址就能打开", success, message)
    report.equal("只有 FlareSolverr 访问了站点", ([], ["https://pt-two.test/"]), (direct, stack.stand("state")["solved"]))
    stack.put("/site/", site)
    success, message, direct = tested()
    report.check("关掉开关后直接打开", success and direct, message)


def publish(stack, name, title, **options):
    return stack.stand("publish", name=name, title=title, **options)["hash"]


def search(stack, keyword):
    return stack.get(f"/search/title?keyword={quoted(keyword)}")


def download(stack, result, media=None, **extra):
    """像页面一样把搜索结果原样交回去下载。"""
    body = {"torrent_in": result["torrent_info"], "downloader": None, "save_path": None, **extra}
    if media:
        body["media_in"] = media
    return stack.http("POST", "/download/" if media else "/download/add", body)


def pick(results, name):
    return next(item for item in results if item["torrent_info"]["title"] == name)


def finish_and_transfer(stack, count, what="整理完成"):
    """下载完成 → 执行“下载文件整理”，等到成功的整理记录有 `count` 条。"""
    stack.stand("finish")
    stack.job("transfer")
    return stack.wait(what, lambda: int(stack.value("SELECT count(*) FROM transferhistory WHERE status")) >= count, 90)


def hard_linked(stack, source, target):
    return (stack.media / source).stat().st_ino == (stack.media / target).stat().st_ino


def main_flow(stack, report):
    """搜索 → 下载 → 完成 → 整理（硬链接、命名、NFO 与图片）→ 媒体库刷新 → 通知。"""
    report.section("搜索与下载")
    first = publish(stack, FIRST, f"{SHOW} 第1集", size=3 << 20)
    film = publish(stack, FILM, MOVIE, site="pt-two.test", category=401)
    media = next(item for item in stack.get(f"/media/search?title={quoted(SHOW)}") if item["title"] == SHOW)
    results = stack.get(f"/search/media/{media['media_id']}?media_source={media['media_source']}&mtype={quoted('电视剧')}&title="
                        f"{quoted(SHOW)}&season=1")
    report.equal("按媒体搜索到资源", [FIRST], [item["torrent_info"]["title"] for item in results])
    chosen = pick(results, FIRST)
    report.check("搜索结果里没有站点密钥", "passkey-000000" not in json.dumps(results), "下载地址带着密钥")
    report.check("添加剧集下载", download(stack, chosen, chosen["media_info"] or media).data is not None)
    found = pick(search(stack, MOVIE), FILM)
    added = download(stack, found)
    report.check("不带媒体信息添加电影下载", added.json()["success"], added.text[:300])
    state = stack.stand("state")
    tasks = {task["hash"]: task for task in state["tasks"]}
    report.equal("下载器收到两个任务", {first, film}, set(tasks))
    report.equal("保存目录按类型选择", ("/media/downloads/tv", "/media/downloads/movie"),
                 (tasks[first]["save_path"], tasks[film]["save_path"]) if len(tasks) == 2 else None)
    report.equal("下载历史", 2, int(stack.value("SELECT count(*) FROM downloadhistory")))
    listed = stack.get("/download/")
    report.equal("下载中的任务有识别结果", {SHOW, MOVIE}, {item["media"]["title"] for item in listed if item.get("media")})

    report.section("整理入库")
    stack.stand("finish", hash=first)
    finish_and_transfer(stack, 2)
    episode = "电视剧/长夜列车 (2023)/Season 1/长夜列车 - S01E01 - 第 1 集.mkv"
    movie = "电影/远山灯火 (2022)/远山灯火 (2022) - 1080p.mkv"
    expected = {episode, movie, episode.replace(".mkv", ".nfo"), "电视剧/长夜列车 (2023)/tvshow.nfo",
                "电视剧/长夜列车 (2023)/Season 1/season.nfo"}
    stack.wait("刮削文件写完", lambda: expected <= set(stack.files()) and any("poster" in name for name in stack.files() if "电影" in name), 60)
    files = stack.files()
    report.note("媒体库：" + "；".join(files))
    report.check("剧集是硬链接", hard_linked(stack, f"downloads/tv/{FIRST}.mkv", f"library/{episode}"), "不是同一个文件")
    report.check("电影是硬链接", hard_linked(stack, f"downloads/movie/{FILM}.mkv", f"library/{movie}"), "不是同一个文件")
    report.check("没有残留的临时文件", not [name for name in files if name.rsplit("/", 1)[1].startswith(".") or name.endswith((".tmp", ".part", ".!qB"))], files)
    owner = (stack.media / "library" / episode).stat()
    folder = (stack.media / "library" / episode).parent.stat()
    report.equal("新建目录归运行用户、权限按 UMASK", (12345, 12346, "755"), (folder.st_uid, folder.st_gid, oct(folder.st_mode)[-3:]))
    report.equal("文件大小", 3 << 20, owner.st_size)
    # 核心流程不通知媒体服务器刷新（与 Python 版相同），靠媒体服务器自己监视目录；这里核对能不能查到新入库的内容
    stack.job("mediaserver_sync")
    stack.wait("媒体库同步", lambda: int(stack.value("SELECT count(*) FROM mediaserveritem")) == 2, 60)
    report.note(f"整理后主程序发给媒体服务器的刷新请求：{len(stack.stand('state')['edits'])} 次")
    # 同一部作品的入库消息静默 3 分钟后合并发送
    def imported():
        rows = [row for row in stack.stand("state")["sent"] if "入库" in row["text"]]
        return rows if all(any(name in row["text"] for row in rows) for name in (SHOW, MOVIE)) else None

    sent = stack.wait("入库消息", imported, 240)
    text = "\n".join(row["text"] for row in stack.stand("state")["sent"])
    report.check("消息发给管理员", all(row["target"] == "chat-admin" for row in sent), sent)
    report.check("下载与入库都发了消息", all(name in text for name in (SHOW, MOVIE)) and "下载" in text, text[:600])
    # 刚做完的整理会再跑一轮收尾，结束后不应再处理同一个任务
    stack.job("transfer")
    report.equal("再次执行不重复整理", 2, int(stack.value("SELECT count(*) FROM transferhistory")))
    tags = {task["hash"]: task["tags"] for task in stack.stand("state")["tasks"]}
    report.check("下载器里标为已整理", all("已整理" in found for found in tags.values()), tags)
    report.equal("没有失败的后台消息", "0", stack.value("SELECT count(*) FROM outboxmessage WHERE status IN ('failed', 'dead')"))


def existing(stack, report):
    """媒体库里已有的不再下载；同一个种子重复提交不会加第二个任务。"""
    report.section("已有的不重复下载")
    media = next(item for item in stack.get(f"/media/search?title={quoted(SHOW)}") if item["title"] == SHOW)
    missing = stack.http("POST", "/mediaserver/notexists", media).data
    episodes = [item.get("episodes") for season in (missing if isinstance(missing, list) else [missing]) for item in [season]]
    report.note(f"缺少：{json.dumps(missing, ensure_ascii=False)[:300]}")
    report.check("只缺第 2 集", episodes == [[2]], episodes)
    before = len(stack.stand("state")["added"])
    found = pick(search(stack, SHOW), FIRST)
    again = download(stack, found, media)
    after = stack.stand("state")
    report.equal("下载器里没有新增任务", 2, len(after["tasks"]))
    report.note(f"重复添加的答复：{again.status} {again.text[:200]}；下载器又收到 {len(after['added']) - before} 次添加")


def secrets(stack, report):
    """日志、数据库备份之外的记录里没有口令与密钥。"""
    report.section("凭据")
    logs = stack.logs()
    report.equal("容器日志里没有口令与密钥", [], [secret for secret in SECRETS if secret in logs])
    names = [path for path in (stack.config / "logs").rglob("*") if path.is_file()]
    report.equal("日志文件里没有口令与密钥", [], [f"{path.name}:{secret}" for path in names for secret in SECRETS
                                       if secret in path.read_text(errors="replace")])
    # 还没有投递的消息要用到下载地址，投递完就去掉
    stack.wait("后台消息投递完", lambda: stack.value("SELECT count(*) FROM outboxmessage WHERE status <> 'completed'") == "0", 100)
    for table in ("outboxmessage", "transferhistory", "downloadhistory", "message", "subscriptionsearchtask", "searchsession"):
        rows = stack.value(f"SELECT coalesce(string_agg(row_to_json(t)::text, ','), '') FROM {table} t") or ""
        report.equal(f"{table} 里没有站点密钥", [], [secret for secret in ("passkey-000000", "cookie-000000") if secret in rows])
