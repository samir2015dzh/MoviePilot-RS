"""高清杜比：``/torrent/search`` 与 ``/user/data``。"""

PARSER = "HDDolby"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="杜比", apikey="dolby-key", **overrides)

    def item(**overrides):
        return {"id": 11, "promotion_time_type": 0, "promotion_until": "0000-00-00 00:00:00", "category": 402, "leechers": 1,
                "seeders": 2, "name": "Show.S01", "small_descr": "副标题", "times_completed": 3, "size": 33665425886,
                "added": "2026-02-18 19:47:56", "hr": 0, "tags": "gf;db;none", "downhash": "h1", **overrides}

    promotions = [item(id=20 + n, promotion_time_type=n) for n in range(9)]
    flags = [item(id=40 + n, hr=v) for n, v in enumerate([1, "1", "0", "", None, True, "Yes", -1])]
    ok = h.reply({"status": 0, "data": [
        item(), item(id=12, category=401, tags=""), item(id=13, category=405), item(id=14, category=499, name=None, size=None),
        item(id=15, category="401", promotion_time_type="2"), *promotions, *flags]})
    no_tags = item()
    del no_tags["tags"], no_tags["downhash"], no_tags["hr"]
    user = h.reply({"status": 0, "data": {"id": 1}})
    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1, timeout=40), ok, keyword="流浪地球", page=2),
        h.search("movie", site(), ok, keyword="x", mtype="movie"), h.search("tv", site(), ok, keyword="x", mtype="tv"),
        h.search("cat", site(), ok, keyword="x", mtype="tv", cat="401, 403"), h.search("bad_cat", site(), ok, cat="a"),
        h.search("api_url", site(api_url="https://api.example.net:8443/v2/", cookie=None), ok),
        h.search("missing_fields", site(), h.reply({"data": [no_tags]})), h.search("null_tags", site(), h.reply({"data": [item(tags=None)]})),
        h.search("empty", site(), h.reply({"data": []})), h.search("null_data", site(), h.reply({"data": None})),
        h.search("business", site(), h.reply({"error": {"message": "key"}})), h.search("text_error", site(), h.reply({"error": "x"})),
        h.search("http_403", site(), h.reply({}, 403)), h.search("no_response", site(), h.FAIL),
        h.search("not_json", site(), h.html("<p>x</p>")), h.search("list", site(), h.reply([])),
        h.search("no_key", h.site(PARSER), ok), h.page_size(site()),
        h.connection("ok", site(), user), h.connection("proxy", site(proxy=1, ua=None), user),
        h.connection("expired", site(), h.reply({"status": 1})), h.connection("list_body", site(), h.reply([])),
        h.connection("http_500", site(), h.reply({}, 500)), h.connection("no_response", site(), h.FAIL),
        h.connection("not_json", site(), h.html("x")), h.connection("no_key", h.site(PARSER), user),
        h.connection("custom_host", site(api_url="https://api.example.net:8443/v2"), h.FAIL),
        h.restore("restore", site(), {"page_url": h.BASE + "details.php?id=11", "enclosure": "https://pt.example.org/x"}),
    ]
