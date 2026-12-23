"""替身共用的合成媒体资料：剧集与电影、TMDB 应答、图片。全部是虚构内容。"""

import re
import struct
import zlib

SHOWS: dict[int, dict] = {}
MOVIES: dict[int, dict] = {}
GENRES = [{"id": 18, "name": "剧情"}]


def add_show(tmdb_id, name, english, year, episodes=2, seasons=1, airing=False):
    SHOWS[tmdb_id] = {
        "id": tmdb_id, "name": name, "english": english, "year": year,
        "episodes": episodes, "seasons": seasons, "airing": airing,
    }


def add_movie(tmdb_id, name, english, year):
    MOVIES[tmdb_id] = {"id": tmdb_id, "name": name, "english": english, "year": year}


add_show(202, "长夜列车", "Night Train", 2023)
add_show(203, "星港日志", "Harbor Log", 2026, episodes=8, airing=True)
add_show(204, "雾中灯塔", "Misty Lighthouse", 2021, episodes=3, seasons=2)
add_movie(301, "远山灯火", "Distant Lights", 2022)
add_movie(302, "逆流而上", "Upstream Again", 2024)
# 主程序测试 TMDB 连接时固定查询这个编号
add_movie(550, "连通测试片", "Connection Test Film", 1999)


def png(path, width=300, height=450):
    """按路径取色的纯色 PNG，内容合规、能被解码。"""
    color = zlib.crc32(path.encode())
    row = b"\0" + bytes([color & 0xFF, color >> 8 & 0xFF, color >> 16 & 0xFF]) * width

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(row * height, 9))
            + chunk(b"IEND", b""))


def _credits(tmdb_id):
    person = {"id": 9001, "name": "林远", "original_name": "Lin Yuan", "profile_path": "/person9001.jpg",
              "gender": 1, "known_for_department": "Acting", "popularity": 1.0, "adult": False}
    return {"id": tmdb_id, "cast": [{**person, "character": "列车长", "order": 0, "credit_id": "c1"}],
            "crew": [{**person, "id": 9002, "name": "沈河", "job": "Director", "department": "Directing",
                      "credit_id": "c2"}]}


def _brief(item, kind):
    common = {
        "id": item["id"], "media_type": kind, "overview": f"《{item['name']}》的合成简介。", "genre_ids": [18],
        "poster_path": f"/poster{item['id']}.jpg", "backdrop_path": f"/backdrop{item['id']}.jpg",
        "vote_average": 8.0, "vote_count": 100, "popularity": 10.0, "original_language": "zh", "adult": False,
    }
    date = f"{item['year']}-05-01"
    if kind == "tv":
        return {**common, "name": item["name"], "original_name": item["name"], "first_air_date": date,
                "origin_country": ["CN"]}
    return {**common, "title": item["name"], "original_title": item["name"], "release_date": date, "video": False}


def _page(items):
    return {"page": 1, "results": items, "total_pages": 1, "total_results": len(items)}


def _episode(show, season, number):
    return {
        "id": show["id"] * 1000 + season * 100 + number, "episode_number": number, "season_number": season,
        "show_id": show["id"], "name": f"第 {number} 集", "overview": f"第 {number} 集的合成简介。",
        # 正在播出的剧集最后几集还没有播
        "air_date": "2099-01-01" if show["airing"] and number > 4 else f"{show['year'] + season - 1}-05-{number % 28 + 1:02}",
        "runtime": 45, "still_path": f"/still{show['id']}-{season}-{number}.jpg", "vote_average": 8.0,
        "vote_count": 3, "crew": [], "guest_stars": [],
    }


def _season_brief(show, season):
    return {"id": show["id"] * 10 + season, "season_number": season, "episode_count": show["episodes"],
            "name": f"第 {season} 季", "overview": "", "poster_path": f"/season{show['id']}-{season}.jpg",
            "air_date": f"{show['year'] + season - 1}-05-01", "vote_average": 8.0}


def _titles(item):
    return [{"iso_3166_1": "US", "title": item["english"], "type": "", "name": item["english"]}]


def _detail(item, kind):
    detail = {
        **_brief(item, kind), "genres": GENRES, "images": {"posters": [], "backdrops": [], "logos": []},
        "credits": _credits(item["id"]), "production_countries": [{"iso_3166_1": "CN", "name": "China"}],
        "spoken_languages": [], "production_companies": [], "homepage": "", "tagline": "",
        "alternative_titles": {"titles": _titles(item), "results": _titles(item)},
        "translations": {"translations": [
            {"iso_3166_1": "US", "iso_639_1": "en", "name": "English", "english_name": "English",
             "data": {"title": item["english"], "name": item["english"], "overview": ""}}]},
        "external_ids": {"imdb_id": f"tt{item['id']:07}", "tvdb_id": item["id"] + 100},
        "keywords": {"keywords": [], "results": []}, "content_ratings": {"results": []},
        "release_dates": {"results": []}, "videos": {"results": []},
    }
    detail.pop("genre_ids")
    detail.pop("media_type")
    if kind == "tv":
        seasons = range(1, item["seasons"] + 1)
        detail |= {
            "seasons": [_season_brief(item, season) for season in seasons], "number_of_seasons": item["seasons"],
            "number_of_episodes": item["episodes"] * item["seasons"], "networks": [], "created_by": [],
            "status": "Returning Series" if item["airing"] else "Ended", "type": "Scripted", "in_production": item["airing"],
            "episode_run_time": [45], "languages": ["zh"], "last_air_date": f"{item['year']}-05-28",
            "last_episode_to_air": _episode(item, item["seasons"], 4 if item["airing"] else item["episodes"]),
            "next_episode_to_air": _episode(item, 1, 5) if item["airing"] else None,
        }
    else:
        detail |= {"imdb_id": f"tt{item['id']:07}", "runtime": 120, "status": "Released", "budget": 0, "revenue": 0,
                   "belongs_to_collection": None}
    return detail


def _matches(item, query):
    query = re.sub(r"\W+", " ", query).strip().lower()
    return bool(query) and any(query in re.sub(r"\W+", " ", item[key]).lower() for key in ("name", "english"))


def tmdb(path, args):
    """TMDB 接口的应答：（状态码，正文）。"""
    parts = [part for part in path.removeprefix("/3").split("/") if part]
    found = {"tv": SHOWS, "movie": MOVIES}
    page = int(args.get("page") or 1)
    if parts[:1] == ["search"]:
        kinds = {"tv": ["tv"], "movie": ["movie"], "multi": ["movie", "tv"]}.get(parts[1], [])
        hits = [_brief(item, kind) for kind in kinds for item in found[kind].values() if _matches(item, args.get("query", ""))]
        return 200, _page(hits if page == 1 else [])
    if parts[:1] in (["trending"], ["discover"]) or parts in (["movie", "popular"], ["tv", "popular"], ["movie", "now_playing"]):
        kinds = [kind for kind in ("movie", "tv") if kind in parts] or ["movie", "tv"]
        hits = [_brief(item, kind) for kind in kinds for item in list(found[kind].values())[:20]]
        return 200, _page(hits if page == 1 else [])
    if parts[:2] == ["tv", "episode_group"]:
        # 两集的次序与播出相反
        episodes = [{**_episode(SHOWS[202], 1, number), "order": 2 - number, "name": f"改编 {number}", "overview": f"改编简介 {number}",
                     "vote_average": 9.0} for number in (2, 1)]
        return 200, {"id": "g202", "name": "故事次序", "groups": [{"id": "p1", "name": "第一部", "order": 1, "episodes": episodes}]}
    if len(parts) >= 2 and parts[0] in found and parts[1].isdigit():
        kind, item = parts[0], found[parts[0]].get(int(parts[1]))
        if item is None:
            return 404, {"success": False, "status_code": 34, "status_message": "The resource you requested could not be found."}
        rest = parts[2:]
        if not rest:
            return 200, _detail(item, kind)
        if rest == ["images"]:
            return 200, {"id": item["id"], "posters": [], "backdrops": [], "logos": []}
        if rest in (["credits"], ["aggregate_credits"]):
            return 200, _credits(item["id"])
        if rest in (["similar"], ["recommendations"]):
            others = [_brief(other, kind) for other in found[kind].values() if other is not item]
            return 200, _page(others[:10] if page == 1 else [])
        if rest == ["external_ids"]:
            return 200, _detail(item, kind)["external_ids"]
        if kind == "tv" and rest == ["episode_groups"]:
            group = {"id": "g202", "name": "故事次序", "description": "", "group_count": 1, "episode_count": 2, "type": 1}
            return 200, {"id": item["id"], "results": [group] if item["id"] == 202 else []}
        if kind == "tv" and rest[0] == "season" and rest[1].isdigit():
            season = int(rest[1])
            if not 1 <= season <= item["seasons"]:
                return 404, {"success": False, "status_code": 34}
            episodes = [_episode(item, season, number) for number in range(1, item["episodes"] + 1)]
            if rest[2:3] == ["episode"] and rest[3].isdigit() and 1 <= int(rest[3]) <= item["episodes"]:
                return 200, episodes[int(rest[3]) - 1]
            return 200, {**_season_brief(item, season), "_id": "s", "episodes": episodes, "credits": _credits(item["id"])}
        return 200, {"id": item["id"], "results": []}
    if parts[:1] == ["person"] and len(parts) >= 2:
        person = _credits(0)["cast"][0]
        if len(parts) == 2:
            return 200, {**person, "id": int(parts[1]), "biography": "合成人物。", "birthday": "1980-01-01", "also_known_as": []}
        return 200, {"id": int(parts[1]), "cast": [_brief(show, "tv") for show in list(SHOWS.values())[:10]], "crew": []}
    if parts[:1] == ["genre"]:
        return 200, {"genres": GENRES}
    if parts[:1] == ["find"]:
        return 200, {"movie_results": [], "tv_results": [], "person_results": []}
    if parts[:1] == ["configuration"]:
        return 200, {"images": {"base_url": "http://image.tmdb.org/t/p/", "secure_base_url": "https://image.tmdb.org/t/p/"}}
    return 404, {"success": False, "status_code": 34, "status_message": "The resource you requested could not be found."}
