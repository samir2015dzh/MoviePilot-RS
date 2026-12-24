"""验收用的替身：一个进程扮演站点、TMDB 与图床、qBittorrent、Emby、Telegram 和 FlareSolverr。

按 Host 头区分身份，容器网络里用别名把这些域名都指到它。只用标准库。状态留在进程里，主容器停了也在。

    python3 stand.py --media /media --cert cert.pem --key key.pem

80 与 443 端口给主程序用；8000 端口给验收脚本用（`/publish`、`/finish`、`/state` 等，见 `Control`）。
应答的形状照仓库里的契约（contracts/qbittorrent、emby、tmdb、rss）。
"""

import argparse
import hashlib
import json
import os
import re
import ssl
import sys
import threading
import time
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, quote, unquote, urlsplit

import catalogue

COOKIE = "uid=1; pass=cookie-000000"
PASSKEY = "passkey-000000"
TELEGRAM_TOKEN = "123456:telegram-token-synthetic"
EMBY_KEY = "emby-test-api-key-0000"
QB_USER, QB_PASSWORD = "admin", "qb-test-password"
SITES = {"pt-one.test": "甲站", "pt-two.test": "乙站"}
LOCK = threading.RLock()


def bencode(value):
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    if isinstance(value, str):
        return bencode(value.encode())
    if isinstance(value, list):
        return b"l" + b"".join(map(bencode, value)) + b"e"
    return b"d" + b"".join(bencode(key) + bencode(value[key]) for key in sorted(value)) + b"e"


class World:
    """替身的全部状态。"""

    def __init__(self, media):
        self.media = Path(media)
        self.posts = []
        self.tasks = {}
        self.added = []
        self.requests = []
        self.unknown = {}
        self.edits = []
        self.sent = []
        self.updates = []
        self.webhooks = []
        self.solved = []
        self.gates = {}
        self.failures = {}
        self.categories = {}
        self.auto_finish = None
        self.count = 0

    # ---- 站点

    def publish(self, name, title="", site="pt-one.test", files=None, size=1 << 20, seeders=12, free=False,
                category=402, imdb=""):
        """发布一个种子；`files` 是目录里各文件的相对路径，没有时是单文件种子。"""
        info = {"name": name if files else f"{name}.mkv", "piece length": 1 << 20,
                "pieces": bytes([7]) * 20, "source": site}
        if files:
            info["files"] = [{"length": size, "path": path.split("/")} for path in files]
        else:
            info["length"] = size
        content = bencode({"announce": f"https://{site}/announce/4", "info": info})
        self.count += 1
        post = {"id": self.count + 10, "name": name, "title": title, "site": site, "files": files, "size": size,
                "seeders": seeders, "free": free, "category": category, "imdb": imdb, "content": content,
                "hash": hashlib.sha1(bencode(info)).hexdigest(), "date": time.strftime("%Y-%m-%d %H:%M:%S")}
        self.posts.append(post)
        return post

    def list_page(self, site, args):
        words = re.sub(r"\W+", " ", args.get("search", "")).lower().split()
        rows = []
        for post in reversed([post for post in self.posts if post["site"] == site]):
            text = re.sub(r"\W+", " ", f"{post['name']} {post['title']}").lower()
            if words and not all(word in text for word in words):
                continue
            total = post["size"] * len(post["files"] or [0])
            free = '<img class="pro_free" src="pic/trans.gif" alt="Free" />' if post["free"] else ""
            rows.append(
                f'<tr><td class="rowfollow nowrap"><a href="?cat={post["category"]}"><img alt="分类" /></a></td>'
                f'<td class="rowfollow"><table class="torrentname"><tr><td class="embedded">'
                f'<a title="{post["name"]}" href="details.php?id={post["id"]}&amp;hit=1"><b>{post["name"]}</b></a>{free}<br />'
                f'<span class="sub">{post["title"]}</span></td><td class="embedded">'
                f'<a href="download.php?id={post["id"]}&amp;passkey={PASSKEY}">下载</a></td></tr></table></td>'
                f'<td class="rowfollow">0</td><td class="rowfollow nowrap"><span title="{post["date"]}">1分</span></td>'
                f'<td class="rowfollow">{total / (1 << 20):.2f} MB</td><td class="rowfollow">{post["seeders"]}</td>'
                f'<td class="rowfollow">3</td><td class="rowfollow">45</td><td class="rowfollow">匿名</td></tr>')
            if len(rows) >= 50:
                break
        if args.get("page", "0") not in ("", "0"):
            rows = []
        return (f"<html><head><title>{SITES[site]} :: 种子</title></head><body>{self.header()}"
                '<table class="torrents"><tr><td class="colhead">类型</td><td class="colhead">标题</td></tr>'
                f"{''.join(rows)}</table></body></html>")

    @staticmethod
    def header():
        return ('<table id="info_block"><tr><td><span class="medium">欢迎回来, <a href="userdetails.php?id=42" '
                'class="PowerUser_Name"><b>tester</b></a> [<a href="logout.php">退出</a>] '
                '<font class="color_bonus">魔力值 </font>[<a href="mybonus.php">使用</a>]: 1,234.5 '
                '<font class="color_ratio">分享率：</font> 5.000 <font class="color_uploaded">上传量：</font> 5.00 TB '
                '<font class="color_downloaded"> 下载量：</font> 1.00 TB <font class="color_active">当前活动：</font> '
                '<img class="arrowup" alt="Torrents seeding" src="pic/trans.gif" />2 '
                '<img class="arrowdown" alt="Torrents leeching" src="pic/trans.gif" />0'
                '</span></td></tr></table>')

    def rss(self, site):
        items = "".join(
            f"<item><title><![CDATA[{post['name']}]]></title><link>https://{site}/details.php?id={post['id']}</link>"
            f"<description><![CDATA[{post['title']}]]></description>"
            f"<enclosure url=\"https://{site}/download.php?id={post['id']}&amp;passkey={PASSKEY}\" "
            f"length=\"{post['size']}\" type=\"application/x-bittorrent\" />"
            f"<pubDate>{time.strftime('%a, %d %b %Y %H:%M:%S +0800')}</pubDate></item>"
            for post in reversed(self.posts) if post["site"] == site)
        return f'<?xml version="1.0" encoding="utf-8"?><rss version="2.0"><channel><title>{SITES[site]}</title>{items}</channel></rss>'

    # ---- 下载器

    def add(self, form, files):
        contents = [content for _, content in files]
        for url in form.get("urls", "").split("\n"):
            identifier = parse_qs(urlsplit(url.strip()).query).get("id")
            contents += [post["content"] for post in self.posts if identifier == [str(post["id"])]]
        accepted = False
        for content in contents:
            post = next((post for post in self.posts if post["content"] == content), None)
            if post is None:
                self.unknown["未知的种子"] = self.unknown.get("未知的种子", 0) + 1
                continue
            self.added.append({"name": post["name"], "hash": post["hash"], "at": time.time(), "form": form})
            if post["hash"] in self.tasks:
                continue
            paused = form.get("paused", form.get("stopped", "")).lower() == "true"
            self.tasks[post["hash"]] = {
                "hash": post["hash"], "name": post["name"] if post["files"] else f"{post['name']}.mkv",
                "files": post["files"], "size": post["size"], "save_path": form.get("savepath") or "/media/downloads",
                "tags": [tag.strip() for tag in form.get("tags", "").split(",") if tag.strip()],
                "category": form.get("category", ""), "finished": False, "paused": paused, "added": time.time(),
                "site": post["site"], "priority": {},
            }
            accepted = True
        return "Ok." if accepted else "Fails."

    def tick(self):
        """自动完成：添加满 `auto_finish` 秒的任务写出数据并标为完成。"""
        if self.auto_finish is None:
            return
        for task in list(self.tasks.values()):
            if not task["finished"] and time.time() - task["added"] >= self.auto_finish:
                self.finish(task["hash"])

    def finish(self, only=None):
        for task in self.tasks.values():
            if task["finished"] or only not in (None, task["hash"]):
                continue
            base = Path(task["save_path"]) / task["name"]
            for path in [base / name for name in task["files"]] if task["files"] else [base]:
                path.parent.mkdir(parents=True, exist_ok=True)
                with open(path, "wb") as file:
                    file.write(hashlib.sha256(str(path).encode()).digest())
                    file.truncate(task["size"])
            task["finished"] = True

    def info(self, args):
        hashes = [item for item in args.get("hashes", "").split("|") if item and item != "all"]
        tag = args.get("tag")
        rows = []
        for task in self.tasks.values():
            if hashes and task["hash"] not in hashes:
                continue
            if tag and tag not in task["tags"]:
                continue
            if args.get("filter") == "completed" and not task["finished"]:
                continue
            if args.get("filter") == "downloading" and task["finished"]:
                continue
            total = task["size"] * len(task["files"] or [0])
            done = total if task["finished"] else total // 2
            state = ("pausedUP" if task["paused"] else "stalledUP") if task["finished"] else (
                "pausedDL" if task["paused"] else "downloading")
            rows.append({
                "added_on": int(task["added"]), "amount_left": total - done, "auto_tmm": False, "availability": 1,
                "category": task["category"], "completed": done, "completion_on": int(time.time()) if task["finished"] else 0,
                "content_path": f"{task['save_path'].rstrip('/')}/{task['name']}", "dl_limit": 0,
                "dlspeed": 0 if task["finished"] or task["paused"] else 1 << 20, "downloaded": done, "eta": 60,
                "hash": task["hash"], "infohash_v1": task["hash"], "infohash_v2": "", "magnet_uri": "",
                "max_ratio": -1, "max_seeding_time": -1, "name": task["name"], "num_complete": 1, "num_seeds": 1,
                "progress": done / total if total else 1.0, "ratio": 0.5, "ratio_limit": -2, "save_path": task["save_path"],
                "seeding_time": 60, "seeding_time_limit": -2, "size": total, "state": state,
                "tags": ", ".join(task["tags"]), "total_size": total, "tracker": f"https://{task['site']}/announce/4",
                "up_limit": 0, "uploaded": done, "upspeed": 0})
        return rows

    def files(self, args):
        task = self.tasks.get(args.get("hash"))
        names = [] if task is None else [f"{task['name']}/{name}" for name in task["files"]] if task["files"] else [task["name"]]
        return [{"availability": 1, "index": index, "is_seed": task["finished"], "name": name, "piece_range": [0, 0],
                 "priority": task["priority"].get(index, 1), "progress": 1.0 if task["finished"] else 0.5,
                 "size": task["size"]} for index, name in enumerate(names)]

    def picked(self, args):
        hashes = args.get("hashes", "").split("|")
        return [task for key, task in self.tasks.items() if key in hashes or hashes == ["all"]]

    def qbittorrent(self, handler, method, args, form, files):
        if method == "auth/login":
            if (form.get("username"), form.get("password")) != (QB_USER, QB_PASSWORD):
                return handler.text("Fails.")
            return handler.text("Ok.", headers={"Set-Cookie": "SID=sid-acceptance; HttpOnly; path=/"})
        if "SID=sid-acceptance" not in handler.headers.get("Cookie", ""):
            return handler.text("Forbidden", 403)
        args = {**args, **form}
        self.tick()
        if method == "torrents/add":
            return handler.text(self.add(form, files))
        if method == "torrents/info":
            return handler.json(self.info(args))
        if method == "torrents/files":
            return handler.json(self.files(args))
        if method in ("torrents/addTags", "torrents/removeTags"):
            for task in self.picked(args):
                for tag in [tag.strip() for tag in args.get("tags", "").split(",") if tag.strip()]:
                    task["tags"] = [old for old in task["tags"] if old != tag] + ([tag] if "add" in method else [])
            return handler.text("")
        if method == "torrents/deleteTags":
            gone = args.get("tags", "").split(",")
            for task in self.tasks.values():
                task["tags"] = [tag for tag in task["tags"] if tag not in gone]
            return handler.text("")
        if method == "torrents/tags":
            return handler.json(sorted({tag for task in self.tasks.values() for tag in task["tags"]}))
        if method == "torrents/setCategory":
            for task in self.picked(args):
                task["category"] = args.get("category", "")
            return handler.text("")
        if method == "torrents/categories":
            return handler.json(self.categories)
        if method == "torrents/createCategory":
            self.categories[args["category"]] = {"name": args["category"], "savePath": args.get("savePath", "")}
            return handler.text("")
        if method in ("torrents/pause", "torrents/stop", "torrents/resume", "torrents/start"):
            for task in self.picked(args):
                task["paused"] = method.endswith(("pause", "stop"))
            return handler.text("")
        if method == "torrents/delete":
            for task in self.picked(args):
                del self.tasks[task["hash"]]
                if args.get("deleteFiles", "").lower() == "true":
                    remove(Path(task["save_path"]) / task["name"])
            return handler.text("")
        if method == "torrents/filePrio":
            for index in args.get("id", "").split("|"):
                self.tasks[args["hash"]]["priority"][int(index)] = int(args["priority"])
            return handler.text("")
        if method == "torrents/trackers":
            # 私有种子：前三条固定来源都是“已禁用”（状态 0）
            public = [{"url": f"** [{kind}] **", "status": 0, "tier": -1, "msg": "This torrent is private", "num_peers": 0, "num_seeds": 0,
                       "num_leeches": 0, "num_downloaded": 0} for kind in ("DHT", "PeX", "LSD")]
            return handler.json([*public, {"url": "https://pt-one.test/announce/4", "status": 2, "tier": 0, "msg": "",
                                  "num_peers": 1, "num_seeds": 1, "num_leeches": 0, "num_downloaded": 1}])
        if method in ("torrents/setLocation", "torrents/recheck", "torrents/setForceStart", "torrents/addTrackers",
                      "torrents/setUploadLimit", "torrents/setDownloadLimit", "torrents/setShareLimits",
                      "transfer/setUploadLimit", "transfer/setDownloadLimit", "app/setPreferences", "app/setCookies"):
            return handler.text("")
        if method == "app/version":
            return handler.text("v4.6.7")
        if method == "app/webapiVersion":
            return handler.text("2.9.3")
        if method == "app/preferences":
            return handler.json({"save_path": "/media/downloads", "queueing_enabled": False})
        if method == "sync/maindata":
            return handler.json({"rid": 1, "full_update": True, "server_state": {"free_space_on_disk": 100 << 30}})
        if method == "transfer/info":
            return handler.json({"connection_status": "connected", "dht_nodes": 0, "dl_info_data": 1 << 30,
                                 "dl_info_speed": 1 << 20, "dl_rate_limit": 0, "up_info_data": 1 << 30,
                                 "up_info_speed": 1 << 10, "up_rate_limit": 0})
        if method in ("transfer/downloadLimit", "transfer/uploadLimit"):
            return handler.text("0")
        return handler.missing()

    # ---- 媒体服务器

    def library(self):
        """媒体库目录里的影片与剧集，按文件名归到资料里的条目。"""
        shows, movies = {}, {}
        for path in sorted((self.media / "library").rglob("*.mkv")):
            episode = re.search(r"S(\d+)E(\d+)", path.name)
            for item in (catalogue.SHOWS if episode else catalogue.MOVIES).values():
                if item["name"] in str(path):
                    if episode:
                        shows.setdefault(item["id"], {})[(int(episode[1]), int(episode[2]))] = path
                    else:
                        movies[item["id"]] = path
        return shows, movies

    @staticmethod
    def emby_item(item, kind, path):
        return {
            "Name": item["name"], "OriginalTitle": item["name"], "ServerId": "server-1",
            "Id": f"{'s' if kind == 'Series' else 'm'}{item['id']}", "Type": kind, "ProductionYear": item["year"],
            "ProviderIds": {"Tmdb": str(item["id"])}, "ParentId": "lib-tv" if kind == "Series" else "lib-movie",
            "IsFolder": kind == "Series", "Path": str(path), "Overview": "", "RunTimeTicks": 27000000000,
            "ImageTags": {"Primary": "p1"}, "BackdropImageTags": ["b1"], "DateCreated": "2026-12-01T00:00:00.0000000Z",
            "UserData": {"Played": False, "PlayCount": 0, "PlaybackPositionTicks": 0, "IsFavorite": False,
                         "UnplayedItemCount": 0}}

    def emby(self, handler, method, path, args, body):
        key = args.get("api_key") or handler.headers.get("X-Emby-Token")
        path = path.removeprefix("/emby")
        if path == "/web/index.html":
            return handler.html("<html><title>Emby</title></html>")
        if "/Images/" in path and method == "GET":
            return handler.send(200, catalogue.png(path), "image/png")
        if key != EMBY_KEY:
            return handler.json({"error": "Access token is invalid or expired."}, 401)
        shows, movies = self.library()
        series = [self.emby_item(catalogue.SHOWS[key], "Series", next(iter(found.values())).parent.parent) for key, found in shows.items()]
        films = [self.emby_item(catalogue.MOVIES[key], "Movie", path_) for key, path_ in movies.items()]
        libraries = [{"Name": "电影", "Id": "lib-movie", "CollectionType": "movies", "ServerId": "server-1", "Type": "CollectionFolder",
                      "Path": "/media/library/电影", "ImageTags": {"Primary": "p"}},
                     {"Name": "电视剧", "Id": "lib-tv", "CollectionType": "tvshows", "ServerId": "server-1", "Type": "CollectionFolder",
                      "Path": "/media/library/电视剧", "ImageTags": {"Primary": "p"}}]
        user = {"Name": "admin", "Id": "user-1", "ServerId": "server-1",
                "Policy": {"IsAdministrator": True, "EnableAllFolders": True, "EnabledFolders": []}}
        if path == "/System/Info":
            return handler.json({"Id": "server-1", "ServerName": "合成媒体库", "Version": "4.8.10.0", "WanAddress": ""})
        if path == "/Users":
            return handler.json([user])
        if path == "/Users/Query":
            return handler.json({"Items": [user], "TotalRecordCount": 1})
        if path == "/Library/SelectableMediaFolders":
            return handler.json([{"Name": item["Name"], "Id": item["Id"], "Guid": item["Id"], "SubFolders": [
                {"Name": item["Name"], "Id": item["Id"] + "-1", "Path": item["Path"]}]} for item in libraries])
        if path == "/Library/VirtualFolders/Query":
            return handler.json({"Items": [{"Name": item["Name"], "ItemId": item["Id"], "CollectionType": item["CollectionType"],
                                            "LibraryOptions": {"PathInfos": [{"Path": item["Path"], "NetworkPath": ""}]}}
                                           for item in libraries], "TotalRecordCount": 2})
        if path == "/Library/Refresh" or re.fullmatch(r"/Items/[^/]+/Refresh", path):
            self.edits.append({"path": path, "at": time.time()})
            return handler.send(204, b"")
        if path == "/Items/Counts":
            return handler.json({"MovieCount": len(films), "SeriesCount": len(series),
                                 "EpisodeCount": sum(map(len, shows.values())), "SongCount": 0})
        if path == "/Sessions":
            return handler.json([])
        if path == "/Users/user-1/Views":
            return handler.json({"Items": libraries, "TotalRecordCount": 2})
        if path in ("/Users/user-1/Items/Latest", "/Users/user-1/Items/Resume"):
            latest = (series + films)[:int(args.get("Limit") or 20)]
            return handler.json(latest if path.endswith("Latest") else {"Items": [], "TotalRecordCount": 0})
        if path in ("/Items", "/Users/user-1/Items"):
            items = series + films
            kinds = args.get("IncludeItemTypes")
            if kinds:
                items = [item for item in items if item["Type"] in kinds.split(",")]
            if args.get("SearchTerm"):
                items = [item for item in items if args["SearchTerm"] in item["Name"]]
            if args.get("ParentId"):
                items = [item for item in items if item["ParentId"] == args["ParentId"]]
            total, start = len(items), int(args.get("StartIndex") or 0)
            limit = int(args["Limit"]) if args.get("Limit") else total
            return handler.json({"Items": items[start:start + limit], "TotalRecordCount": total})
        found = re.fullmatch(r"/Shows/s(\d+)/Episodes", path)
        if found:
            episodes = [self.episode(int(found[1]), season, number) for season, number in sorted(shows.get(int(found[1]), {}))
                        if args.get("Season") in (None, "", str(season))]
            return handler.json({"Items": episodes, "TotalRecordCount": len(episodes)})
        found = re.fullmatch(r"(?:/Users/user-1)?/Items/([^/]+)(/Images/Primary)?", path)
        if found and method == "POST":
            self.edits.append({"path": path, "at": time.time(), "bytes": len(body)})
            return handler.send(204, b"")
        if found:
            episode = re.fullmatch(r"e(\d+)-(\d+)-(\d+)", found[1])
            items = {item["Id"]: item for item in series + films + libraries}
            if episode and (int(episode[2]), int(episode[3])) in shows.get(int(episode[1]), {}):
                return handler.json(self.episode(*map(int, episode.groups())))
            if found[1] in items:
                return handler.json(items[found[1]])
            return handler.json({}, 404)
        if re.fullmatch(r"/Items/[^/]+/RemoteImages", path):
            return handler.json({"Images": [], "TotalRecordCount": 0, "Providers": []})
        return handler.missing()

    @staticmethod
    def episode(show, season, number):
        return {"Id": f"e{show}-{season}-{number}", "Type": "Episode", "Name": f"第 {number} 集", "SeriesId": f"s{show}",
                "SeriesName": catalogue.SHOWS[show]["name"], "ParentIndexNumber": season, "IndexNumber": number,
                "ServerId": "server-1", "Overview": "", "LockData": False, "LockedFields": [], "ImageTags": {"Primary": "x"},
                "ProviderIds": {}}

    # ---- 通知

    def telegram(self, handler, method, args):
        if method == "getMe":
            return handler.json({"ok": True, "result": {"id": 1, "is_bot": True, "first_name": "bot", "username": "acceptance_bot"}})
        if method == "getUpdates":
            offset = int(args.get("offset") or 0)
            until = time.time() + min(int(args.get("timeout") or 0), 20)
            while True:
                with LOCK:
                    self.updates = [update for update in self.updates if update["update_id"] >= offset]
                    if self.updates or time.time() >= until:
                        return handler.json({"ok": True, "result": self.updates})
                time.sleep(0.2)
        if method.startswith(("send", "edit")) and method != "sendChatAction":
            with LOCK:
                self.sent.append({"channel": "telegram", "method": method, "target": str(args.get("chat_id")), "at": time.time(),
                                  "text": str(args.get("text") or args.get("caption") or args.get("media") or args)})
                number = len(self.sent)
            message = {"message_id": number, "date": int(time.time()), "chat": {"id": 1, "type": "private"}, "text": "x"}
            return handler.json({"ok": True, "result": [message] if method == "sendMediaGroup" else message})
        return handler.json({"ok": True, "result": True})


def remove(path):
    if path.is_dir() and not path.is_symlink():
        for child in path.iterdir():
            remove(child)
        path.rmdir()
    else:
        path.unlink(missing_ok=True)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    world: World

    def log_message(self, *args):
        pass

    def send(self, status, body, kind="text/plain; charset=utf-8", headers=None):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def text(self, body, status=200, headers=None):
        self.send(status, body.encode(), headers=headers)

    def html(self, body, status=200, headers=None):
        self.send(status, body.encode(), "text/html; charset=utf-8", headers)

    def json(self, value, status=200):
        self.send(status, json.dumps(value, ensure_ascii=False).encode(), "application/json; charset=utf-8")

    def missing(self):
        """记下没有准备应答的请求，验收结束时报告。"""
        key = f"{self.command} {self.headers.get('Host', '')}{urlsplit(self.path).path}"
        self.world.unknown[key] = self.world.unknown.get(key, 0) + 1
        self.json({"detail": "替身没有这个地址"}, 404)

    def read(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            body = b""
            while size := int(self.rfile.readline().split(b";")[0], 16):
                body += self.rfile.read(size)
                self.rfile.readline()
            self.rfile.readline()
        else:
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        kind = self.headers.get("Content-Type", "")
        form, files = {}, []
        if kind.startswith("multipart/form-data"):
            message = BytesParser().parsebytes(f"Content-Type: {kind}\r\n\r\n".encode() + body)
            for part in message.get_payload() if message.is_multipart() else []:
                name = part.get_param("name", header="content-disposition")
                content = part.get_payload(decode=True) or b""
                if part.get_filename() is None:
                    form[name] = content.decode(errors="replace")
                else:
                    files.append((name, content))
        elif kind.startswith("application/x-www-form-urlencoded"):
            form = {key: values[-1] for key, values in parse_qs(body.decode(errors="replace"), keep_blank_values=True).items()}
        elif "json" in kind and body:
            try:
                parsed = json.loads(body)
                form = parsed if isinstance(parsed, dict) else {}
            except ValueError:
                pass
        return body, form, files

    def serve(self):
        body, form, files = self.read()
        url = urlsplit(self.path)
        path = unquote(url.path)
        args = {key: values[-1] for key, values in parse_qs(url.query, keep_blank_values=True).items()}
        host = self.headers.get("Host", "").rsplit(":", 1)[0]
        world = self.world
        with LOCK:
            polling = path.endswith("/getUpdates")
            if not polling:
                world.requests.append([round(time.time(), 3), host, self.command, self.path[:300]])
                del world.requests[:-20000]
            gate = world.gates.get(path)
            left = world.failures.get(path, 0)
            if left:
                world.failures[path] = left - 1
        if left:
            return self.text("替身按要求失败", 500)
        if gate and not gate["after"]:
            gate["arrived"].set()
            gate["open"].wait(600)
            if gate.get("drop"):
                # 对方已经不在了：当作没有收到过这个请求
                self.close_connection = True
                return None
        if host.startswith("api.telegram.org") and (found := re.match(r"/bot([^/]+)/(\w+)", path)):
            if found[1] != TELEGRAM_TOKEN:
                return self.json({"ok": False, "error_code": 401, "description": "Unauthorized"}, 401)
            if gate and gate["after"]:
                original = self.send

                def held(*sent, **options):
                    gate["arrived"].set()
                    gate["open"].wait(600)
                    original(*sent, **options)

                self.send = held
            return world.telegram(self, found[2], {**args, **form})
        try:
            with LOCK:
                self.route(host, path, args, form, files, body, gate)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def route(self, host, path, args, form, files, body, gate):
        world = self.world
        if gate and gate["after"]:
            # 作用已经生效，应答要等到开闸：先生成应答，放开锁再等
            original = self.send

            def held(*sent, **options):
                gate["arrived"].set()
                LOCK.release()
                try:
                    gate["open"].wait(600)
                finally:
                    LOCK.acquire()
                original(*sent, **options)

            self.send = held
        if host == "api.themoviedb.org":
            status, answer = catalogue.tmdb(path, args)
            if status == 404 and "tv/" not in path and "movie/" not in path:
                world.unknown[f"TMDB {path}"] = world.unknown.get(f"TMDB {path}", 0) + 1
            return self.json(answer, status)
        if host in ("image.tmdb.org", "www.themoviedb.org"):
            return self.send(200, catalogue.png(path), "image/png")
        if host in SITES:
            return self.site(host, path, args)
        if host == "solver.acceptance.test" and path == "/v1":
            return self.solver(form)
        if host == "qb.acceptance.test":
            if path == "/":
                return self.html("<html></html>")
            return world.qbittorrent(self, path.removeprefix("/api/v2/"), args, form, files)
        if host == "emby.acceptance.test":
            return world.emby(self, self.command, path, args, body)
        if host == "auth.acceptance.test":
            valid = form.get("uid") == "42"
            return self.json({"ok": valid, "message": "认证成功" if valid else "用户编号不对"})
        if host == "hook.acceptance.test" and path == "/words.txt":
            return self.text("# 共享识别词\nHarbour Log => Harbor Log\n")
        if host == "hook.acceptance.test":
            world.webhooks.append({"path": path, "body": body.decode(errors="replace")[:4000], "at": time.time()})
            return self.json({"ok": True})
        return self.missing()

    def solver(self, form):
        """FlareSolverr：带着给的 Cookie 打开站点页面，把内容放进应答；记下打开过的地址。"""
        world, url = self.world, urlsplit(form.get("url", ""))
        if form.get("cmd") != "request.get" or url.hostname not in SITES:
            return self.missing()
        world.solved.append(form["url"])
        page = {}
        reply, self.html = self.html, lambda text, status=200: page.update(text=text, status=status)
        given = self.headers["Cookie"]
        del self.headers["Cookie"]
        self.headers["Cookie"] = "; ".join(f"{item['name']}={item['value']}" for item in form.get("cookies", []))
        try:
            self.site(url.hostname, url.path or "/", {key: values[-1] for key, values in parse_qs(url.query).items()})
        finally:
            self.html = reply
            del self.headers["Cookie"]
            if given is not None:
                self.headers["Cookie"] = given
        return self.json({"status": "ok", "message": "", "solution": {
            "url": form["url"], "status": page["status"], "response": page["text"], "cookies": [], "userAgent": "solver"}})

    def site(self, host, path, args):
        world = self.world
        if path == "/favicon.ico":
            return self.send(200, catalogue.png(host, 32, 32), "image/png")
        if path == "/torrentrss.php":
            return self.send(200, world.rss(host).encode(), "application/xml; charset=utf-8")
        if path == "/download.php":
            post = next((post for post in world.posts if str(post["id"]) == args.get("id")), None)
            if args.get("passkey") != PASSKEY or post is None:
                return self.html("<html><body>没有权限</body></html>", 403)
            name = quote(f"[{host}].{post['name']}.torrent")
            return self.send(200, post["content"], "application/x-bittorrent",
                             {"Content-Disposition": f"attachment; filename*=UTF-8''{name}"})
        pairs = {pair.strip() for pair in self.headers.get("Cookie", "").split(";")}
        if not set(COOKIE.split("; ")) <= pairs:
            return self.html('<html><title>登录</title><form action="takelogin.php" method="post">'
                             '<input type="text" name="username"><input type="password" name="password">'
                             '<input type="submit" value="登录"></form></html>')
        if path == "/torrents.php":
            return self.html(world.list_page(host, args))
        if path == "/details.php":
            return self.html(f"<html><body>{world.header()}<h1>种子详情</h1></body></html>")
        if path == "/attendance.php":
            return self.html(f"<html><body>{world.header()}<p>这是您的第 <b>10</b> 次签到，已连续签到 <b>3</b> 天，"
                             "本次签到获得 <b>10</b> 个魔力值。</p>签到成功</body></html>")
        if path == "/userdetails.php":
            return self.html(
                f'<html><body>{world.header()}<table><tr><td class="rowhead">加入日期</td><td class="rowfollow">'
                '2020-01-02 03:04:05 (<span title="2020-01-02 03:04:05">5年前</span>)</td></tr>'
                '<tr><td class="rowhead">等级</td><td class="rowfollow"><img alt="Power User" title="Power User" /></td></tr>'
                '<tr><td class="rowhead">传送</td><td><strong>分享率</strong>: 5.000 <strong>上传量</strong>: 5.00 TB '
                '<strong>下载量</strong>: 1.00 TB</td></tr><tr><td class="rowhead">魔力值</td><td>1,234.5</td></tr></table></body></html>')
        if path in ("/getusertorrentlistajax.php", "/getusertorrentlist.php"):
            row = ('<tr><td><img alt="剧集" /></td><td><a href="details.php?id=11"><b>Seeding</b></a></td>'
                   "<td>2.00 GB</td><td>5</td><td>1</td><td>1.00 GB</td><td>1.00 GB</td></tr>")
            return self.html("<b>2</b>条记录 <table><tr><td>类型</td><td>标题</td><td>大小</td><td>种子数</td><td>下载数</td>"
                             f"<td>上传</td><td>下载</td></tr>{row * 2}</table>")
        if path in ("/", "/index.php", "/messages.php", "/mybonus.php"):
            return self.html(f"<html><head><title>{SITES[host]}</title></head><body>{world.header()}</body></html>")
        return self.missing()

    do_GET = do_POST = do_HEAD = do_PUT = do_DELETE = serve


class Control(Handler):
    """给验收脚本用的接口：查询状态、发布种子、完成下载、设闸门与失败。"""

    def serve(self):
        world = self.world
        _, form, _ = self.read()
        action = urlsplit(self.path).path.strip("/")
        if action == "wait-gate":
            gate = world.gates.get(form["path"])
            return self.json({"arrived": bool(gate and gate["arrived"].wait(float(form.get("seconds", 60))))})
        with LOCK:
            world.tick()
            self.json(self.act(world, action, form) or {})

    @staticmethod
    def act(world, action, form):
        if action == "state":
            return {
                "tasks": [{key: task[key] for key in ("hash", "name", "save_path", "tags", "category", "finished", "paused")}
                          for task in world.tasks.values()],
                "added": world.added, "sent": world.sent, "edits": world.edits, "unknown": world.unknown,
                "webhooks": world.webhooks, "solved": world.solved, "posts": [{key: post[key] for key in ("id", "name", "site", "hash")} for post in world.posts],
                "pending_updates": len(world.updates)}
        if action == "requests":
            found = [row for row in world.requests if form.get("contains", "") in f"{row[1]}{row[3]}"]
            if form.get("clear"):
                world.requests.clear()
            return {"requests": found}
        if action == "publish":
            post = world.publish(**form)
            return {"id": post["id"], "hash": post["hash"]}
        if action == "unpublish":
            world.posts.clear()
        elif action == "finish":
            world.finish(form.get("hash"))
        elif action == "auto":
            world.auto_finish = form.get("seconds")
        elif action == "show":
            catalogue.add_show(form["id"], form["name"], form["english"], form["year"], form.get("episodes", 2))
        elif action == "gate":
            world.gates[form["path"]] = {"arrived": threading.Event(), "open": threading.Event(), "after": form.get("after", True)}
        elif action == "open":
            gate = world.gates.pop(form["path"], None)
            if gate:
                gate["drop"] = form.get("drop", False)
                gate["open"].set()
        elif action == "fail":
            world.failures[form["path"]] = form["times"]
        elif action == "telegram":
            world.updates.append(form["update"])
        elif action == "forget":
            world.sent, world.edits, world.added, world.webhooks = [], [], [], []
        elif action == "trim":
            # 长时间运行时丢掉旧记录与已完成的任务，替身自己不要一直增长
            keep = form.get("keep", 50)
            del world.sent[:-keep], world.edits[:-keep], world.added[:-keep], world.webhooks[:-keep], world.posts[:-keep], world.requests[:-2000]
            for key in list(world.tasks)[:-keep]:
                task = world.tasks.pop(key)
                remove(Path(task["save_path"]) / task["name"])
        else:
            return {"error": f"没有 {action}"}
        return None

    do_GET = do_POST = serve


class Server(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 128

    def handle_error(self, request, client_address):
        if not isinstance(sys.exc_info()[1], (ConnectionError, ssl.SSLError, TimeoutError)):
            super().handle_error(request, client_address)


class TlsServer(Server):
    """握手放在各连接的线程里做，不挡住别的连接。"""

    def __init__(self, address, handler, context):
        self.context = context
        super().__init__(address, handler)

    def finish_request(self, request, client_address):
        with self.context.wrap_socket(request, server_side=True) as wrapped:
            super().finish_request(wrapped, client_address)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--media", required=True)
    parser.add_argument("--cert", required=True)
    parser.add_argument("--key", required=True)
    options = parser.parse_args()
    os.umask(0o022)
    Handler.world = World(options.media)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(options.cert, options.key)
    for server in (Server(("", 80), Handler), TlsServer(("", 443), Handler, context)):
        threading.Thread(target=server.serve_forever, daemon=True).start()
    print("替身已就绪", flush=True)
    Server(("", 8000), Control).serve_forever()


if __name__ == "__main__":
    main()
