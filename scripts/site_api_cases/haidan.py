"""海胆：``torrents.php?isapi=1``。"""

PARSER = "Haidan"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="海胆", **overrides)

    def item(**overrides):
        return {"name": "Movie.One.2026.1080p", "small_descr": "副标题", "url": "https://pt.example.org/download.php?id=11",
                "added": "1767225600", "size": "2147483648", "seeders": "5", "leechers": 2, "times_completed": "9",
                "sp_state": "2", "category": 401, "group_id": 7, **overrides}

    ok = {"code": 0, "data": {
        "11": item(), "12": item(name="Show.S01", category="402", sp_state="4", added=1767225600, group_id=None),
        "13": item(name="Shared", category=404, sp_state="6"), "14": item(name="Other", category=499, sp_state="7", added="2026-01-01"),
        "15": item(name="Bare", category=None, sp_state=None, size=None, seeders=None, leechers=None, times_completed=None,
                   added=None, url=None), "16": item(sp_state=2), "17": item(sp_state="3"), "18": item(sp_state="5"),
        "19": item(sp_state="9")}}
    return [
        h.search("browse", site(), h.reply(ok)), h.search("keyword", site(ua=None, proxy=1), h.reply(ok), keyword="流浪 地球&x"),
        h.search("imdb_tv", site(timeout=40), h.reply(ok), keyword="tt1234567", mtype="tv", page=3),
        h.search("movie", site(), h.reply(ok), keyword="x", mtype="movie"), h.search("no_cookie", site(cookie=None), h.reply(ok)),
        h.search("empty", site(), h.reply({"code": 0, "data": {}})), h.search("null_data", site(), h.reply({"code": 0, "data": None})),
        h.search("empty_list", site(), h.reply({"code": 0, "data": []})), h.search("business", site(), h.reply({"code": 1, "msg": "x"})),
        h.search("missing_code", site(), h.reply({"data": {}})), h.search("http_500", site(), h.reply({}, 500)),
        h.search("no_response", site(), h.FAIL), h.search("not_json", site(), h.html("<p>x</p>")),
        h.search("bad_size", site(), h.reply({"code": 0, "data": {"1": item(size="1.5")}})),
        h.page_size(site()), h.connection("unsupported", site()),
    ]
