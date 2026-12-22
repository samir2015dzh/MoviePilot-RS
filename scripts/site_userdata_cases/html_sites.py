"""NexusPHP 以外的网页站点：Bitpt、Discuz、FileList、Gazelle、IPTorrents、SmallHorse、TorrentLeech、Unit3d、知行。"""

OUT = '<a href="logout.php">退出</a>'


def page(body):
    return f"<html><body>{body}{OUT}</body></html>"


def rows(*lines, tag="td"):
    return "".join("<tr>" + "".join(f"<{tag}>{cell}</{tag}>" for cell in line) + "</tr>" for line in lines)


def scenarios(h):
    return [*bitpt(h), *discuz(h), *file_list(h), *gazelle(h), *ipt(h), *small_horse(h), *torrent_leech(h), *unit3d(h), *zhixing(h)]


def runner(h, schema, prefix):
    """返回收集用例的列表与追加函数；``home`` 为首页，其余按地址登记。"""
    cases, site = [], h.site(schema)

    def add(name, home, pages=None, **overrides):
        cases.append(h.case(f"{prefix}_{name}", {**site, **overrides}, {"": home, **(pages or {})}))

    return cases, add


def bitpt(h):
    cases, add = runner(h, "Bitpt", "bitpt")
    link = '<a href="userdetails.php?uid=12">我</a>'
    top = f'<div id="userinfotop">{link}</div>'
    fields = [("UID", "13"), ("用户名", "tester\xa0(在线)"), ("用户级别", " 新手 "), ("注册时间", "2020-01-02 03:04:05"), ("上传流量", "1.5 TB"),
              ("下载流量", "500 GB"), ("共享率", "3.07"), ("星辰", "当前 5 累计123.5 个")]
    info = lambda lines: page(f'<table class="a frmtable">{rows(*lines)}<tr><td>一格</td></tr></table>')  # noqa: E731
    detail, listing = "userdetails.php?uid=12", "browse.php?t=myseed&st=2&d=desc&p={}"
    seed = lambda size, cls="btr": f'<tr class="{cls}"><td>名</td><td class="r x">{size}</td><td class="r">9 GB</td></tr>'  # noqa: E731
    table = lambda *seeds: page(f'<table class="torrenttable"><tr class="btr"><td class="r">1 GB</td></tr>{"".join(seeds)}</table>')  # noqa: E731
    full = {detail: info(fields), listing.format(1): table(seed("<a>1.5 GB</a> 多余"), seed(" 2 GB "), seed("3 GB", "other")),
            listing.format(2): table(seed("4 GB", "x btr y"))}
    add("full", page(top), full)
    add("no_top", page(link), full)
    add("no_link", page('<div id="userinfotop">x</div>'), full)
    add("second_link", page('<div id="userinfotop"><a>无</a><a href="userdetails.php?id=1">x</a><a href="https://a.example/userdetails.php?uid=12&x=1">b</a></div>'), full)
    add("empty_home", "")
    add("home_denied", h.reply("x", 403))
    add("no_detail", page(top), {listing.format(1): full[listing.format(1)]})
    add("no_table", page(top), {**full, detail: page("<table class='other'><tr><td>UID</td><td>1</td></tr></table>")})
    for drop in range(len(fields)):
        add(f"missing_{drop}", page(top), {detail: info(fields[:drop] + fields[drop + 1:])})
    for index, (key, value) in enumerate([("共享率", "∞"), ("共享率", ""), ("共享率", " inf "), ("星辰", "累计 5"), ("星辰", "累计1.2.3"), ("星辰", ""),
                                          ("注册时间", "x"), ("用户名", ""), ("UID", ""), ("上传流量", "x")]):
        add(f"value_{index}", page(top), {detail: info([(k, value if k == key else v) for k, v in fields])})
    add("duplicate_key", page(top), {detail: info([*fields, ("共享率", "9")])})
    add("nested_table", page(top), {detail: page('<table class="frmtable"><tr><td>UID</td><td>7</td></tr><tr><td>x</td><td><table><tr><td>用户级别</td><td>内层</td></tr></table></td></tr></table>')})
    add("empty_sizes", page(top), {listing.format(1): table(seed(""), seed("<a></a>1 GB"), '<tr class="btr"><td>x</td></tr>')})
    add("size_text", page(top), {listing.format(1): table(seed("<a> x </a>"), seed("1,024 MB"))})
    add("header_only", page(top), {listing.format(1): table()})
    return cases


def zhixing(h):
    cases, add = runner(h, "Zhixing", "zhixing")
    top = '<div id="um"><a href="/user/12/">我</a></div>'
    fields = [("UID", "13"), ("用户名", " tester "), ("用户组", "新手 (到期)"), ("注册时间", "2020-01-02 03:04:05"), ("上传流量", "1.5 TB (1649267441664)"), ("下载流量", "1024"),
              ("共享率", "3.07"), ("保种积分", "12.5查看详情"), ("当前保种数量", "3"), ("当前保种容量", "5.5 GB")]
    info = lambda lines, sep="：": page(  # noqa: E731
        f'<div class="user-details-tabs x"><p>没有分隔</p>{"".join(f"<p><b>{k}</b>{sep}{v}</p>" for k, v in lines)}</div><div><p>UID：99</p></div>')
    seed = lambda size, row="t5": f'<tr id="{row}"><td>名</td><td class="r">{size}</td><td class="r">9 GB</td></tr>'  # noqa: E731
    table = lambda *seeds: page(f'<table>{"".join(seeds)}</table>')  # noqa: E731
    detail, listing = "user/12/", "user/12/seeding/p{}"
    full = {detail: info(fields), listing.format(1): table(seed("<a>1.5 GB</a> 多余"), seed(" 2 GB "), seed("3 GB", "x5"), seed("3 GB", "t")),
            listing.format(2): table(seed("4 GB"))}
    add("full", page(top), full)
    add("ascii_colon", page(top), {**full, detail: info(fields, ": ")})
    add("no_marker", page('<a href="/user/12/">我</a>'), full)
    add("no_link", page('<div id="um">x</div>'), full)
    add("link_variants", page('<div id="um"><a href="/user/x/">a</a><a href="https://a.example/user/12/seeding">b</a></div>'), full)
    add("empty_home", "")
    add("no_detail", page(top), {listing.format(1): full[listing.format(1)]})
    add("no_tabs", page(top), {detail: page("<p>UID：1</p>")})
    add("summary_only", page(top), {detail: info(fields)})
    for drop in range(len(fields)):
        add(f"missing_{drop}", page(top), {detail: info(fields[:drop] + fields[drop + 1:])})
    for index, (key, value) in enumerate([("共享率", "∞"), ("共享率", ""), ("保种积分", "1,000"), ("当前保种数量", "x"), ("当前保种数量", " 10 "), ("当前保种数量", "3.5"),
                                          ("当前保种容量", ""), ("当前保种容量", "2048"), ("当前保种容量", "2048.5"), ("上传流量", ""), ("注册时间", "2020-01-02"),
                                          ("用户名", "甲：乙"), ("用户名", "a:b"), ("用户名", "(x) y")]):
        add(f"value_{index}", page(top), {detail: info([(k, value if k == key else v) for k, v in fields])})
    add("empty_sizes", page(top), {listing.format(1): table(seed(""), seed("<a></a>1 GB"), '<tr id="t9"><td>x</td></tr>', seed("1,024 MB", "t1x"))})
    add("nested", page(top), {detail: page('<div class="user-details-tabs"><div class="user-details-tabs"><p>UID：7</p></div><p>用户组：a</p></div>')})
    return cases


def discuz(h):
    cases, add = runner(h, "DiscuzX", "discuz")
    link = '<a href="home.php?mod=space&uid=12"> tester </a>'
    detail, listing = "home.php?mod=space&uid=12", "forum.php?&mod=torrents&cat_5up=on"
    items = ('<ul><li><em>注册时间</em>2020-1-2 03:04</li><li><em>积分</em>58065</li><li><em>上传积分/上传量</em>343.62 G / 845.25 GB</li>'
             '<li><em>下载积分/下载量</em>35.04 G / 35.04 GB</li></ul>')
    level = '<a href="home.php?mod=spacecp&ac=usergroup&gid=1">一</a><a href="home.php?mod=spacecp&ac=usergroup&gid=2"> 二 </a>'
    icon = lambda name: f'<td><img class="{name}" alt="{name}"></td>'  # noqa: E731
    add("full", page(link), {detail: page(level + items + "<ul><li>分享率 24.12</li></ul>"),
                             listing: page(f"<table>{rows(['a', 'b', 'c', 'd'], ['x', 'y', '1.5 GB', '<b>3</b>'], ['x', 'y', '2 GB', '1,004'])}</table>")})
    add("columns", page(link), {listing: page(f'<table><tr><td>a</td>{icon("seeders")}<td>b</td><td>c</td>{icon("size")}</tr>'
                                              f"{rows(['x', '3', 'y', 'z', '1.5 GB'])}</table><a href=' next.php?p=2 '>下一页</a>"),
                                "next.php?p=2": page(f"<table>{rows(['a'], ['x', 'y', '7 GB', '5'])}</table><a href='next.php?p=3'>上</a><a href='next.php?p=3'><b>下一頁</b></a>")})
    add("half_columns", page(link), {listing: page(f'<table><tr><td>a</td><td>s</td>{icon("size")}<td><img class="seeders"></td></tr>{rows(["x", "y", "1 GB", "3"])}</table>')})
    add("seeders_short", page(link), {listing: page(f"<table>{rows(['a'], ['x', 'y', '1 GB', ''], ['x', 'y', '2 GB', '3'])}</table>")})
    add("seeders_none", page(link), {listing: page(f"<table>{rows(['a'], ['x', 'y', '1 GB', ''])}</table>")})
    for index, ratio in enumerate(["<li>分享率 (24.12)</li>", "<li><em>分享率</em>24.12</li>", "<li>\n<em>分享率</em>：<span>24.12</span></li>",
                                   "<li><em>分享率</em>（1,234.56）</li>", "<li><a>分享率 : 0.00</a></li>", "<li>分享率 (24.12)</li><li>分享率 (31.91)</li>",
                                   "<li>保种率 31.91</li>", "<li>分享率 -- <span>保种率 (31.91)</span></li>", "<li>分享率 .</li><li>分享率 5</li>"]):
        add(f"ratio_{index}", page(link), {detail: page(f"<ul>{ratio}</ul>")})
    for index, item in enumerate(["<li><em>注册时间</em></li>", "<li><em>注册时间</em> x </li>", "<li><em>积分</em> 1,234.5 </li>", "<li><em>积分</em>x</li>", "<li>a<em>积分</em>5</li>",
                                  "<li><em>上传量</em>5 GB</li>", "<li><em>上传量</em>a/b/7 GB</li>", "<li><em>下载量</em>/</li>"]):
        add(f"item_{index}", page(link), {detail: page(f"<ul>{item}</ul>")})
    add("detail_text", page(link), {detail: "只有文字"})
    add("no_user", page('<a href="home.php?uid=12">x</a>'))
    add("bad_uid", page('<a href="home.php?a=1&uid=x">x</a>'))
    add("image_link", page('<a href="home.php?a=1&uid=12"><img></a>'))
    add("blank_name", page('<a href="home.php?a=1&uid=12"> <b>x</b></a>'))
    add("not_logged_in", "<html><body>请登录</body></html>")
    return cases


def file_list(h):
    cases, add = runner(h, "FileList", "file_list")
    link = '<a href="/userdetails.php?id=12"><b>tester</b></a><a href="userdetails.php?id=99">别人</a>'
    detail, listing = "userdetails.php?id=12", "snatchlist.php?id=12&action=torrents&type=seeding"
    fields = [("Uploaded", "<b>1.5 TB</b> (x)"), ("Downloaded", "500 GB"), ("Share ratio", "3.07"), ("Seed bonus", "<i>共</i><b>12</b>个<b>345.6 GB</b>"), ("Class", " Power "),
              ("Join date", "2020-01-02 03:04:05 (2 years)")]
    info = lambda lines, more='<a href="shop.php">1,234.5 <b>x</b></a>': page(f"<table>{rows(*lines)}</table>{more}")  # noqa: E731
    seeds = lambda *lines: page(f"<table>{rows(['h'] * 7, *lines)}</table>")  # noqa: E731
    line = lambda size, seeders: ["", "", "", "", "", size, seeders]  # noqa: E731
    add("full", page(link), {detail: info(fields), listing: seeds(line("1.5<br>GB", " 3 "), line("2 GB", "1,000"))})
    for drop in range(len(fields)):
        add(f"missing_{drop}", page(link), {detail: info(fields[:drop] + fields[drop + 1:])})
    for index, (key, value) in enumerate([("Downloaded", "0 B"), ("Share ratio", "Inf"), ("Seed bonus", "一"), ("Seed bonus", "<i>a</i><b>12</b>"), ("Seed bonus", ""),
                                          ("Join date", "x"), ("Join date", "(x)"), ("Uploaded", ""), ("Class", "<b>内</b>")]):
        add(f"value_{index}", page(link), {detail: info([(k, value if k == key else v) for k, v in fields])})
    add("no_bonus", page(link), {detail: info(fields, "")})
    add("empty_detail", page(link), {detail: ""})
    add("text_detail", page(link), {detail: "x"})
    add("seeders_short", page(link), {listing: page(f"<table>{rows(['h'], line('1 GB', 3), ['', '', '', '', '', '2 GB'])}</table>")})
    add("tbody", page(link), {listing: page(f"<table><tbody>{rows(['h'], line('1 GB', 3))}</tbody></table>")})
    add("no_user", page("x"))
    add("text_user", page("userdetails.php?id=12"))
    return cases


def gazelle(h):
    cases, add = runner(h, "Gazelle", "gazelle")
    link = '<a href="user.php?id=12"> tester </a>'
    detail, listing = "user.php?id=12", "torrents.php?type=seeding&userid=12"
    header = ('<b id="header-uploaded-value" data-value="1649267441664">x</b><b id="header-downloaded-value" data-value="500 GB">x</b>'
              '<a href="bonus.php" data-tooltip="积分 1,234.5 / 天">5</a>')
    stats = '<ul><li id="stats_seeding"><span>1.5 TB</span></li><li id="stats_leeching"><span>500 GB</span></li></ul><a href="bonus.php">积分 (<b>77.5</b>)</a>'
    info = '<b id="class-value" data-value=" Power ">x</b><b id="join-date-value" data-value="2020-01-02 03:04:05">x</b>'
    plain = lambda *lines: page(f'<table id="torrent_table">{rows(["a", "b", "c", "d", "e", "f"], *lines)}</table>')  # noqa: E731
    semantic = lambda *lines: page('<table class="x" id="my-torrents"><tr><td colspan="3">h</td></tr>' + "".join(  # noqa: E731
        f'<tr class="a TableTorrent-rowTitle"><td colspan="3">名</td>{line}</tr>' for line in lines) + "</table>")
    size, seeders = '<td class="TableTorrent-cellStatSize"> 1.5 <i>GB</i></td>', '<td class="x TableTorrent-cellStatSeeders"> 1,003 </td>'
    add("full", page(link + header), {detail: page(info), listing: plain(["", "", "1.5 GB", "", "3", ""], ["", "", "2 GB", "", "4", ""])})
    add("stats", page(link + stats), {detail: page('<ul><li>用户等级: Power </li></ul><div class="box box_userinfo_stats"><ul><li>加入时间: <span>2020-01-02 03:04:05</span></li></ul></div>'),
                                      listing: semantic(size + seeders, size, seeders, size + '<td class="TableTorrent-cellStatSeeders">x</td>')})
    add("no_logout", f"<html><body>{link}</body></html>")
    add("no_logout_short", '<html><body><a href="user?id=12">t</a></body></html>')
    add("short_link", page('<a href="user?id=12">t</a>'), {detail: page(info)})
    add("other_link", page('<a href="user.php?id=abc">t</a>' + link))
    add("image_link", page('<a href="user.php?id=12"><img></a>'))
    add("no_user", page(stats))
    add("no_download", page(link + '<b id="header-uploaded-value" data-value="5 GB"></b>'))
    for index, bonus in enumerate(['<a href="bonus.php" data-tooltip="无">5</a>', '<a href="bonus.php">无</a>', '<a href="bonus.php">1</a><a href="bonus.php" data-tooltip="2">x</a>',
                                   '<a href="bonus.php" data-tooltip="">9</a>', '<a href="bonus.php">, 5</a>']):
        add(f"bonus_{index}", page(link + bonus))
    for index, body in enumerate(["<ul><li>用户等级 Power</li></ul>", "<ul><li>用户等级:</li></ul>", "<ul><li>用户等级: a: b</li></ul>", '<b id="class-value" data-value=" ">x</b>',
                                  "<ul><li>Uploaded: 1.5 TB</li><li> Downloaded: <span>500 GiB</span></li></ul>", "<ul><li>Uploaded: 1.5 TB</li><li>Downloaded: x</li></ul>",
                                  "<ul><li>Total Uploaded: 1.5 TB</li></ul>", "<ul><li>Uploaded: 1.5 tb</li><li>Downloaded: 3 PB</li></ul>", "", "x"]):
        add(f"detail_{index}", page(link), {detail: page(body)})
    add("detail_keeps_header", page(link + header), {detail: page("<ul><li>Uploaded: 9 TB</li><li>Downloaded: 9 TB</li></ul>")})
    for columns in range(1, 9):
        cells = ["1 GB", "2", "3 GB", "4", "5 GB", "6", "7 GB", "8"][:columns]
        add(f"columns_{columns}", page(link), {listing: page(f'<table id="torrent_table">{rows(cells, cells)}</table>')})
    add("two_tables", page(link), {listing: page(f'<table id="torrent_a">{rows(["a"] * 6, ["", "", "1 GB", "", "2", ""])}</table>'
                                                 f'<table id="torrent_b">{rows(["a"] * 4, ["", "", "9 GB", "", "8", ""])}</table>')})
    add("seeders_short", page(link), {listing: plain(["", "", "1 GB", "", "3", ""], ["", "", "2 GB", "", "", ""])})
    for index, more in enumerate(['<a href="page2.php"><b>Next</b></a>', '<a href="page2.php" title="下一页 &gt;">x</a>', '<a href="page9.php">下一页</a><a href="page2.php" title="Next">x</a>']):
        body = plain(["", "", "1 GB", "", "3", ""])
        add(f"next_{index}", page(link), {listing: body.replace(OUT, more + OUT), "page2.php": semantic(size + seeders)})
    add("listing_text", page(link), {listing: "x"})
    return cases


def ipt(h):
    cases, add = runner(h, "IPTorrents", "ipt")
    link = '<a href="/u/12"><b>别名</b><i>tester</i></a>'
    stats = ('<div class="stats"><div><div><span>{}</span><span> 1.5 TB </span><span>500 GB</span><a>1</a><a>2</a>'
             "<a>{}</a><a>{}</a></div><div><span>x</span></div></div></div>")
    detail, listing = "user.php?u=12", "peers?u=12"
    info = lambda *lines: page("<table>" + "".join(f"<tr><th>{k}</th><td>{v}</td><td>z</td></tr>" for k, v in lines) + "</table>")  # noqa: E731
    row = lambda size: ["", "", "", "", "", size]  # noqa: E731
    head, tail = ["Seeders", "", "", "", "", "大小"], ["Leechers"]
    peers = lambda *lines: page(f"<table>{rows(*lines)}</table>")  # noqa: E731
    add("full", page(link + stats.format("3.07", " 12 <b></b> 3 ", "1,234.5")), {
        detail: info(("Class", " Power "), ("Join date", "2020-01-02 03:04:05 (2 years ago)")),
        listing: peers(["标题"], head, row("1.5 GB"), row("9 (2 GB)"), row("a (b) (3 GB) c"), tail, row("7 GB"))})
    add("ratio_dash", page(link + stats.format("-", "12<b></b>3", "x")))
    add("one_count", page(link + stats.format("1", "12", "5")))
    add("no_bonus", page(link + stats.format("1", "12<b></b>3", "")))
    add("no_stats", page(link))
    add("short_stats", page(link + '<div class="stats"><div><div><span>1</span></div></div></div>'))
    add("no_id", page('<a href="/u/x">t</a>' + link))
    add("no_user", page("x"))
    add("name_order", page(link + '<a href="/u/13">末位</a>'))
    for index, line in enumerate([("Class", ""), ("Join date", "x"), ("Join date", "2020-01-02"), ("Join date", " 2020-01-02 (x"), ("Class", "<b>内</b>")]):
        add(f"detail_{index}", page(link), {detail: info(line)})
    add("detail_text", page(link), {detail: "x"})
    gigs = [row(f"{n} GB") for n in range(1, 7)]
    for index, lines in enumerate([[head, *gigs], [head, *gigs, tail], [head, tail, *gigs], [["x"], head, *gigs[:2], tail, *gigs[2:]], [tail, head, *gigs], [["x"], tail, head, *gigs],
                                   [["x"], ["x"], tail, head, *gigs], [head], [head, tail], [head, row("无"), row(")1 GB("), row("(1 GB"), tail], [["x"] * 6, *gigs, tail], [head, *gigs[:1], tail, tail]]):
        add(f"peers_{index}", page(link), {listing: peers(*lines)})
    add("peers_text", page(link), {listing: "x"})
    return cases


def small_horse(h):
    cases, add = runner(h, "Small Horse", "small_horse")
    link = '<a href="user.php?id=12"><b>tester</b></a><a href="user.php?id=99">别人</a>'
    detail, listing = "user.php?id=12", "torrents.php?type=seeding&userid=12"
    items = lambda values: '<ul class="stats nobullet">' + "".join(f"<li>{v}</li>" for v in values) + "</ul>"  # noqa: E731
    first = ["Joined: <span>2020-01-02 03:04:05</span>", "x", "Uploaded: 1.5 TB", "Downloaded: 500 GB", "Ratio: <span>3.07</span>", "Bonus: 1,234.5"]
    level, last = ["Class: Power "], ["a", "b", "c", "d", "e", "f", "Leeching: 3 [<b>x</b>]"]
    info = lambda one=first, three=level, four=last: page(items([]) + items(one) + items(["x"]) + items(three) + items(four))  # noqa: E731

    def change(index, value):
        return [value if i == index else v for i, v in enumerate(first)]

    line = lambda size, seeders: ["", "", "", "", "", size, "", seeders]  # noqa: E731
    table = lambda *lines: f'<table id="torrent_table">{rows(["h"], *lines)}</table>'  # noqa: E731
    pages = lambda active, *after: '<ul class="pagination"><li>1</li>' + f'<li class="x active">{active}</li>' + "".join(f"<li>{v}</li>" for v in after) + "</ul>"  # noqa: E731
    add("full", page(link), {detail: info(), listing: page(table(line("1.5 <b>GB</b>", " 3 "), line("2 GB", "1,000")) + pages(1, " 2 ", "&gt;")),
                             f"{listing}&page=2": page(table(line("4 GB", "7")) + pages(2, "&gt;"))})
    for index, one in enumerate([change(4, "Ratio: <span>∞</span>"), change(4, "Ratio: 5"), change(0, "Joined"), change(0, "Joined: <span>x</span>"), change(2, "Uploaded 5"),
                                 change(3, "Downloaded:"), change(5, "Bonus"), change(5, "<b>Bonus: 1</b>"), first[:5], first[:2], [], change(2, " Uploaded: a: 5 GB")]):
        add(f"stats_{index}", page(link), {detail: info(one)})
    add("no_level", page(link), {detail: info(three=[])})
    add("no_leeching", page(link), {detail: info(four=last[:6])})
    add("leeching_text", page(link), {detail: info(four=[*last[:6], "Leeching: [x"])})
    add("one_list", page(link), {detail: page(items(first))})
    add("no_list", page(link), {detail: page("x")})
    add("detail_missing", page(link))
    add("seeders_short", page(link), {listing: page(table(line("1 GB", 3), ["", "", "", "", "", "2 GB"]))})
    for index, bar in enumerate([pages(1, "2"), pages(1, "a", "b"), pages(1, "", "b"), pages(1, "２", "b"), pages(1)]):
        add(f"pages_{index}", page(link), {listing: page(table(line("1 GB", 3)) + bar)})
    add("listing_text", page(link), {listing: "x"})
    add("no_user", page("x"))
    return cases


def torrent_leech(h):
    cases, add = runner(h, "TorrentLeech", "torrent_leech")
    top = '<span class="a centerTopBar b"><i onclick="x()"></i><i onclick="location=\'/profile/tester/view\'">我</i></span>'
    other = '<a href="/profile/other/view">别人</a>'
    detail, listing = "profile/tester/view", "profile/tester/seeding"
    blocks = ('<div class="profile-uploaded"><span>1.5 TB</span></div><div class="x profile-downloaded"><b><span>500 GB</span></b></div>'
              '<div class="profile-ratio"><span>{}</span></div><span class="total-TL-points"> 1,234.5 </span>')
    table = '<table class="profileViewTable">' + rows(["Username", " 表中名 "], [" Class ", " Power "], ["Registration date", "Thursday 2nd January 2020 03:04:05 AM"]) + "</table>"
    name = '<div class="profile-username x"> Tester </div>'
    seed = lambda size, seeders: ["", size, "", "", "", "", seeders]  # noqa: E731
    seeds = lambda *lines: page(f"<table><thead>{rows(seed('9 GB', '9'))}</thead><tbody>{rows(*lines)}</tbody></table>")  # noqa: E731
    add("full", page(other + top), {detail: page(name + blocks.format("3.07") + table), listing: seeds(seed("1.5 GB", "3"), seed("2 GB", "1,000"))})
    add("fallback_link", page(other), {"profile/other/view": page(blocks.format("∞") + table)})
    add("top_without_profile", page('<span class="centerTopBar"><i onclick="x()"></i></span>' + other), {"profile/other/view": page(name)})
    add("no_user", page("x"))
    add("empty_home", "")
    add("not_logged_in", "<html><body>/profile/tester/</body></html>")
    for index, body in enumerate(["", "x", '<div class="profile-username"> </div>' + table, '<div class="profile-usernames">x</div>', '<div class="profile-ratio">3</div>',
                                  '<table class="profileViewTable">' + rows(["Username", "<b>x</b>"], ["Registration date", "2020-01-02 03:04:05"], ["Class", ""]) + "</table>",
                                  '<span class="total-TL-points">x</span>', blocks.format("Inf.")]):
        add(f"detail_{index}", page(top), {detail: page(body)})
    add("detail_missing", page(top))
    add("seeders_short", page(top), {listing: seeds(seed("1 GB", "3"), seed("2 GB", ""))})
    add("listing_text", page(top), {listing: "x"})
    return cases


def unit3d(h):
    cases, add = runner(h, "Unit3d", "unit3d")
    link = '<a href="/users/monica/settings">设置</a>'
    detail, listing = "users/monica", "users/monica/active?perPage=100&client=&seeding=include"
    traffic = "<b> 上传量</b>: 1.5 TB <b> 下载量</b>: 500 GB 分享率: 3.07 "
    add("full", page(link + '<a href="/bonus/earnings">积分 1,234.5</a>' + traffic), {
        detail: page('<div class="content"><span class="x badge-user"> 会员 </span><h4>注册日期 2020-01-02 03:04:05</h4></div>'),
        listing: page('<table><thead><tr><th>a</th><th class="seeders">s</th><th class="size">b</th></tr></thead><tbody>'
                      + rows(["x", " 3 ", "1.5 GB"], ["x", "1,000", "2 GB"]) + '</tbody></table><ul class="pagination"><li class="active">1</li><li>2</li><li>&gt;</li></ul>'),
        f"{listing}&page=2": page(f"<table>{rows(['x', '3', '', '', '', '', '', '', '4 GB'])}</table>")})
    for index, bonus in enumerate(['<a href="/users/other/bonus/transactions/create">999</a><a href="https://a.example/users/monica/bonus/transactions/create">33,035,774</a>',
                                   '<a href="/users/monica/bonus/transactions/create">999</a><a href="/bonus/earnings">5</a>', '<a href="/bonus/earnings">无</a>',
                                   '<a href="/x?to=/users/monica/bonus/">9</a>', '<a href="http://[bad/users/monica/bonus/">9</a>']):
        add(f"bonus_{index}", page(link + bonus))
    add("bonus_without_user", page('<a href="/users/monica/bonus/transactions/create">999</a>'))
    add("nested_settings", page('<a href="/users/monica/settings/security/settings">设置</a>'))
    add("plain_settings", page('<a href="/users/settings">设置</a>'))
    add("no_user", page("x"))
    add("not_logged_in", "<html><body>x</body></html>")
    for index, body in enumerate(["<h4>註冊日期2020-01-02</h4>", "<h4>Registration date 2020-01-02 03:04</h4>", "<h4>注册日期</h4>", "<h4>注册日期 x</h4>", '<span class="badge-user"></span>']):
        add(f"detail_{index}", page(link), {detail: page(f'<div class="content">{body}</div>')})
    add("detail_text", page(link), {detail: "x"})
    for index, text in enumerate(["总上传量: 5 GB", "x上傳: 5 GB x下載: 1 GB", "子下载量: 5 GB", "x上传量<b>: 1,024 KB", "x分享率: 无", "x分享率: 5 6", "x上传: 5"]):
        add(f"traffic_{index}", page(link + text))
    nine = lambda size, seeders: ["", seeders, "", "", "", "", "", "", size]  # noqa: E731
    head = '<table><thead><tr>{}</tr></thead><tbody>{}</tbody></table>'
    for index, body in enumerate([f"<table>{rows(nine('1 GB', '3'), nine('', ''))}</table>", f"<table>{rows(nine('1 GB', '3'), ['x'])}</table>", f"<table>{rows(['', '3'], nine('1 GB', '4'))}</table>",
                                  head.format('<th class="size">a</th><th class="file-size">b</th><th class="seeders">c</th><th class="x-seeders">d</th>', rows(["1 GB", "2", "3", "4"])),
                                  head.format("<th>a</th><th class='seeders'>c</th>", rows(nine("1 GB", "5"))), "x"]):
        add(f"listing_{index}", page(link), {listing: page(body)})
    return cases
