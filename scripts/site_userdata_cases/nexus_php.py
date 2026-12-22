"""通用 NexusPHP，含猫站、朋友、葡萄与解析模型回退。"""

GB = 1024 ** 3
OUT = '<a href="logout.php">退出</a>'
USER = '<a href="userdetails.php?id=12" class="User_Name"><b>tester</b></a>'
LIST = "getusertorrentlistajax.php?userid=12&type=seeding"
MAIL = "messages.php?action=viewmailbox&box=1&unread=yes"
SYSTEM = "messages.php?action=viewmailbox&box=-2&unread=yes"
METRIC = '<div><dt>{} <span>副标题</span></dt><dd>{}</dd></div>'


def home(body="", user=USER, tail=OUT):
    return f"<html><head><title>站点</title></head><body><div>{user} {body}</div>{tail}</body></html>"


def table(*rows, head="<tr><td>类型</td><td>标题</td><td>大小</td><td>在做种</td></tr>", cls="torrents", tail=""):
    body = "".join("<tr>" + "".join(f"<td>{c}</td>" for c in row) + "</tr>" for row in rows)
    return f'<html><body><table class="{cls}">{head}{body}</table>{tail}</body></html>'


def scenarios(h):
    php = h.site("NexusPhp")
    cases = []

    def case(name, index, *, site=None, detail="", seeding="", messages=True, **pages):
        routes = {"": index, "userdetails.php?id=12": detail, LIST: seeding, **pages.pop("more", {})}
        cases.append(h.case(name, site or php, routes, messages=messages))

    seeds = table(("电影", "A", "1.5 GB", "<b><a>12</a></b>"), ("剧集", "B", "700 <br>MB", "<b><a>1,024</a></b>"))
    traffic = "上传量: 1.5 TB 下载量: 512 GB 分享率: 3.001 做种 1 下载中 <b>3</b> 个"
    detail = ('<table><tr><td>加入日期</td><td>2020-01-02 03:04:05 (<span title="x">6年前</span>)</td></tr>'
              '<tr><td>等级</td><td><img title="(军官) Elite User"></td></tr>'
              '<tr><td>传送</td><td><table><tr><td><strong>上传量</strong>: 2 TB</td></tr></table></td></tr>'
              '<tr><td>魔力值</td><td>1,234.5</td></tr></table>')
    case("full", home(traffic), detail=detail, seeding=seeds)
    case("full_proxy", home(traffic), site=h.site("NexusPhp", proxy=1, ua=None), detail=detail, seeding=seeds)
    case("userdata_path", home(), site=h.site("NexusPhp", userdata_path="/my/index.php?x=1"), detail=detail,
         more={"my/index.php?x=1": home(traffic)})
    case("userdata_url", home(), site=h.site("NexusPhp", userdata_path="https://other.example/index.php"),
         more={"https://other.example/index.php": home(traffic), "https://other.example/userdetails.php?id=12": detail,
               "https://other.example/" + LIST: seeds})
    case("cspt_homepage", h.fixture("cspt_homepage.html"),
         more={"userdetails.php?id=xxxx": detail, "getusertorrentlistajax.php?userid=xxxx&type=seeding": seeds})
    depth = h.fixture("depthstudio_userdetails.html")
    for index, body in enumerate(["", "上传量: 1 GB", "下载量: 0 B 分享率: 0", "上传量: 0 B 下载量: 0 B 分享率: 0",
                                  "上传量: 1 GB 下载量: 2 GB 分享率: 0", "上传量: 1 GB 下载量: 2 GB 分享率: 0.5"]):
        case(f"depthstudio_{index}", home(body), detail=depth, seeding=seeds)

    # 登录与请求
    case("not_logged_in", home(tail=""))
    case("password_form", home('<input type="password">'))
    for status in (403, 404, 500, 503):
        case(f"http_{status}", h.html(home(traffic), status))
    case("no_response", h.FAIL)
    case("challenge", home("<title>Just a moment...</title>").replace("<title>站点</title>", ""))
    case("empty_page", "")
    case("bad_ua", home(traffic), site=h.site("NexusPhp", ua="UA\n1"))
    case("no_cookie", home(traffic), site=h.site("NexusPhp", cookie=None))
    case("public", home(user=""), site=h.site("NexusPhp", public=True))
    case("gbk", {"status": 200, "headers": {"content-type": "text/html; charset=gbk"},
                 "body_hex": home(traffic).encode("gbk").hex()}, detail=detail)
    case("unknown_schema", home(), site=h.site("没有的模型"))
    case("missing_schema", home(), site=h.site(None))
    case("detail_not_found", home(traffic), detail=h.html("x", 404), seeding=seeds)
    case("xml_declaration", '<?xml version="1.0" encoding="utf-8"?>' + home(traffic), detail=detail, seeding=seeds)
    case("xml_version_only", '<?xml version="1.0"?>' + home(traffic), detail=detail, seeding=seeds)

    # 用户入口
    for name, user in {
        "no_user": "", "userdetails_only": '<a href="userdetails.php">我</a>', "zero_id": '<a href="userdetails.php?id=0">我</a>',
        "plain_name": '<a href="userdetails.php?id=12">plain</a>', "leading_slash": '<a href="/userdetails.php?id=12"><b>a<i>b</i></b></a>',
        "strong_name": '<a href="userdetails.php?id=12">x</a><a href="userdetails.php?id=9"><strong>other</strong></a>',
        "text_id": '<a href="userdetails.php?id=a_b-c">名字</a>', "two_users": USER + '<a href="userdetails.php?id=99"><b>else</b></a>',
        "color_in_id": '<font color="#12345">x</font>' + USER,
    }.items():
        case(name, home(traffic, user=user), detail=detail, seeding=seeds,
             more={"userdetails.php": detail, "userdetails": detail, "userdetails.php?id=0": detail,
                   "userdetails.php?id=a_b-c": detail, "getusertorrentlistajax.php?userid=a_b-c&type=seeding": seeds})
    uuid = "53d25816-f7b7-4372-b58d-6f445acfe090"
    case("uuid", home('魔力值 [<a href="mybonus.php">使用</a>]: 105.5',
                      user=f'<a href="https://www.example.org/userdetails.php?uuid={uuid}"><b>Andreas</b></a>'),
         more={f"userdetails.php?uuid={uuid}": detail, f"getusertorrentlistajax.php?useruuid={uuid}&type=seeding":
               table(("电影", "A", "1 GB", "1"), tail='<a href="getusertorrentlistajax.php?page=1">下一页</a>'),
               f"getusertorrentlistajax.php?page=1&useruuid={uuid}&type=seeding": seeds})

    # 首页流量
    metrics = lambda *items, legacy="", cls="extra cultivation-metrics": (  # noqa: E731
        f'{legacy}<dl class="{cls}">{"".join(METRIC.format(k, v) for k, v in items)}</dl>')
    for index, body in enumerate([
        metrics(("上传量", "8 <span>GB</span>"), ("下载量", "2 GB"), ("分享率", "4.001"), legacy="上传量: 1 GB 下载量: 1 GB 分享率: 1"),
        metrics(("上传量", "8 GB"), ("下载量", "2 GB")), metrics(("上传量", "8 GB"), legacy="下载量: 2 GB"),
        metrics(("上传量", "0 B"), ("下载量", "0 B"), ("分享率", "0"), legacy="上传量: 1 GB 下载量: 1 GB 分享率: 1"),
        metrics(("上传量", ""), legacy="上传量: 1 GB 下载量: 2 GB 分享率: 0.501"), metrics(("上传量", "8 GB"), cls="other-metrics"),
        metrics(("实际上传量", "8 GB")), metrics(("上传量", "1 GB"), ("上传量", "2 GB")), "上傳: 1.5 TB 下載: 1,024 MB",
        "上传：<font class='x'>1 GB</font> 下载：<b>2GiB</b>", "总上传量: 5 GB 总下载量: 5 GB", "影下载: 1 GB 力下载: 2 GB 子下载: 3 GB",
        "上传量 1 KB, 下载量 0.00 KB", "上传量: 1 GB 下载量: 0 B", "分享率: 无限 上传量: 5 PB", "分享率:  --- 1.5", "上传量:\n 12.5\nGB",
        "Torrents leeching: 5 <b>x</b>", "下载中 (3)<br>", "下载中：无 12px <i>7</i>", "Uploaded: 1 GB",
        "上传量: 1.2.3 GB 下载量: 1 GB", "ratio 1", "分享率：1,234.567", "上传量: 1 EB 下载量: 1 GB",
    ]):
        case(f"traffic_{index}", home(body))

    # 魔力值
    for index, body in enumerate([
        '<a href="mybonus.php">1,234.5</a>', '<a href="mybonus.php"><div>13,853,582</div></a>', '<a href="mybonus.php">使用&amp;说明</a>：99.5',
        '<a href="mybonus.php">魔力 77 点</a>', '<a href="mybonus.php"><b>[ 88 ]</b></a>', '<a href="mybonus.php"><b>共 88 点</b></a>',
        '<span>魔力值(96.67魔力/小时) [<a href="mybonus.php">使用</a>]：14419.2</span>',
        '<span><i>魔力值: 55.5</i> <a href="mybonus.php">使用</a></span>',
        '<div>' + "公告" * 120 + '魔力值: 1 <a href="mybonus.php">使用</a></div>',
        '<span>魔力值\n(说明)\n：66 <a href="mybonus.php"><i>使用</i></a></span>',
        '<span class="ucoin-symbol ucoin-gold">1</span><span class="ucoin-symbol ucoin-silver">2</span><span class="ucoin-symbol ucoin-copper">3.5</span>',
        '<span class="ucoin-symbol ucoin-gold">1</span><span class="ucoin-symbol ucoin-gold">x<b>7</b></span>',
        '<span class="ucoin-symbol ucoin-copper">0</span> 魔力值：12.5 ', '魔力值 <font>[</font>: 12.5 ', '魔力值: "33.5" ', "[x]: 44 ",
        "<script>if(h&gt;=20||h&lt;5)return 'night';</script>", '<a href="x.php?mybonus">使用</a>[<b>说明</b>] 5.5 (',
        "视工作情况会给予魔力值、邀请码等奖励。1、补偿所有用户100000憨豆；", '<a href="mybonus.php">...</a>', '<a href="mybonus.php">,</a>',
        '<a href="mybonus.php"></a><a href="mybonus.php?x">8</a>',
    ]):
        case(f"bonus_{index}", home(body))
    case("bonus_from_detail", home(), detail='<table><tr><td>猫粮</td><td> 1,111 </td></tr></table>')

    # 首页等级标记
    for index, body in enumerate(["[UID=12][(初中)Elite User]", "[UID=99][(初中)Elite User]", "[ uid = 12 ] [ (初中) VIP ]", "[UID=12][(初中)]"]):
        case(f"marker_{index}", home(body))
    case("marker_without_user", home("[UID=5][(初中)Power User]", user='<a href="userdetails.php">我</a>'))

    # 详情
    row = lambda k, v: f"<table><tr><td>{k}</td><td>{v}</td></tr></table>"  # noqa: E731
    for index, body in enumerate([
        row("等级", "(士兵)User"), row("等級", "<b>Power</b> User"), row("等级", '<img alt="x">(士兵)Elite'), row("等级", '<img title=" (军官) Elite User ">'),
        row("<b>等级</b>", '<img title="VIP">'), row("<b>等级</b>", "VIP"), row("等级", "(士兵)  "), row("等级", "User (士兵)"), row("等级", ""),
        '<a href="userdetails.php?id=12">[(士兵)User]</a>', '<a href="userdetails.php?id=12">[ ]</a><a href="userdetails.php?id=1">a[b]c]</a>',
        "[UID=12][(初中)Elite User]", row("注册日期", "2021/3/4"), row("<b>加入日期</b>", "<i>2021-03-04 05:06</i>"),
        "<div><b>加入日期</b>：2021-03-04</div>", row("加入日期", ""), row("加入日期", "很久以前 (x)"),
        row("上传量", "1,024 GB") + row("下載量", "512 GB") + row("分享率", "2.001"), row("实际上传量", "1 TB"), row("上传量", "未知"),
        row("上传量：1 GB（虚）", ""), row("上传量", "1 GB (说明)"), row("下载量", "3 GiB") + row("上传", "6 GiB"),
        "<table><tr><td>上传量<table><tr><td>上传量</td><td>4 GB</td></tr></table></td><td>9 GB</td></tr></table>",
        row("做种统计", "总做种数: 15 总做种体积: 1.5 TB"), row("做种统计", "总做种数: 3"), row("做种统计", "无"),
        row("当前做种", "<table><tr><th>1</th><th>2</th><th>3</th><th>大小</th><th>做种</th></tr><tr><td>1</td><td>2</td><td>3</td>"
                       "<td>1 GB</td><td>5</td></tr><tr><td>1</td></tr></table>") + row("做种统计", "总做种数: 15 总做种体积: 1.5 TB"),
        row(" 当前上传 ", "<table><tbody><tr><td>1</td><td>2</td><td>3</td><td>2 GB</td><td>x</td></tr></tbody></table>"),
        "", "<html></html>", "text",
    ]):
        case(f"detail_{index}", home(), detail=body)
        if index in (24, 27):
            case(f"detail_{index}_with_list", home(), detail=body, seeding=seeds)

    # 做种列表
    icons = '<tr><td>a</td><td><a><img class="seeders" alt="seeders"></a></td><td><img class="size" alt="size"></td></tr>'
    for index, body in enumerate([
        table(("a", "7", "3 GB"), head=icons), table(("a", "b", "1 GB", "3"), cls="other"),
        table(("a", "b", "1 GB", "3")) + table(("a", "b", "9 GB", "9"), cls="other"), table(("a", "b", "未知", "3"), ("a", "b", "1 GB", "x")),
        table(), "<table><tr><td>1</td></tr></table>", "没有做种", table(("a", "b", "1 GB", "<b><a>3</a></b>"), ("a", "b", "2 GB", "4")),
        table(("a", "b", "1 GB", ""), ("a", "b", "2 GB", "")), table(("a", "b", "1 GB", "3")).replace("/", r"\/"), h.html("x", 500), h.FAIL,
    ]):
        case(f"seeding_{index}", home(), seeding=body)
    first = lambda link: table(("a", "b", "1 GB", "3"), tail=link)  # noqa: E731
    more = table(("a", "b", "2 GB", "4"), ("a", "b", "3 GB", "5"))
    case("seeding_pages", home(), seeding=first('<a href="?userid=12&type=seeding&page=1">下一页</a>'),
         more={"getusertorrentlistajax.php?userid=12&type=seeding&page=1": first('<a href="?userid=12&page=2"><b>下一頁</b></a>'),
               "getusertorrentlistajax.php?userid=12&page=2": more})
    case("seeding_page_without_user", home(), seeding=first('<a href="getusertorrentlistajax.php?page=1&k=&k=v%20w+x&type=x#t">&gt;&gt;</a>'),
         more={"getusertorrentlistajax.php?page=1&k=v+w+x&type=x&userid=12#t": more})
    case("seeding_page_empty_user", home(), seeding=first('<a href="getusertorrentlistajax.php?userid=&page=1">下一页</a>'),
         more={"getusertorrentlistajax.php?userid=12&page=1&type=seeding": more})
    case("seeding_page_detail_link", home(), seeding=first('<a href="?userid=12&page=1">下一页</a><a href="details.php?id=1">A > B</a>'),
         more={"getusertorrentlistajax.php?userid=12&page=1": more})
    case("seeding_page_only_details", home(), seeding=first('<a href="details.php?id=1">A > B</a>'))
    case("seeding_full_list", home(), seeding='<a href=" torrents.php?type=seeding&userid=12 ">全部</a>',
         more={"torrents.php?type=seeding&userid=12": more})
    case("seeding_seeders_short", home(), seeding=table(("a", "b", "1 GB", "<b><a>3</a></b>"), ("a", "b", "2 GB", "4"), ("a", "b", "2 GB")))
    case("detail_list_link", home(), detail='<a href=" getusertorrentlist.php?userid=12&type=seeding ">做种</a>',
         more={"getusertorrentlist.php?userid=12&type=seeding": seeds})
    script = """<a href="javascript: getusertorrentlistajax('{}', 'seeding', 'ka')">做种</a>"""
    case("detail_script_csrf", home(), detail='<head><meta name="x-csrf" content=" tok "></head>' + script.format(12),
         more={"ajax_getusertorrentlist.php": first('<a href="?page=1&userid=12">下一页</a>'), "ajax_getusertorrentlist.php?page=1&userid=12": more})
    case("detail_script_no_csrf", home(), detail=script.format(12), seeding=seeds)
    case("detail_script_empty_csrf", home(), detail='<meta name="x-csrf" content=" ">' + script.format(12), seeding=seeds)

    # 站内信
    letter = ('<h1>标题</h1><table><tr><td class="colhead">x</td></tr><tr><td>来自</td><td> 2026-01-02 03:04:05 </td></tr>'
              '<tr><td>正文 <b>粗体</b>\n第二行</td></tr></table>')
    mails = lambda *ids, tail="": "<table>" + "".join(  # noqa: E731
        f'<tr><td><img alt="Unread"></td><td><a href="messages.php?action=viewmessage&id={i}">m</a></td></tr>' for i in ids) + f"</table>{tail}"
    read = '<table><tr><td><img alt="Read"></td><td><a href="messages.php?action=viewmessage&id=9">m</a></td></tr></table>'
    view = lambda i: f"messages.php?action=viewmessage&id={i}"  # noqa: E731
    box = lambda text: f'<span><a href="messages.php">{text}</a></span>'  # noqa: E731
    case("messages", home(box("收件箱 (2)")), more={
        MAIL: mails(1, 2, tail='<a href="messages.php?page=1">下一页</a>'), "messages.php?page=1": read + mails(3), SYSTEM: mails(4),
        view(1): letter, view(2): '<div class="layui-card-header"><span>甲</span><span><i>x</i><span>2026-01-01</span></span></div>'
                                  '<div class="layui-card-body x"> 正文 </div>', view(3): "<p>无</p>", view(4): ""})
    case("messages_disabled", home(box("收件箱 (2)")), messages=False, more={MAIL: mails(1)})
    case("messages_empty_list", home(box("收件箱 (2)")))
    case("messages_same_next", home(box("(1)")), more={MAIL: mails(1), SYSTEM: "", view(1): letter})
    for index, text in enumerate(["7", "信息箱 5", "x信息箱 5", "x信息箱5 (3)", "(3) (12:30)", "x(3) (2026-01-02 12:30) (8)", "x你有\xa06 条", "e(5)", "x((5)",
                                  "收件箱", "x(1)(2)", "(0)", "x(5 新 : x)"]):
        case(f"unread_{index}", home(box(text)))
    case("unread_plain_seven", home(box("7")).replace("tester", "t"))
    case("unread_other_link", home('<p>x(4)<a href="/messages.php?x=1">m</a></p>'))

    # 猫站、朋友、葡萄
    def special(name, domain, routes, index=None):
        base = f"https://{domain}/"
        cases.append(h.case(name, h.site("NexusPhp", url=base, domain=base),
                            {base: index or home(traffic), **{base + k: v for k, v in routes.items()}}))

    cat = ('<div id="outer"><table>{}<tr><td>类型</td><td>标题</td><td>x</td><td>大小</td><td>做种</td></tr>'
           '<tr><td>1</td><td><a href="details.php?id=1">A</a></td><td>x</td><td>1.5 GB</td><td>4</td></tr>'
           '<tr><td>1</td><td>没有链接</td><td>x</td><td>9 GB</td><td>4</td></tr><tr><td>1</td><td><a>B</a></td><td>x</td><td>-</td><td>4</td></tr>'
           '</table></div>{}')
    cat_list = "getusertorrentlist.php?userid=12&type=seeding"
    for domain in ("pterclub.net", "www.PTerClub.com"):
        special(f"cat_{domain}", domain, {
            "userdetails.php?id=12": detail, cat_list: cat.format("", f'<a href="{cat_list}&page=1">下一页</a>'), f"{cat_list}&page=1": cat.format("", "")})
    special("cat_summary", "pterclub.net", {"userdetails.php?id=12": "当前做种 1,234 做种大小: 12.5 TB",
                                            cat_list: cat.format("", "") + "正在做种的种子（共 99 个）"})
    special("cat_list_summary", "pterclub.net", {cat_list: cat.format("", "") + "正在做种的种子 (共 99 个)"})
    special("cat_class_table", "pterclub.net", {cat_list: '<table class="x torrents y"><tbody><tr><td>1</td><td><a>A</a></td><td>x</td>'
                                                          '<td>2 GB</td><td>4</td></tr></tbody></table>'})
    special("friends", "keepfrds.com", {
        "userdetails.php?id=12": detail, "torrents.php?option-torrents=3&userid=12":
        "当前做种：5 <script>做种大小: 1 GB</script>" + table(("a", "b", "c", "3天", "1 GB", "7"), cls="torrents")})
    special("friends_no_summary", "www.keepfrds.com", {"torrents.php?option-torrents=3&userid=12": table(("a", "b", "c", "3天", "1 GB", "7"))})
    special("grapes", "pt.sjtu.edu.cn", {"viewtorrentsdetail.php?id=12": "当前做种 12 做种大小 3.5TiB <a href='torrents.php?seeding'>x</a>"})
    special("grapes_empty", "pt.sjtu.edu.cn", {"viewtorrentsdetail.php?id=12": "<p>x</p>"})
    return cases
