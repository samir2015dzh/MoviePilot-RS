"""内置插件：九个都启用，看各自收到事件并做了该做的事。假定主流程已经跑过（第 1 集在库里）。"""

import json

import flow
import subscription
from stack import BROWSER, SITE_PASSWORD, Failed

#: 每个插件的标识与保存的设置；“立即运行一次”的打开它，不等定时
SETTINGS = {
    "AutoSignIn": {"enabled": True, "notify": True, "rich_notify": True, "cron": "", "onlyonce": True, "clean": False, "queue_cnt": 5,
                   "sign_sites": ["all"], "login_sites": ["all"], "retry_keyword": "错误|失败"},
    "SiteStatistic": {"enabled": True, "onlyonce": True, "dashboard_type": "all", "notify_type": "all"},
    "DownloadSiteTag": {"enabled": True, "onlyonce": False, "enabled_tag": True, "enabled_media_tag": True, "enabled_category": True,
                        "downloaders": ["qb"], "category_movie": "电影", "category_tv": "电视", "category_anime": "动漫",
                        "interval": "禁用", "site_prefix": "", "media_prefix": "", "tracker_mappings_str": ""},
    "SiteRefresh": {"enabled": True, "notify": True, "siteconf": f"pt-two.test|tester|{SITE_PASSWORD}"},
    "RemoteIdentifiers": {"enable": True, "onlyonce": True, "flitter": True, "cron": "30 4 * * *",
                          "file_urls": "https://hook.acceptance.test/words.txt"},
    "USyncIdentifiers": {"enabled": True, "onlyonce": False},
    "SubscribeGroup": {"enabled": True, "category": True, "clear": False, "clear_handle": False,
                       "update_details": ["资源质量", "分辨率", "站点"], "update_confs": "category:国产剧#effect:测试特效"},
    "EpisodeGroupMeta": {"enabled": True, "notify": True, "autorun": True, "ignorelock": False, "allowlist": "", "delay": 0,
                         "debounce_max": 1, "local_image_mode": "off"},
    "DownloaderHelper": {"enable": True, "enable_notify": True, "cron": "0/30 * * * *", "listen_download_event": True,
                         "listen_source_file_event": True, "site_name_priority": True, "tag_prefix": "站点/", "exclude_tags": "",
                         "qb_enable": True, "qb_enable_tagging": True, "qb_enable_seeding": True, "qb_enable_delete": False,
                         "enable_dashboard_widget": True, "enable_dashboard_speed_widget": True},
}
WORD = "Nite Train => Night Train"


def identifiers(stack):
    return (stack.get("/system/setting/CustomIdentifiers") or {}).get("value") or []


def run(stack, report, browser=None):
    report.section("内置插件：启用与设置")
    listed = {item["id"]: item for item in stack.get("/plugin/")}
    report.equal("列出九个内置插件", set(SETTINGS), set(listed))
    began = len(stack.stand("state")["sent"])
    if BROWSER:
        # 乙站的 Cookie 失效：签到发现后由站点自动更新用账号登录，换上新的
        second = next(site for site in stack.get("/site/") if site["name"] == "乙站")
        stack.put("/site/", {**second, "cookie": "uid=1; pass=expired"})
    for name, settings in SETTINGS.items():
        stack.post(f"/plugin/instance/{name}/enabled", {"enabled": True})
        model = stack.get(f"/plugin/form/{name}")["model"]
        stack.put(f"/plugin/{name}", {**model, **settings})
    states = {item["id"]: item["state"] for item in stack.get("/plugin/")}
    report.equal("都在运行", {name: True for name in SETTINGS}, states)
    for name, settings in SETTINGS.items():
        kept = stack.get(f"/plugin/{name}")
        changed = {key: (value, kept.get(key)) for key, value in settings.items() if key not in ("onlyonce",) and kept.get(key) != value}
        report.equal(f"{listed[name]['plugin_name']} 的设置保存后读回来不变", {}, changed)

    def sent(*words):
        return [row for row in stack.stand("state")["sent"][began:] if all(word in row["text"] for word in words)]

    report.section("内置插件：各自做的事")
    stack.wait("签到消息", lambda: sent("签到"), 120, 1)
    visited = {row[1] for row in stack.stand("requests", contains="attendance.php")["requests"]}
    report.equal("两个站点都签到", {"pt-one.test", "pt-two.test"}, visited)
    report.note("签到消息：" + sent("签到")[0]["text"][:200].replace("\n", " / "))
    if BROWSER:
        try:
            stack.wait("自动登录", lambda: sent("乙站", "Cookie已失效"), 180, 2)
        except Failed:
            pass
        report.check("站点自动更新：浏览器登录成功并通知", sent("乙站", "自动更新Cookie和Ua成功"), sent("Cookie已失效"))
        cookie = stack.value("SELECT cookie FROM site WHERE name = '乙站'")
        report.check("站点自动更新：换上了新的 Cookie", "pass=cookie-000000" in cookie, "Cookie 没有换")
        refreshed = stack.http("GET", f"/site/test/{second['id']}").json()
        report.check("站点自动更新：站点恢复可用", refreshed["success"], refreshed["message"])
    else:
        report.note("没有指定 ACCEPTANCE_BROWSER，跳过站点自动更新的登录")
    stack.wait("站点数据统计的消息", lambda: sent("上传量"), 120, 1)
    report.check("站点数据页有内容", "甲站" in json.dumps(stack.get("/plugin/page/SiteStatistic"), ensure_ascii=False), "页面里没有甲站")
    stack.wait("共享识别词写入", lambda: any("Harbour Log" in line for line in identifiers(stack)), 60, 1)
    report.check("共享识别词写入全局识别词", True)

    # 订阅自带的识别词 → 全局；二级分类规则 → 订阅的空字段
    created = subscription.subscribe(stack, flow.SHOW, "2023", "电视剧", 202, 1, custom_words=WORD).data["id"]
    stack.wait("订阅识别词同步到全局", lambda: WORD in identifiers(stack), 90, 1)
    stack.wait("按二级分类填充订阅", lambda: stack.value(f"SELECT effect FROM subscribe WHERE id = {created}") == "测试特效", 90, 1)
    report.check("订阅识别词同步、二级分类填充", True)
    stack.sql(f"UPDATE subscribe SET effect = NULL WHERE id = {created}")

    flow.publish(stack, flow.SECOND, f"{flow.SHOW} 第2集", size=2 << 20)
    subscription.downloads(stack, "订阅下载第 2 集", flow.SECOND)

    def tagged():
        task = subscription.tasks(stack, flow.SECOND)[0]
        return {"甲站", "站点/甲站", flow.SHOW} <= set(task["tags"]) and task["category"] == "电视"

    try:
        stack.wait("下载任务打上标签与分类", tagged, 90, 1)
    finally:
        task = subscription.tasks(stack, flow.SECOND)[0]
        report.note(f"任务的标签 {task['tags']}，分类 {task['category']!r}")
    report.check("站点标签、剧名标签、分类、助手标签都打上", True)
    # 第 2 集一下载订阅就完成了，填的内容在订阅历史里看
    filled = stack.wait("由种子填充订阅", lambda: [row for row in stack.sql(
        f"SELECT quality, resolution, sites::text FROM subscribehistory WHERE name = '{flow.SHOW}'") if row[1]], 90, 1)
    report.note(f"由种子填充：{filled}")
    subscription.transferred(stack, flow.SHOW, 2)
    stack.wait("订阅完成", lambda: stack.value(f"SELECT count(*) FROM subscribe WHERE id = {created}") == "0", 60)
    stack.wait("订阅完成后撤下它的识别词", lambda: WORD not in identifiers(stack), 90, 1)
    report.check("订阅完成后撤下它的识别词，共享的还在", any("Harbour Log" in line for line in identifiers(stack)), identifiers(stack))
    edits = stack.wait("剧集组改写媒体库", lambda: {row["path"].split("/Items/")[1] for row in stack.stand("state")["edits"] if "/e202" in row["path"]}, 180, 2)
    stack.wait("两集都改写并换图", lambda: {"e202-1-1", "e202-1-1/Images/Primary", "e202-1-2", "e202-1-2/Images/Primary"} <= {
        row["path"].split("/Items/")[-1] for row in stack.stand("state")["edits"]}, 60, 1)
    report.check("剧集组：两集改写并换图", True, edits)
    report.check("剧集组的通知", stack.wait("剧集组通知", lambda: sent("剧集组"), 60, 1))
    meta = stack.get("/plugin/dashboard/meta")
    report.note(f"仪表盘组件：{[(item.get('id'), item.get('key')) for item in meta]}")
    for item in meta:
        shown = stack.http("GET", f"/plugin/dashboard/{item['id']}/{item['key']}" if item.get("key") else f"/plugin/dashboard/{item['id']}")
        report.check(f"仪表盘组件 {item['id']} {item.get('key') or ''}", shown.status == 200 and shown.json() not in (None, {}), shown.text[:200])

    if browser:
        browser.widgets(stack, report)

    report.section("内置插件：重新启动与停用")
    stack.stop()
    stack.start()
    stack.token = stack.login()
    # 用到站点的插件等站点认证完成才加载，比就绪晚一两秒
    stack.wait("重新启动后九个都在运行", lambda: all(item["state"] for item in stack.get("/plugin/")), 30)
    report.check("重新启动后仍在运行", True)
    report.equal("“立即运行一次”已经复位", [False, False], [stack.get(f"/plugin/{name}").get("onlyonce") for name in ("AutoSignIn", "SiteStatistic")])
    for name in SETTINGS:
        stack.post(f"/plugin/instance/{name}/enabled", {"enabled": False})
    report.equal("停用后都不运行", {name: False for name in SETTINGS}, {item["id"]: item["state"] for item in stack.get("/plugin/")})
    report.equal("没有失败的后台消息", "0", stack.value("SELECT count(*) FROM outboxmessage WHERE status IN ('failed', 'dead')"))
