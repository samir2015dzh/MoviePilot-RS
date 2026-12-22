"""TorrentLeech：``torrents/browse/list`` JSON 列表。"""

PARSER = "TorrentLeech"


def scenarios(h):
    category = {"movie": [{"id": 8, "cat": "Movies"}, {"id": "9"}, {"cat": "x"}, {"id": None}, "7"], "tv": [{"id": 26}]}

    def site(**overrides):
        return h.site(PARSER, name="TL 样例", **{"category": category, **overrides})

    def item(**overrides):
        return {"fid": "11", "filename": "Movie One.torrent", "name": "Movie.One.2026.1080p", "categoryID": 8,
                "addedTimestamp": "2026-01-01 00:00:00", "size": 2147483648, "seeders": 5, "leechers": 2, "completed": 9,
                "download_multiplier": 0, "imdbID": "tt7654321", **overrides}

    ok = h.reply({"torrentList": [
        item(), item(fid=12, categoryID="26", addedTimestamp="1767225600", download_multiplier=1, imdbID=""),
        item(fid=13, categoryID=99, addedTimestamp=1767225600, download_multiplier=0.5, imdbID=None), {}]})
    bad = h.reply
    return [
        h.search("browse", site(), ok), h.search("browse_page", site(ua=None), ok, page=3),
        h.search("browse_typed", site(), ok, mtype="movie"), h.search("keyword", site(), ok, keyword="Movie One/2 & x", page=2),
        h.search("keyword_movie", site(), ok, keyword="Movie One", mtype="movie", cat="1"),
        h.search("keyword_tv", site(), ok, keyword="Show", mtype="tv"),
        h.search("keyword_no_category", site(category=None), ok, keyword="Show", mtype="tv"),
        h.search("keyword_empty_category", site(category={"movie": []}), ok, keyword="Show", mtype="movie"),
        h.search("keyword_accent", site(), ok, keyword="Amélie"), h.search("chinese", site(), ok, keyword="流浪地球"),
        h.search("timeout_without_proxy", site(timeout=40), ok), h.search("timeout_with_proxy", site(timeout=40, proxy=1), ok),
        h.search("proxy_default_timeout", site(proxy=1), ok), h.search("no_cookie", site(cookie=None), ok),
        h.search("empty", site(), bad({"torrentList": []})), h.search("missing_list", site(), bad({"numFound": 0})),
        h.search("null_list", site(), bad({"torrentList": None})), h.search("http_500", site(), h.reply({}, 500)),
        h.search("no_response", site(), h.FAIL), h.search("not_json", site(), h.html("<p>login</p>")),
        h.search("list_payload", site(), bad([])), h.search("bad_list", site(), bad({"torrentList": 5})),
        h.search("bad_item", site(), bad({"torrentList": [item(), None]})),
        h.page_size(site(), None, "", "x"), h.connection("unsupported", site()),
        h.restore("restore_keeps_enclosure", site(), {"site": 1, "torrent_id": "39", "enclosure": "https://pt.example.org/x"}),
    ]
