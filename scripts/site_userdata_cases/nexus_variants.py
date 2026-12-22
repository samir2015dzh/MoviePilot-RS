"""NexusPHP 变体：NexusProject、憨憨、Audiences、NexusRabbit、星空。"""

import html as escape
import json

OUT = '<a href="logout.php">退出</a>'
MAIL = "messages.php?action=viewmailbox&box=1&unread=yes"


def page(body):
    return f"<html><body>{body}{OUT}</body></html>"


def scenarios(h):
    return [*project(h), *hhanclub(h), *audiences(h), *rabbit(h), *starspace(h)]


def project(h):
    site, listing = h.site("NexusProject"), "viewusertorrents.php?id={}&show=seeding"
    seeds = ('<table class="torrents"><tr><td>a</td><td>b</td><td>大小</td><td>在做种</td></tr>'
             '<tr><td>a</td><td>b</td><td>1 GB</td><td>3</td></tr></table>')
    detail = "<table><tr><td>等级</td><td>User</td></tr><tr><td>加入日期</td><td>2020-01-02 03:04:05</td></tr></table>"
    variant = ('<a href="../p_user/user_detail.php?uid=42" class="x"> <span class="uc">名字 </span></a>'
               '<span id="user_info"><a>上传：445.11 G</a></span><span id="user_info_no_hover">下载：{}</span>')
    return [
        h.case("project", site, {"": page('<a href="userdetails.php?id=12"><b>t</b></a> 上传量: 4 GB 下载量: 2 GB 魔力值: 5 '),
                                 "userdetails.php?id=12": detail, listing.format(12): seeds}),
        h.case("project_variant", site, {"": page(variant.format("29.61 G")), "user_detail.php?uid=42": detail, listing.format(42): seeds}),
        h.case("project_variant_units", site, {"": page(variant.format("1,024 MiB")), listing.format(42): seeds}),
        h.case("project_variant_zero", site, {"": page(variant.format("0"))}),
        h.case("project_variant_bytes", site, {"": page(variant.format("512 B").replace("445.11 G", "7 k"))}),
        h.case("project_uuid_ignored", site, {"": page('<a href="userdetails.php?uuid=ab">x</a>')}),
        h.case("project_no_user", site, {"": page("x")}),
    ]


def hhanclub(h):
    site = h.site("NexusHhanclub")
    panel = ('<a href="userdetails.php?id=12"><b class="VIP_Name">t</b></a><div id="user-info-panel"><div>1</div><div>'
             '<div><div><div>{}</div></div></div>'
             '<div><div>1</div><div>2</div><div>3</div><div>{}</div><div>{}</div></div></div></div>')
    home = lambda *a: page(panel.format(*a))  # noqa: E731
    listing = "getusertorrentlistajax.php?userid=12&type=seeding"
    detail = '<b class="Elite_Name">Elite 等级</b><span>加入日期</span><span><span title=" 2020-01-02 03:04:05 ">x</span></span>'
    seeds = '<table class="torrents"><tr><td>a</td></tr><tr><td>a</td><td>b</td><td>1 GB</td><td>3</td></tr></table>'
    return [
        h.case("hhan", site, {"": home("分享率]: 2.5", "上传 a: 5 GB", "b: 2 GB"), "userdetails.php?id=12": detail, listing: seeds}),
        h.case("hhan_calculated", site, {"": home("分享率: 2.5", "a: 5 GB", "b: 2 GB"), "userdetails.php?id=12": "<table><tr><td>等级</td><td>User</td></tr></table>"}),
        h.case("hhan_no_match", site, {"": home("x", "5 GB", "2")}),
        h.case("hhan_missing_panel", site, {"": page('<a href="userdetails.php?id=12"><b>t</b></a>')}),
        h.case("hhan_missing_ratio", site, {"": home("", " 5 GB", " 2 GB")}),
        h.case("hhan_empty_detail", site, {"": home("分享率]: 2.5", " 5 GB", " 0 B"), "userdetails.php?id=12": ""}),
    ]


def audiences(h):
    site, cases = h.site("NexusAudiences"), []
    stats = [{"label": "上传量：", "value": "10.150 TB", "tone": "uploaded"}, {"label": "爆米花：", "value": "1,973,896.2", "tone": "bonus"},
             {"label": "下载量：", "value": "3.624 TB", "tone": "downloaded"}, {"label": "活跃", "value": "↑ 355 / ↓ 7", "tone": "active"}]

    def card(uid="18978", name="tester", badge="(江湖儿女)Elite User", data=stats):
        text = data if isinstance(data, str) else json.dumps(data, ensure_ascii=False)
        return (f'<div data-uploader-label="{name}" data-uploader-url="userdetails.php?id={uid}" data-uploader-badge="{badge}" '
                f'data-uploader-stats="{escape.escape(text)}"></div>')

    metric = lambda kind, value: (  # noqa: E731
        f'<span class="site-userbar__compact-metric site-userbar__compact-metric--{kind}"><i></i><span>{value}</span></span>')
    user = '<a href="userdetails.php?id=18978"><b>tester</b></a>'
    seeding, detail_page = "getusertorrentlistajax.php?userid=18978&type=seeding", "userdetails.php?id=18978"
    total = ('<table class="table table-bordered"><tr><td>类型</td><td>数量</td><td>体积</td></tr>'
             '<tr><td> Total </td><td>{}</td><td> {} </td></tr></table>')

    def case(name, body, *, detail="", listing=total.format("1,234", "12.5 TB"), **pages):
        cases.append(h.case(f"audiences_{name}", site, {"": page(body), detail_page: detail, seeding: listing, **pages.get("more", {})}))

    case("card", user + card() + metric("ratio", "2.801"), detail="<table><tr><td>等级</td><td>User</td></tr></table>")
    case("userbar", f'<div class="x site-userbar">{card()}</div>' + card("5", "别人", "VIP"))
    case("two_cards", user + card() + card("5", "别人", "VIP"))
    case("two_other_cards", user + card("6", "甲", "VIP") + card("5", "别人", "VIP"))
    case("single_other_card", user + card("189780", "甲", "VIP"))
    for index, badge in enumerate(["(小鬼当家)User", "  (江湖儿女)  Elite User  ", "Elite User", "(小鬼当家)", "  "]):
        case(f"badge_{index}", user + card(badge=badge), detail="<table><tr><td>等级</td><td>Power User</td></tr></table>")
    for index, data in enumerate(["", "[", "{}", [1, {"label": "上传量", "value": "1 GB"}, {"label": " ：爆米花: ", "value": 5}],
                                  [{"tone": "ratio", "value": 1.5}, {"tone": "active", "value": "x"}, {"tone": "none", "value": "1"}, {}]]):
        case(f"stats_{index}", user + card(data=data))
    case("metrics", user + metric("uploaded", "5 TB") + metric("downloaded", "2 TB") + metric("bonus", "1,000.5") + metric("active", "↑ 3 / ↓ 1")
         + metric("ratio", "2.5"))
    case("metric_text", user + '<b class="site-userbar__compact-metric--bonus"><i></i> 77 </b>')
    case("no_total", user, listing='<table class="table table-bordered"><tr><td>x</td></tr></table>')
    case("total_cells", user, listing=total.format("", ""))
    case("list_failed", user, listing=h.html("x", 500))
    case("no_user", "x")

    # 站内信
    tool = lambda attrs="", inner="": f'<a class="site-userbar__compact-tool" href="messages.php" {attrs}>{inner}</a>'  # noqa: E731
    badge = lambda text: f'<span class="site-userbar__compact-tool-badge site-userbar__compact-tool-badge--unread">{text}</span>'  # noqa: E731
    marked = tool().replace('compact-tool"', 'compact-tool site-userbar__compact-tool--has-unread"')
    view = lambda i: f"messages.php?action=viewmessage&id={i}"  # noqa: E731
    item = lambda i, cls="is-unread", more="": (  # noqa: E731
        f'<div class="pm-item-row {cls}"><a href=" {view(i)} ">m</a><b class="pm-item__subject">标题\xa0{i}</b>'
        f'<i class="pm-item__time">2026-01-0{i}</i><p class="pm-item__preview">预览\n {i}</p>{more}</div>')
    letter = ('<h1 class="pm-hero__title"> 新标题 </h1><div class="pm-view__meta"><b class="pm-view__label">日期</b><i class="pm-view__value">2026-05-07'
              '</i></div><div class="pm-view__body">正文\xa0一\n二</div>')
    old = '<table><tr><td><img class="unreadpm"></td><td><a href="{}">m</a></td></tr><tr><td><img title="未读"></td><td><a href="{}">m</a></td></tr></table>'
    paged = lambda n: f"{MAIL}&page={n}"  # noqa: E731
    letters = {view(1): letter, view(2): "<p></p>", view(3): "", view(4): '<h1>旧标题</h1><table><tr><td class="colhead">x</td></tr>'
               '<tr><td>x</td><td>2026-01-04</td></tr><tr><td>旧正文</td></tr></table>'}
    case("mail_pair", user + tool('title="收件箱 1749/3" aria-label="收件箱 1749/3"'), more={
        MAIL: item(1) + item(2), paged(1): item(2) + item(3), paged(2): item(4), **letters})
    case("mail_enough", user + tool(inner=badge("2")), more={MAIL: item(1) + item(4), paged(1): item(3), **letters})
    case("mail_unknown", user + marked, more={MAIL: item(1), paged(1): item(1), **letters})
    case("mail_unknown_empty", user + marked, more={MAIL: "<p></p>"})
    case("mail_old_table", user + tool(inner=badge("1,002")), more={MAIL: old.format(view(4), view(5)), **letters})
    case("mail_status_rows", user + tool(inner=badge("新")), more={
        MAIL: item(1, "x", '<i class="pm-item__status--unread"></i>') + item(2, "x", '<i title="未读"></i>') + item(3, "x"), **letters})
    case("mail_row_without_link", user + tool('aria-label="5 / 1"'), more={MAIL: '<div class="pm-item-row is-unread">x</div>'})
    case("mail_total_only", user + tool('title="收件箱 1749"', '<b class="site-userbar__compact-tool-badge">1749</b>'))
    case("mail_generic", user + '<p>x(4)<a href="messages.php">m</a></p>', more={MAIL: ""})
    return cases


def rabbit(h):
    site, cases = h.site("NexusRabbit"), []
    info = ('<div class="layui-hares-user-info-right"><span>用户名：<a><span> tester </span></a></span><span>等级：<b> VIP </b></span>'
            '<span>注册日期：2020-01-02 03:04:05\r\n(6年前)</span><span>上传量：1.5 TB</span><span>下载量：512 GB</span>'
            '<span>分享率：<em> 3.001 </em></span></div>')
    home = page('<a href="user.php?id=12">我</a><div>奶糖余额</div><div> 1,234.5 </div>')
    ok = h.reply({"data": [{"seeders": 3, "size": "1.5 GB"}, {"seeders": "4", "size": 1024}, {"size": None}]})

    def case(name, listing=ok, index=home, detail=info):
        cases.append(h.case(f"rabbit_{name}", site, {"": index, "user.php?id=12": detail, "api/general": listing}))

    case("full")
    case("empty_detail", detail="")
    case("other_detail", detail="<p>x</p>")
    case("partial_detail", detail='<div class="layui-hares-user-info-right"><span>上传量 1 GB</span></div>')
    case("no_user", index=page("x"))
    for index, listing in enumerate([h.reply({"data": []}), h.reply({}), h.reply({"data": None}), h.reply([]), h.reply({"data": ["x"]}),
                                     h.reply({"data": [{"seeders": "x"}]}), h.html("<p>x</p>"), h.reply({"data": []}, 403), h.reply({}, 404), h.FAIL]):
        case(f"list_{index}", listing)
    return cases


def starspace(h):
    base = "https://star.example/"
    site, cases = h.site("StarSpace", url=base, domain=base, userdata_path="p_index/index.php"), []
    home = ('<a href="../p_user/user_detail.php?uid=42"><span class="uc1">Offline User</span></a>'
            '<span id="user_info"><a href="../p_user/user_upload.php?uid=42">上传：445.11 G</a></span>'
            '<span id="user_info_no_hover">下载：29.61 G</span><a href="../p_torrent/torrent_user.php?pop=8&amp;uid=42">做种(3)</a>'
            '<a href="../p_torrent/torrent_user.php?pop=9&amp;uid=42">下载(2)</a><a href="../p_torrent/torrent_user.php?pop=9&amp;uid=1">下载(9)</a>'
            '<a href="../p_bonus/bonus_hour.php">魔力：12,345.67</a><a href="../p_login/logout.php">退出</a>')
    row = lambda k, v: f'<tr id="tr_item"><td class="nowrap">{k}</td><td>{v}</td></tr>'  # noqa: E731
    transfer = '<table><tr id="tr_item_min"><td>{}</td><td>已完成</td><td>{}</td><td>{}</td></tr></table>'
    detail = "<table>" + row("用户名称", "<span>Offline User</span>") + row("用户等级", '<img alt="class6" src="../pic/class6.png">') + row(
        "加入日期", "2024-01-02 03:04:05 (2年前)") + row("魔力", "23,456.78") + row("传输", transfer.format("1 T", "512 G", "2.001")) + "</table>"
    first = ('<table id="table_tm"><tr><th>种子</th></tr><tr id="tr_list"><td>One</td><td>电影</td><td>今天</td><td>2 G</td><td><a>12</a></td></tr>'
             '<tr class="tm_tr_top"><td>Two</td><td>电影</td><td>今天</td><td>3 GiB</td><td><a>4</a></td></tr></table>')
    last = ('<table id="table_tm"><tr id="tr_list"><td>Three</td><td>音乐</td><td>昨天</td><td>1.5 T</td><td>--</td></tr><tr id="tr_list"><td>x</td></tr>'
            '<tr id="tr_list"><td>x</td><td>x</td><td>x</td><td>2 GBB</td></tr></table>')
    listing, following = "p_torrent/torrent_user.php?pop=8&uid=42", "p_torrent/torrent_user.php?page=2&pop=8&uid=42"
    link = '<a href="{}">下一页</a>'

    def case(name, index=home, profile=detail, seeds=first, more=None):
        pages = {"p_index/index.php": index, "p_user/user_detail.php?uid=42": profile, listing: seeds, **(more or {})}
        cases.append(h.case(f"star_{name}", site, {base + k: v for k, v in pages.items()}))

    case("full", seeds=first + link.format("torrent_user.php?pop=8&amp;uid=42&amp;page=2"),
         more={following: last + f'<a rel="next" href="{base}{following}">x</a>'})
    case("empty_profile", profile="")
    case("no_level", profile="<table>" + row("用户等级", '<img alt="class12">') + row("加入日期", "") + row("传输", transfer.format("--", "", "无")) + "</table>")
    case("short_transfer", profile="<table>" + row("传输", "<table><tr id='tr_item_min'><td>1 T</td></tr></table>") + "</table>")
    case("not_logged_in", index='<form action="login_act.php"><input name="username"></form>')
    for index, href in enumerate(["/p_user/user_detail.php?uid=42&view=1", base + "p_user/user_detail.php?uid=42", "../p_user/user_detail.php?uid=0",
                                  "../p_user/user_detail.php?uid=abc", "../p_user/user_detail.php?uid=1&uid=2",
                                  "https://unrelated.example/p_user/user_detail.php?uid=42", "http://star.example/p_user/user_detail.php?uid=42",
                                  "../p_user/user_detail.php.bak?uid=42"]):
        case(f"link_{index}", index=home.replace("../p_user/user_detail.php?uid=42", href))
    for index, href in enumerate(["https://unrelated.example/p_torrent/torrent_user.php?page=2", "/p_rss/rss_create.php",
                                  "http://star.example/p_torrent/torrent_user.php?page=2", "?pop=9&uid=42&page=2", "?pop=8&uid=99&page=2",
                                  "?pop=8&uid=42", "?page=2&k=a b&x="]):
        case(f"next_{index}", seeds=first + link.format(href), more={"p_torrent/torrent_user.php?k=a+b&page=2&pop=8&uid=42": last})
    case("no_rows", seeds="<table id='table_tm'></table>" + link.format("?page=2"))
    for index, size in enumerate(["2 GB", "2 GiB", "1,024 M", "0 B", "512", "", "--", "1 k"]):
        case(f"size_{index}", index=home.replace("445.11 G", size), profile="")
    return cases
