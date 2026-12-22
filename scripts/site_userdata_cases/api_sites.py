"""接口型站点：ColaPT、FluxTorrent、高清视界、高清杜比、馒头、猪猪、Rousi、SunnyPT、TNode、YemaPT。"""

import json

KEY = "synthetic-key"


def scenarios(h):
    return [*colapt(h), *fluxtorrent(h), *hdarea(h), *hddolby(h), *mtorrent(h), *piggo(h), *rousi(h), *sunnypt(h), *tnode(h), *yema(h)]


def runner(h, schema, prefix, **defaults):
    """返回收集用例的列表与追加函数；``pages`` 的值可以是任意 JSON，自动包成应答。"""
    cases = []
    site = {**h.site(schema), "cookie": "", "apikey": KEY, "token": "", **defaults}

    def spec(value):
        is_reply = isinstance(value, dict) and ("status" in value and "headers" in value or value.get("fail"))
        return value if is_reply or isinstance(value, str) else h.reply(value)

    def add(name, pages, *, messages=True, **overrides):
        routes = {url: [spec(v) for v in value.args] if isinstance(value, Seq) else spec(value) for url, value in pages.items()}
        cases.append(h.case(f"{prefix}_{name}", {**site, **overrides}, routes, messages=messages))

    return cases, add


class Seq:
    """同一地址按到达顺序应答。"""

    def __init__(self, *args):
        self.args = args


def broken(h):
    """各站共用的无效响应。"""
    return {"empty": h.reply(None), "list": [1], "text": h.html("<html>x</html>"), "no_response": h.FAIL, "http_500": h.reply({"message": "x"}, 500),
            "http_404": h.reply({}, 404), "http_401": h.reply({"code": 401, "message": f"bad {KEY}"}, 401), "http_429": h.reply({"code": 429, "message": "请求过于频繁"}, 429),
            "http_403": h.reply({"code": 403}, 403), "empty_object": {}}


def without(data, key):
    return {k: v for k, v in data.items() if k != key}


def colapt(h):
    cases, add = runner(h, "ColaPT", "colapt", token="unused", cookie="a=b")
    stats = {"user": {"id": 42, "username": "tester"}, "joined_at": "2020-01-02T03:04:05Z", "billed_uploaded_bytes": "5368709120",
             "billed_downloaded_bytes": "1073741824", "completions": 9, "seeding": 2, "leeching": 1, "seeding_bytes": "2147483648", "ratio": "5.0000",
             "points_balance": "12.5000", "class_name": "工作组", "unread_messages": 3}
    path = "api/v1/me/stats"
    add("full", {path: stats})
    add("api_url", {"https://api.custom.test/v1/me/stats": stats}, api_url="https://api.custom.test/v1/")
    add("key_padded", {path: stats}, apikey=f" {KEY} ", proxy=1)
    add("no_key", {path: stats}, apikey="")
    add("blank_key", {path: stats}, apikey="  ")
    for name, reply in broken(h).items():
        add(name, {path: reply})
    for key in stats:
        add(f"missing_{key}", {path: without(stats, key)})
    values = [("user", None), ("user", {"id": 0, "username": "u"}), ("user", {"id": True, "username": "u"}), ("user", {"id": "7", "username": " u "}), ("user", {"id": 1, "username": " "}),
              ("user", {"id": 1, "username": 42}), ("joined_at", None), ("joined_at", "yesterday"), ("joined_at", "2020-01-02T03:04:05"), ("billed_uploaded_bytes", None),
              ("billed_downloaded_bytes", "-1"), ("billed_uploaded_bytes", 1.5), ("billed_uploaded_bytes", "01"), ("billed_uploaded_bytes", 7), ("ratio", None), ("ratio", "inf"), ("ratio", 5),
              ("ratio", "-1"), ("ratio", "0.1234"), ("points_balance", "nan"), ("points_balance", "-3.5"), ("points_balance", None), ("class_name", ["x"]), ("class_name", None), ("class_name", ""),
              ("seeding", 1.5), ("seeding_bytes", "-1"), ("seeding_bytes", None), ("unread_messages", True), ("completions", -1)]
    for index, (key, value) in enumerate(values):
        add(f"value_{index}", {path: {**stats, key: value}})
    for index, (status, code, more) in enumerate([(401, "invalid_credentials", {}), (403, "api_key_scope_denied", {}), (403, "permission_denied", {}), (429, "rate_limited", {"retry_after": 30}),
                                                  (429, "rate_limited", {}), (503, "service_unavailable", {}), (200, "password_change_required", {})]):
        add(f"error_{index}", {path: h.reply({"error": {"code": code, "message": f"说明 {KEY}", **more}}, status)})
    return cases


def hdarea(h):
    cases, add = runner(h, "HDArea", "hdarea", token="unused", cookie="a=b")
    data = {"id": 42, "username": "tester", "class": 4, "class_name": "Power User", "enabled": True, "added": "2020-01-02 03:04:05", "uploaded": 5368709120,
            "downloaded": 1073741824, "share_ratio": 5.25, "seedbonus": 12.5, "seeding_count": 2, "seeding_size": 2147483648, "leeching_count": 1,
            "uploaded_torrents_count": 7, "completed_torrents_count": 9, "unread_messages_count": 3}
    path = "api/v1/user/profile"
    ok = lambda item: {"success": True, "code": 0, "message": "OK", "data": item}  # noqa: E731
    add("full", {path: ok(data)})
    add("api_url", {"https://api.custom.test/v1/user/profile": ok(data)}, api_url="https://api.custom.test/v1/", proxy=1)
    add("no_key", {}, apikey="")
    for name, reply in broken(h).items():
        add(name, {path: reply})
    for index, payload in enumerate([{"success": False, "code": 0, "message": "拒绝"}, {"success": True, "code": 3, "data": data}, {"success": True, "code": "0", "data": data},
                                     {"success": True, "code": 0, "data": []}, {"success": 1, "code": 0, "data": data}]):
        add(f"payload_{index}", {path: payload})
    for key in data:
        add(f"missing_{key}", {path: ok(without(data, key))})
    values = [("id", 0), ("id", True), ("id", "9"), ("username", " "), ("username", 42), ("enabled", False), ("enabled", None), ("uploaded", None), ("downloaded", -1), ("seedbonus", "nan"),
              ("seedbonus", "7.5"), ("seedbonus", None), ("seedbonus", -1), ("share_ratio", "inf"), ("share_ratio", None), ("share_ratio", "2.5"), ("class_name", ["x"]), ("class_name", ""),
              ("seeding_count", 1.5), ("seeding_size", -1), ("unread_messages_count", True), ("unread_messages_count", None), ("uploaded_torrents_count", "x"), ("completed_torrents_count", -1),
              ("added", None), ("added", "未知"), ("added", 1577934245)]
    for index, (key, value) in enumerate(values):
        add(f"value_{index}", {path: ok({**data, key: value})})
    add("no_download", {path: ok({**data, "downloaded": 0, "share_ratio": None})})
    add("ratio_unrounded", {path: ok({**data, "downloaded": 3, "uploaded": 10, "share_ratio": None})})
    add("no_class", {path: ok({**data, "class_name": None, "class": 0})})
    return cases


def fluxtorrent(h):
    cases, add = runner(h, "FluxTorrent", "fluxtorrent")
    user = {"id": 42, "username": "tester", "class": 4, "class_name": "Power", "uploaded": 5368709120, "downloaded": 1073741824, "ratio": 5.12345, "ratio_infinite": False,
            "seedbonus": "12.5", "seeding": 3, "seeding_size": 1024, "join_at": "2020-01-02 03:04:05"}
    extra = {"seeding": 8, "seedingSize": 4096, "joinTime": 1577934245}
    path, more = "api/v1/compat/nexusphp/user.json", "api/v1/plugins/ptppUserInfo"
    ok = lambda item: {"code": 0, "message": "", "data": item}  # noqa: E731
    add("full", {path: ok(user), more: ok(extra)})
    add("token_only", {path: ok(user)}, apikey="", token="tk", proxy=1)
    add("no_token", {path: ok(user)}, apikey="")
    add("no_ua", {path: ok(user)}, ua="")
    for name, reply in broken(h).items():
        add(name, {path: reply, more: ok(extra)})
        add(f"extra_{name}", {path: ok(without(user, "seeding")), more: reply})
    for key in user:
        add(f"missing_{key}", {path: ok(without(user, key)), more: ok(extra)})
    old = {k: v for k, v in user.items() if k not in ("seeding", "seeding_size", "join_at")}
    add("old", {path: ok(old), more: ok(extra)})
    add("old_partial", {path: ok({**old, "seeding": 0, "joinTime": "2020-01-02"}), more: ok({**extra, "seeding": "9"})})
    add("old_empty_extra", {path: ok(old), more: ok({})})
    add("old_names", {path: ok({**old, "seeding": "3", "seedingSize": 9, "joinTime": 1577934245})})
    for index, (key, value) in enumerate([("ratio_infinite", True), ("ratio", None), ("ratio", "x"), ("uploaded", "x"), ("uploaded", "7"), ("class_name", None), ("seeding", None), ("id", None), ("username", 5),
                                          ("join_at", ""), ("seedbonus", None)]):
        add(f"value_{index}", {path: ok({**user, key: value}), more: ok(extra)})
    for index, payload in enumerate([{"code": 1, "message": "令牌无效"}, {"code": 1}, {"code": "0", "data": user}, {"code": False, "data": user}, {"code": 0, "data": [user]}]):
        add(f"payload_{index}", {path: payload})
    add("gateway_retry", {path: Seq(h.reply({}, 503), h.reply({}, 503), ok(user))})
    add("gateway_down", {path: h.reply({"code": 503, "message": "维护"}, 503)})
    add("extra_bad_value", {path: ok(old), more: ok({**extra, "seeding": "x"})})
    return cases


def hddolby(h):
    cases, add = runner(h, "HDDolby", "hddolby")
    api = "https://api.example.org/api/v1/"
    user = {"id": "42", "username": "tester", "added": "2020-01-02 03:04:05", "class": "3", "uploaded": "852071699418375", "downloaded": "1885536536176", "seedbonus": "99774808.5",
            "unread_messages": "0"}
    seeds = [{"size": 1024, "seeders": 3}, {"size": 2048, "seeders": 0}, {"size": 4096}]
    ok = lambda data: {"status": 0, "data": data}  # noqa: E731
    add("full", {f"{api}user/data": ok([user]), f"{api}user/peers": ok(seeds)})
    add("api_url", {"https://a.example/v2/user/data": ok([user]), "https://a.example/v2/user/peers": ok(seeds)}, api_url="https://a.example/v2/", proxy=1)
    add("no_key", {}, apikey="")
    add("token_only", {f"{api}user/data": ok([user])}, apikey="", token="x")
    for name, reply in broken(h).items():
        add(name, {f"{api}user/data": reply})
        add(f"seeds_{name}", {f"{api}user/data": ok([user]), f"{api}user/peers": reply})
    for key in user:
        add(f"missing_{key}", {f"{api}user/data": ok([without(user, key)])})
    for index, (key, value) in enumerate([("class", 3), ("class", "99"), ("class", "03"), ("class", ""), ("class", "0"), ("uploaded", "x"), ("uploaded", 5), ("downloaded", "0"), ("seedbonus", "x"), ("id", 7), ("added", 5)]):
        add(f"value_{index}", {f"{api}user/data": ok([{**user, key: value}])})
    for index, data in enumerate([[], None, {"0": user}, [[user]], "x"]):
        add(f"data_{index}", {f"{api}user/data": ok(data)})
        add(f"seeds_data_{index}", {f"{api}user/data": ok([user]), f"{api}user/peers": ok(data)})
    add("seeds_no_data", {f"{api}user/data": ok([user]), f"{api}user/peers": {"status": 0}})
    add("seeds_no_size", {f"{api}user/data": ok([user]), f"{api}user/peers": ok([{"seeders": 1}])})
    add("status_1", {f"{api}user/data": {"status": 1, "data": [user]}})
    unread = {f"{api}user/data": ok([{**user, "unread_messages": "1"}])}
    box = '<form><table><tr><td></td><td><img alt="Unread"></td><td><a href="messages.php?action=viewmessage&id=1">标题</a></td></tr></table></form>'
    mail = '<h1>标题</h1><table><tr><td>发信人</td></tr><tr><td colspan="2">正文</td></tr></table>'
    add("unread_without_cookie", unread)
    add("unread", {**unread, "messages.php?action=viewmailbox&box=1&unread=yes": box, "messages.php?action=viewmessage&id=1": mail}, cookie="a=b")
    add("unread_disabled", unread, cookie="a=b", messages=False)
    add("read_with_cookie", {f"{api}user/data": ok([user])}, cookie="a=b")
    return cases


def mtorrent(h):
    cases, add = runner(h, "MTorrent", "mtorrent")
    api = "https://api.example.org/api/"
    count = {"uploaded": "5368709120", "downloaded": "1073741824", "shareRate": "5.123", "bonus": "12.5"}
    user = {"id": "42", "username": "tester", "role": "3", "memberStatus": {"createdDate": "2020-01-02 03:04:05"}, "memberCount": count}
    ok = lambda data: {"code": "0", "data": data}  # noqa: E731
    profile, listing, status, box, read = (f"{api}member/profile", f"{api}member/getUserTorrentList", f"{api}tracker/myPeerStatus", f"{api}msg/search", f"{api}msg/markRead")
    seeds = lambda *items: ok({"data": [{"torrent": {"size": str(size), "source": source}} for size, source in items]})  # noqa: E731
    base = {profile: ok(user), listing: Seq(seeds((1024, "3"), (2048, None)), seeds((4096, "1")), seeds()), status: ok({"seeder": "3"})}
    mails = [{"id": 1, "unread": True, "title": "甲", "createdDate": "2020-01-02 03:04:05", "context": "正文"}, {"id": 2, "unread": False, "title": "乙", "createdDate": "x", "context": "y"},
             {"id": 3, "unread": True, "title": "丙", "createdDate": "x", "context": ""}, {"id": "4", "unread": True, "title": "丁", "createdDate": "x", "context": "y"}]
    add("full", {**base, box: ok({"data": mails}), read: ok(None)}, proxy=1)
    add("messages_disabled", {**base, box: ok({"data": mails})}, messages=False)
    add("no_key", base, apikey="")
    add("token_only", {}, apikey="", token="x")
    for name, reply in broken(h).items():
        add(name, {profile: reply})
        add(f"seeds_{name}", {**base, listing: reply})
        add(f"status_{name}", {**base, status: reply})
        add(f"box_{name}", {profile: ok(user), box: reply})
    for key in user:
        add(f"missing_{key}", {profile: ok(without(user, key))})
    for key in count:
        add(f"missing_count_{key}", {profile: ok({**user, "memberCount": without(count, key)})})
    for index, (key, value) in enumerate([("roleName", "自定义"), ("roleName", ""), ("role", "99"), ("role", 3), ("role", None), ("memberStatus", None), ("memberCount", None), ("id", None), ("id", "0"), ("id", 5),
                                          ("username", 5)]):
        add(f"value_{index}", {profile: ok({**user, key: value})})
    for index, (key, value) in enumerate([("uploaded", None), ("uploaded", "x"), ("shareRate", None), ("shareRate", 2), ("shareRate", 0), ("bonus", None), ("bonus", 7)]):
        add(f"count_{index}", {profile: ok({**user, "memberCount": {**count, key: value}})})
    for index, data in enumerate([None, {}, [], {"data": None}, {"data": {}}, {"data": [None, {"torrent": None}, {}, {"torrent": {}}]}, {"data": [{"torrent": {"size": "x"}}]}]):
        add(f"seeds_data_{index}", {**base, listing: Seq(ok(data), seeds())})
    for index, data in enumerate([None, {}, {"seeder": None}, {"seeder": "x"}, {"seeder": 1}, {"seeder": 2}, []]):
        add(f"status_data_{index}", {**base, status: ok(data)})
    for index, data in enumerate([{}, {"data": []}, {"data": None}, None, {"data": [5]}]):
        add(f"box_data_{index}", {profile: ok(user), box: ok(data)})
    add("code_number", {profile: {"code": 0, "data": user}})
    add("code_error", {profile: {"code": "1", "message": "x"}})
    return cases


def piggo(h):
    cases, add = runner(h, "Piggo", "piggo", cookie="a=b", api_url="https://api.example.org/v1/api/")
    user = {"id": 42, "username": "tester", "enabled": True, "class": {"id": 8, "name": "主管"}, "stats": {"uploaded": "2.50 GB", "downloaded": "1.00 GB", "bonus": 12.5}}
    api = "https://api.example.org/v1/api/"
    ok = lambda data: {"code": 0, "data": data, "msg": "ok"}  # noqa: E731
    row = lambda n, size=1024, **more: {"id": n, "size": size, "seeders": n + 1, **more}  # noqa: E731

    def listing(kind, items=(), page=1, total=None, per_page=100, **more):
        total = len(items) if total is None else total
        return {"kind": kind, "items": list(items), "page": page, "per_page": per_page, "pages": max(1, (total + per_page - 1) // per_page), "total": total, **more}

    def full(name, profile=user, pages=None, **overrides):
        pages = [listing("seeding", [row(1), row(2, 2048)]), listing("leeching", [row(3, 8192)])] if pages is None else pages
        add(name, {f"{api}me": ok({"user": profile}), f"{api}me/torrents": Seq(*(p if "status" in p else ok(p) for p in pages))}, **overrides)

    full("full", proxy=1)
    full("token", apikey="", token="tk")
    full("no_token", apikey=" ", token="")
    full("paged", pages=[listing("seeding", [row(1)], total=2, per_page=1), listing("seeding", [row(2)], 2, total=2, per_page=1), listing("leeching", [row(3)], total=2, per_page=1),
                         listing("leeching", [row(4)], 2, total=2, per_page=1)])
    full("empty_lists", pages=[listing("seeding", pages=0), listing("leeching")])
    for name, reply in broken(h).items():
        add(name, {f"{api}me": reply})
        full(f"list_{name}", pages=[listing("seeding"), reply if isinstance(reply, dict) and "status" in reply else h.reply(reply)])
    add("notice", {f"{api}me": h.reply({"code": 0, "data": {"code": "notice_unread", "notice_gate": {"title": "公告"}}}, 403)})
    for key in ("id", "username", "enabled", "class", "stats"):
        full(f"missing_{key}", without(user, key))
    for index, (key, value) in enumerate([("id", True), ("id", -1), ("id", "7"), ("username", 42), ("username", " "), ("enabled", False), ("stats", []), ("class", {}), ("class", []), ("class", {"name": 5}),
                                          ("stats", {"uploaded": 0, "downloaded": 0}), ("stats", {"uploaded": 1, "downloaded": 0}), ("stats", {"uploaded": 10, "downloaded": 3}),
                                          ("stats", {"uploaded": "invalid", "downloaded": 0}), ("stats", {"downloaded": 0}), ("stats", {"uploaded": "1,024.5 KiB", "downloaded": "3 b"}),
                                          ("stats", {"uploaded": 5, "downloaded": 2000}), ("stats", {"uploaded": 0, "downloaded": 0, "bonus": "nan"}), ("stats", {"uploaded": 0, "downloaded": 0, "bonus": []}),
                                          ("stats", {"uploaded": 0, "downloaded": 0, "bonus": None}), ("stats", {"uploaded": 0, "downloaded": 0, "bonus": "7.5"}), ("stats", {"uploaded": -1, "downloaded": 0})]):
        full(f"value_{index}", {**user, key: value})
    for index, change in enumerate([{"pages": 9}, {"per_page": 101}, {"per_page": 0}, {"total": -1}, {"page": 0}, {"page": "1"}, {"items": None}, {"items": [{}]}, {"items": [None]}, {"kind": "leeching"},
                                    {"items": [{"id": 1, "size": -1}]}, {"items": [{"id": 1, "size": 1, "seeders": "invalid"}]}, {"items": [{"id": "1", "size": "5"}]}, {"items": []}]):
        full(f"page_{index}", pages=[{**listing("seeding", [row(1)]), **change}, listing("leeching")])
    first = listing("seeding", [row(1)], total=2, per_page=1)
    for index, change in enumerate([{"page": 1}, {"total": 3, "pages": 3}, {"items": []}, {"items": [row(1)]}, {"per_page": 2, "pages": 1}]):
        full(f"second_page_{index}", pages=[first, {**listing("seeding", [row(2)], 2, total=2, per_page=1), **change}, listing("leeching")])
    return cases


def rousi(h):
    cases, add = runner(h, "RousiPro", "rousi")
    user = {"id": 42, "username": "tester", "level_text": "Lv.5", "role_text": "用户", "registered_at": "2020-01-02T03:04:05Z", "uploaded": 5368709120, "downloaded": 1073741824, "ratio": 5.128, "karma": 1000.5,
            "seeding_leeching_data": {"seeding_count": 10, "seeding_size": 1024, "leeching_count": 2, "leeching_size": 2048}}
    ok = lambda data: {"code": 0, "message": "success", "data": data}  # noqa: E731
    path, read = "https://example.org/api/v1/profile", "https://example.org/api/messages/read-all"
    box = lambda page: f"https://example.org/api/messages?page={page}&page_size=100&unread_only=true"  # noqa: E731
    mail = lambda n, **more: {"id": n, "title": f"标题{n}", "created_at": "2020-01-02 03:04:05", "content": "正文", **more}  # noqa: E731
    add("full", {path: ok(user)}, proxy=1)
    add("no_key", {path: ok(user)}, apikey="")
    add("no_key_token", {path: ok(user)}, apikey=None, token="x")
    for name, reply in broken(h).items():
        add(name, {path: reply})
        add(f"box_{name}", {path: ok(user), box(0): reply, read: ok(None)}, token="Bearer tk")
    for key in user:
        add(f"missing_{key}", {path: ok(without(user, key))})
    for index, (key, value) in enumerate([("level_text", ""), ("registered_at", 1577934245), ("registered_at", ""), ("registered_at", "未知"), ("registered_at", "未知的很长很长很长很长很长很长很长的时间"), ("ratio", "2.345"),
                                          ("ratio", "x"), ("karma", None), ("uploaded", "x"), ("seeding_leeching_data", None), ("seeding_leeching_data", {}), ("id", None), ("username", None)]):
        add(f"value_{index}", {path: ok({**user, key: value})})
    for index, payload in enumerate([{"code": 1, "message": "无效"}, {"code": 1}, {"code": 1, "message": 5}, {"data": user}, {"code": 0, "data": [user]}, {"code": False, "data": user}]):
        add(f"payload_{index}", {path: payload})
    add("messages", {path: ok(user), box(0): ok({"messages": [mail(1)], "total_pages": 3}), box(1): ok({"messages": [mail(2, content=None, created_at=None)]}), box(2): h.reply({}, 500), read: ok(None)}, token="tk")
    add("messages_empty", {path: ok(user), box(0): ok({"messages": [], "total_pages": 0})}, token="tk")
    add("messages_no_data", {path: ok(user), box(0): ok(None)}, token="tk")
    add("messages_bad_code", {path: ok(user), box(0): {"messages": []}}, token="tk")
    add("messages_disabled", {path: ok(user)}, token="tk", messages=False)
    return cases


def sunnypt(h):
    cases, add = runner(h, "SunnyPT", "sunnypt", api_url="https://api.example.org/api/v1/mp")
    api = "https://api.example.org/api/v1/mp/"
    user = {"id": 42, "username": "tester", "level": "Power", "class": 4, "registered_at": "2020-01-02T03:04:05Z", "uploaded": "5368709120", "downloaded": 1073741824, "ratio": 5.1235, "bonus": "12.5",
            "seeding_count": 3, "seeding_size": 1024, "leeching_count": 1, "leeching_size": 2048, "unread_messages": 2}
    ok = lambda data: {"code": 0, "msg": "", "data": data}  # noqa: E731
    path, box = f"{api}profile", lambda page: f"{api}messages?unread_only=true&page={page}&page_size=100"  # noqa: E731
    mail = lambda n, **more: {"id": n, "unread": True, "title": f"标题{n}", "content": "正文", "created_at": "2020-01-02 03:04:05", **more}  # noqa: E731
    none = {box(1): ok({"unread_count": 0, "items": []})}
    add("full", {path: ok(user), box(1): ok({"unread_count": 3, "items": [mail(1), mail(2, id=None), None, mail(3, unread=False)], "has_more": True}),
                 box(2): ok({"unread_count": 3, "items": [mail(4, title=""), mail(5, created_at=None), mail("a")], "has_more": False})}, proxy=1)
    add("default_api", {"https://api.sunnypt.top/api/v1/mp/profile": ok(user)}, api_url=None, messages=False)
    add("no_key", {path: ok(user)}, apikey="")
    for name, reply in broken(h).items():
        add(name, {path: reply, **none})
        add(f"box_{name}", {path: ok(user), box(1): reply})
    for key in user:
        add(f"missing_{key}", {path: ok(without(user, key)), **none})
    for index, (key, value) in enumerate([("ratio", None), ("ratio", 2.0005), ("ratio", 0.0015), ("ratio", 1.2344999), ("ratio", "3.99951"), ("ratio", -1.23456), ("ratio", 1e20), ("ratio", 1e-7), ("ratio", "x"),
                                          ("level", ""), ("bonus", "x"), ("uploaded", "1.5"), ("uploaded", 1.5), ("registered_at", 1577934245), ("registered_at", None), ("id", "abc"), ("username", 5)]):
        add(f"value_{index}", {path: ok({**user, key: value})}, messages=False)
    for index, payload in enumerate([{"code": "0", "data": user}, {"code": 1, "msg": "无效"}, {"code": 1}, {"code": 0, "data": [user]}, {"code": 0, "data": {}}, {"data": user}]):
        add(f"payload_{index}", {path: payload}, messages=False)
    for index, data in enumerate([None, {}, {"items": None}, {"unread_count": "x"}, {"unread_count": 1, "items": [mail(1)], "has_more": True}]):
        add(f"box_data_{index}", {path: ok(user), box(1): ok(data)})
    return cases


def tnode(h):
    cases, add = runner(h, "TNode", "tnode", cookie="a=b", apikey="")
    home = '<html><head><meta name="x-csrf-token" content="tok#1"></head><body>首页</body></html>'
    user = {"id": 42, "username": "tester", "class": {"id": 1, "name": "Power"}, "regTime": 1577934245, "upload": 5368709120, "download": 1073741824, "bonus": 12.5, "unreadAdmin": 1, "unreadInbox": 2,
            "unreadSystem": 0}
    detail, listing = "api/user/getMainInfo", "api/user/listTorrentActivity?id=&type=seeding&page=1&size=20000"
    text = lambda data: h.html(json.dumps(data, ensure_ascii=False))  # noqa: E731
    ok = lambda data: h.reply({"status": 200, "data": data})  # noqa: E731
    seeds = ok({"torrents": [{"size": 1024, "seeding": 3}, {"size": 2048}, {"seeding": 4}]})
    add("full", {"": home, detail: ok(user), listing: seeds}, proxy=1)
    add("no_csrf", {"": "<html><body>x</body></html>", detail: ok(user)})
    add("empty_home", {"": ""})
    for name, reply in broken(h).items():
        add(name, {"": home, detail: reply})
        add(f"seeds_{name}", {"": home, detail: ok(user), listing: reply})
    for key in user:
        add(f"missing_{key}", {"": home, detail: ok(without(user, key))})
    for index, (key, value) in enumerate([("regTime", "2020-01-02 03:04:05"), ("regTime", None), ("upload", None), ("upload", "5"), ("download", 0), ("download", None), ("class", None), ("class", {}), ("bonus", None),
                                          ("unreadInbox", None), ("id", None), ("username", None)]):
        add(f"value_{index}", {"": home, detail: ok({**user, key: value})})
    add("status_text", {"": home, detail: text({"status": "200", "data": user})})
    add("status_403", {"": home, detail: text({"status": 403})})
    add("no_data", {"": home, detail: text({"status": 200})})
    for index, data in enumerate([None, {}, {"torrents": None}, {"torrents": [5]}, {"torrents": [{"size": None}]}]):
        add(f"seeds_data_{index}", {"": home, detail: ok(user), listing: ok(data)})
    return cases


def yema(h):
    cases, add = runner(h, "Yema", "yema")
    user = {"id": 42, "name": "tester", "level": 3, "registerTime": "2020-01-02 03:04:05", "promotionUploadSize": 5368709120, "promotionDownloadSize": 1073741824, "bonus": 12.5}
    path = "openApi/user/fetchBasicInfo.json"
    ok = lambda data: {"success": True, "data": data}  # noqa: E731
    add("full", {path: ok(user)}, proxy=1)
    add("no_key", {path: ok(user)}, apikey="")
    add("token_only", {path: ok(user)}, apikey=None, token="x")
    add("bad_key", {path: ok(user)}, apikey="密钥")
    for name, reply in broken(h).items():
        add(name, {path: reply})
    for key in user:
        add(f"missing_{key}", {path: ok(without(user, key))})
    for index, (key, value) in enumerate([("level", None), ("level", "VIP"), ("level", 0), ("registerTime", 1577934245), ("registerTime", None), ("promotionUploadSize", "7"), ("promotionUploadSize", "x"),
                                          ("promotionDownloadSize", 0), ("bonus", "x"), ("bonus", None), ("bonus", "3.5"), ("id", None), ("name", 5), ("registerTime", "未知")]):
        add(f"value_{index}", {path: ok({**user, key: value})})
    for index, payload in enumerate([{"success": False, "errorMessage": "无效"}, {"success": False}, {"success": True}, {"success": True, "data": [user]}, {"success": 1, "data": user}]):
        add(f"payload_{index}", {path: payload})
    return cases
