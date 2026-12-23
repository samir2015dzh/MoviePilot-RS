#!/usr/bin/env python3
"""
导出识别词同步两件插件的契约（工单 #101）：原 RemoteIdentifiers 与 USyncIdentifiers。

必须用 Python 仓的虚拟环境运行，只读各仓，不访问外网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_plugin_identifiers_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/plugin_identifiers \\
        --remote-repo /path/to/jxxghp/MoviePilot-Plugins --usync-repo /path/to/wikrin/MoviePilot-Plugins \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

插件源码从参数给出的仓库读取，复制到一次性目录里由 Python 主仓真实的插件运行时加载，不写进本仓。远程文件由本机的替身代理
应答：插件按 ``PROXY_HOST`` 走代理，地址因此可以用固定的合成域名。插件自带的“3 秒后运行一次”由替身调度器记下，配置保存完后
立即执行；重试之间的等待只记录秒数。数据库是一次性库。

输出 ``scenarios.json``：``plugins`` 是两件插件的登记信息与表单；每个场景写明开始时的全局识别词、插件配置、插件数据、订阅与
远程文件，逐步执行后记录全局识别词、插件数据、已保存的配置、收到的请求与等待的秒数。只有合成数据。
"""

from __future__ import annotations

import argparse
import atexit
import importlib.util
import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_plugin_identifiers_contract.py"
SCRIPTS = Path(__file__).resolve().parent
TOKEN = "contract-github-token-0000"
PLUGINS = {"RemoteIdentifiers": "plugins/remoteidentifiers", "USyncIdentifiers": "plugins.v2/usyncidentifiers"}

_spec = importlib.util.spec_from_file_location("export_plugin_contract", SCRIPTS / "export_plugin_contract.py")
framework = importlib.util.module_from_spec(_spec)  # type: ignore[arg-type]
sys.modules["export_plugin_contract"] = framework
_spec.loader.exec_module(framework)  # type: ignore[union-attr]
transfer = framework.transfer

# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
MARK = "#========以下识别词由 RemoteIdentifiers 插件添加========#"
TV, ANIME, LIST = "http://words.example/TV.txt", "http://words.example/anime.txt", "http://words.example/list.json"
PAD = "http://pad.example/etherpad/p/Words"
REPLACE, OFFSET, BLOCK = "某剧 第二季 => 某剧 S02", "第 <> 集 >> EP+12", "某组屏蔽词"
COMBINED = "旧名 => 新名 && 第 <> 集 >> EP-1"


def text(body: str, status: int = 200) -> dict[str, Any]:
    return {"status": status, "body": body}


def words(*lines: str) -> dict[str, Any]:
    """所有者在设置页改全局识别词。"""
    return {"kind": "words", "words": list(lines)}


def files(**changed: Any) -> dict[str, Any]:
    return {"kind": "files", "files": {{"tv": TV, "anime": ANIME, "list": LIST, "pad": PAD + "/export/txt"}[key]: value for key, value in changed.items()}}


RUN = {"kind": "run"}


def config(value: dict[str, Any]) -> dict[str, Any]:
    return {"kind": "config", "config": value}


def subscribe(number: int, custom: str | None, event: str | None = None) -> dict[str, Any]:
    """写入或改动一个订阅，再发出对应的事件；``event`` 为空时只改数据库。"""
    return {"kind": "subscribe", "id": number, "custom_words": custom, "event": event}


def end(number: int, custom: str | None, event: str | None = "SubscribeDeleted") -> dict[str, Any]:
    """删掉一个订阅；``custom_words`` 是事件快照里的识别词。"""
    return {"kind": "end", "id": number, "custom_words": custom, "event": event}


def remote(name: str, *steps: dict[str, Any], start: list[str] | None = None, saved: dict[str, Any] | None = None,
           remote_files: dict[str, Any] | None = None) -> dict[str, Any]:
    base = {"enable": True, "onlyonce": False, "flitter": True, "cron": "30 4 * * *", "file_urls": TV}
    return {"name": name, "plugin": "RemoteIdentifiers", "words": start, "config": base if saved is None else saved, "data": {},
            "subscriptions": [], "files": remote_files or {TV: text(f"{REPLACE}\n{BLOCK}\n")}, "steps": list(steps)}


def usync(name: str, *steps: dict[str, Any], start: list[str] | None = None, saved: dict[str, Any] | None = None,
          data: dict[str, Any] | None = None, subscriptions: list[tuple[int, str | None]] | None = None) -> dict[str, Any]:
    return {"name": name, "plugin": "USyncIdentifiers", "words": start, "config": {"enabled": True, "onlyonce": False} if saved is None else saved,
            "data": data or {}, "subscriptions": [{"id": number, "custom_words": custom} for number, custom in subscriptions or []],
            "files": {}, "steps": list(steps)}


def urls(*items: str, **changed: Any) -> dict[str, Any]:
    return {"enable": True, "onlyonce": False, "flitter": True, "cron": "30 4 * * *", "file_urls": "\n".join(items), **changed}


def scenarios() -> list[dict[str, Any]]:
    own = ["# 我的识别词", "手写 => 改名"]
    both = {TV: text(f"# 剧集\n{REPLACE}\n\n{OFFSET}\n"), ANIME: text(f"# 动画\n{COMBINED}\n[坏的(正则")}
    added, modified, complete = "SubscribeAdded", "SubscribeModified", "SubscribeComplete"
    return [
        remote("共享：接在手写的后面，更新时换掉", RUN, RUN, files(tv=text(f"{OFFSET}\n新增一行")), RUN, start=own, saved=urls(TV, " ", f"  {ANIME}  "), remote_files=both),
        remote("共享：不过滤空行", RUN, RUN, start=own, saved=urls(TV, ANIME, flitter=False), remote_files=both),
        remote("共享：没有设置过识别词", RUN, start=None),
        remote("共享：清单与 Etherpad", RUN, start=own, saved=urls(LIST, PAD),
               remote_files={LIST: text(json.dumps({"剧集": TV, "动画": f" {ANIME} "}, ensure_ascii=False)), PAD + "/export/txt": text("来自便笺"), **both}),
        remote("共享：下载失败时不动", RUN, files(tv=text("没有", 404)), RUN, files(tv=text("busy", 503)), RUN, files(tv=text("try again later")), RUN,
               files(tv=text("<!-- --><!doctype html><p>登录</p>")), RUN, files(tv=text("恢复")), RUN, start=own),
        remote("共享：一个地址失败就都不写", RUN, files(anime=text("没有", 404), tv=text("改过的一行")), RUN, start=own, saved=urls(TV, ANIME), remote_files=both),
        remote("共享：清单写错时不动", RUN, files(list=text("[]")), RUN, files(list=text("不是 JSON")), RUN, files(list=text(json.dumps({"剧集": 1}))), RUN,
               files(list=text(json.dumps({"剧集": " "}))), RUN, start=own, saved=urls(LIST), remote_files={LIST: text(json.dumps({"剧集": TV})), **both}),
        remote("共享：没有填地址时撤下", RUN, config(urls("")), RUN, start=own),
        remote("共享：立即运行一次", config(urls(TV, onlyonce=True)), config(urls(TV, onlyonce=True, enable=False, cron="")), start=own, saved={}),
        remote("共享：缺项与空值的旧配置", RUN, config({"enable": True, "onlyonce": True, "cron": None, "file_urls": TV}), start=own, saved={"enable": True, "file_urls": TV, "flitter": None},
               remote_files=both),
        remote("共享：GitHub 令牌", RUN, start=[], saved=urls("http://raw.githubusercontent.com/a/b/main/w.txt", "http://words.example/github/w.txt"),
               remote_files={"http://raw.githubusercontent.com/a/b/main/w.txt": text("一"), "http://words.example/github/w.txt": text("二")}),
        # 下面的场景里原插件会误删、误改，或写入不是识别词的内容。
        remote("共享修正：手写在后面", RUN, words(*own, MARK, REPLACE, BLOCK, "后来手写的"), RUN, start=own),
        remote("共享修正：提到插件名的一行", RUN, start=["# 参考 RemoteIdentifiers 的写法", *own]),
        remote("共享修正：手工改过一行", RUN, words(*own, MARK, REPLACE + " 特别篇", BLOCK), RUN, start=own),
        remote("共享修正：大写的网页", RUN, files(tv=text("<!DOCTYPE html>\n<html><body>登录</body></html>")), RUN, start=own),
        remote("共享修正：空内容", RUN, files(tv=text("")), RUN, files(tv=text("\n\n")), RUN, start=own),
        remote("共享修正：清单是空的", RUN, files(list=text("{}")), RUN, start=own, saved=urls(LIST), remote_files={LIST: text(json.dumps({"剧集": TV})), **both}),
        remote("共享修正：与手写的相同", RUN, start=[*own, OFFSET], remote_files=both),
        remote("共享修正：回车换行", RUN, start=own, remote_files={TV: text(f"{REPLACE}\r\n\r\n{BLOCK}\r\n")}),

        usync("订阅：新增、修改、删除与完成", subscribe(1, f"{REPLACE}\n{OFFSET}", added), subscribe(2, BLOCK, added), subscribe(1, f"{OFFSET}\n{REPLACE}\n新的", modified),
              subscribe(1, f"{OFFSET}\n{REPLACE}\n新的", modified), subscribe(3, None, added), subscribe(3, "后来才填", modified), end(2, BLOCK),
              end(1, f"{OFFSET}\n{REPLACE}\n新的", complete), end(3, "后来才填"), start=own),
        usync("订阅：没有设置过识别词", subscribe(1, "@global\n甲", added), end(1, "@global\n甲")),
        usync("订阅：停用时不处理", subscribe(1, "甲", added), config({"enabled": True, "onlyonce": False}), subscribe(1, "乙", modified), start=own, saved={"enabled": False}),
        usync("订阅：立即运行一次", config({"enabled": True, "onlyonce": True}), config({"enabled": False, "onlyonce": True}), start=own, saved={},
              subscriptions=[(1, "甲\n乙"), (2, None), (3, "丙"), (4, "")]),
        usync("订阅：接着用原来的数据", subscribe(1, "甲改", modified), end(2, "乙"), start=["甲", "乙", *own], data={"FullIdentifiers": {"1": ["甲"], "2": ["乙"]}},
              subscriptions=[(1, "甲"), (2, "乙")]),
        # 下面的场景里原插件会误删、误改手写内容，或留下、丢掉不该留下、丢掉的行。
        usync("订阅修正：与手写的相同", subscribe(1, f"甲\n{own[1]}", added), subscribe(1, "甲", modified), subscribe(1, f"甲\n{own[1]}", modified), end(1, f"甲\n{own[1]}"),
              start=[*own, "最后一行"]),
        usync("订阅修正：没有同步过的订阅", end(1, own[1]), start=own, subscriptions=[(1, own[1])]),
        usync("订阅修正：空行", subscribe(1, "甲\n\n乙\n", added), end(1, "甲\n\n乙\n"), start=[own[0], "", own[1], ""]),
        usync("订阅修正：手工又加了一遍", subscribe(1, "甲", added), words("甲", *own, "甲"), end(1, "甲"), start=own),
        usync("订阅修正：几个订阅共用一行", subscribe(1, "共用\n甲", added), subscribe(2, "共用\n乙", added), end(1, "共用\n甲"), end(2, "共用\n乙"), start=own),
        usync("订阅修正：清空识别词", subscribe(1, "甲", added), subscribe(1, "", modified), end(1, ""), start=own),
        usync("订阅修正：停用期间改动", subscribe(1, "甲", added), subscribe(2, "乙", added), config({"enabled": False, "onlyonce": False}), subscribe(1, "甲改", modified), end(2, "乙"),
              config({"enabled": True, "onlyonce": True}), start=own),
    ]


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
class Remote:
    """替身代理：按完整地址应答，记下每个请求。"""

    def __init__(self) -> None:
        self.files: dict[str, Any] = {}
        self.requests: list[dict[str, Any]] = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                outer.requests.append({"method": "GET", "url": self.path, "authorization": self.headers.get("Authorization")})
                found = outer.files.get(self.path) or text("没有准备这个地址", 404)
                body = found["body"].encode()
                self.send_response(found["status"])
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def take(self) -> list[dict[str, Any]]:
        taken, self.requests = self.requests, []
        return taken


class OnceScheduler:
    """记下插件自己的一次性任务，由场景在配置保存后执行。"""

    pending: list[Any] = []

    def __init__(self, **_kwargs: Any) -> None:
        self.running = False

    def add_job(self, func: Any, trigger: str, run_date: Any) -> None:
        assert trigger == "date" and run_date is not None
        self.pending.append(func)

    def get_jobs(self) -> list[Any]:
        return self.pending

    def print_jobs(self) -> None:
        pass

    def start(self) -> None:
        self.running = True

    def remove_all_jobs(self) -> None:
        pass

    def shutdown(self) -> None:
        self.running = False


def child_scenarios(payload: dict[str, Any]) -> dict[str, Any]:
    def copy_plugins(root: Path) -> None:
        for name, source in payload["sources"].items():
            target = root / name.lower()
            target.mkdir(parents=True)
            (target / "__init__.py").write_text(Path(source, "__init__.py").read_text(encoding="utf-8"), encoding="utf-8")

    framework.SOURCES, framework.write_plugins = {name.lower(): "" for name in PLUGINS}, copy_plugins
    parts = framework.assemble(payload)
    parts["level"]["value"] = 2

    from apscheduler.schedulers import background  # noqa: PLC0415
    from sqlalchemy import text as sql  # noqa: PLC0415

    from app.application.configuration import get_configured_system_config  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.runtime import execution  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.events import eventmanager  # noqa: PLC0415
    from app.runtime.extensions.plugin.manager import PluginManager  # noqa: PLC0415
    from app.schemas.types import EventType, SystemConfigKey  # noqa: PLC0415

    web, waits = Remote(), []
    settings.PROXY_HOST = f"http://127.0.0.1:{web.server.server_port}"
    settings.GITHUB_TOKEN = TOKEN
    background.BackgroundScheduler = OnceScheduler  # type: ignore[misc]
    execution.time = type("Clock", (), {"sleep": staticmethod(waits.append)})  # type: ignore[assignment]
    manager, configured = PluginManager(), get_configured_system_config()

    def execute(statement: str, **values: Any) -> None:
        with SessionFactory() as session:
            session.execute(sql(statement), values)
            session.commit()

    def rows(statement: str) -> list[Any]:
        with SessionFactory() as session:
            return [dict(row) for row in session.execute(sql(statement)).mappings()]

    def save_subscription(number: int, custom: str | None) -> None:
        execute("DELETE FROM subscribe WHERE id = :id", id=number)
        execute("INSERT INTO subscribe (id, name, state, year, type, custom_words) VALUES (:id, :name, 'R', '2026', '电视剧', :words)",
                id=number, name=f"订阅{number}", words=custom)

    def start(scene: dict[str, Any]) -> None:
        for table in ("plugindata", "plugininstance", "subscribe"):
            execute(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        configured.delete(SystemConfigKey.CustomIdentifiers)
        if scene["words"] is not None:
            configured.set(SystemConfigKey.CustomIdentifiers, scene["words"])
        execute("INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, created_at, updated_at)"
                " VALUES (:id, :id, false, true, CAST(:config AS json), :now, :now)", id=scene["plugin"], config=json.dumps(scene["config"]), now="2026-01-01T00:00:00+00:00")
        for key, value in scene["data"].items():
            execute("INSERT INTO plugindata (plugin_id, key, value) VALUES (:id, :key, CAST(:value AS json))", id=scene["plugin"], key=key, value=json.dumps(value))
        for item in scene["subscriptions"]:
            save_subscription(item["id"], item["custom_words"])
        web.files = dict(scene["files"])
        configured.set(SystemConfigKey.UserInstalledPlugins, [scene["plugin"]])
        manager.start()

    def perform(plugin_id: str, step: dict[str, Any]) -> dict[str, Any]:
        kind, error = step["kind"], False
        OnceScheduler.pending.clear()
        if kind == "words":
            configured.set(SystemConfigKey.CustomIdentifiers, step["words"])
        elif kind == "files":
            web.files.update(step["files"])
        elif kind == "config":
            manager.save_plugin_config(plugin_id, step["config"])
            manager.init_plugin(plugin_id, step["config"])
        elif kind in ("subscribe", "end"):
            if kind == "subscribe":
                save_subscription(step["id"], step["custom_words"])
            else:
                execute("DELETE FROM subscribe WHERE id = :id", id=step["id"])
            if step["event"]:
                data: dict[str, Any] = {"subscribe_id": step["id"]}
                if step["event"] != "SubscribeAdded":
                    data["subscribe_info"] = {"id": step["id"], "custom_words": step["custom_words"]}
                eventmanager.send_event_strict(EventType[step["event"]], data)
        try:
            if kind == "run":
                (service,) = manager.get_plugin_services(plugin_id)
                service["func"]()
            for func in list(OnceScheduler.pending):
                func()
        except Exception:  # noqa: BLE001  下载失败
            error = True
        state = {
            "words": configured.get(SystemConfigKey.CustomIdentifiers),
            "data": {row["key"]: row["value"] for row in rows("SELECT key, value FROM plugindata ORDER BY id")},
            "config": rows("SELECT config_data FROM plugininstance")[0]["config_data"],
            "requests": web.take(), "waits": list(waits), "error": error, "enabled": manager.get_plugin_state(plugin_id)}
        waits.clear()
        return state

    eventmanager.start()
    described, result = {}, []
    for scene in scenarios():
        start(scene)
        plugin_id = scene["plugin"]
        plugin = manager.running_plugins[plugin_id]
        if plugin_id not in described:
            form, model = plugin.get_form()
            described[plugin_id] = {
                "manifest": {key: getattr(plugin, key) for key in (
                    "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")},
                "form": form, "model": model,
                "services": [{"id": item["id"], "name": item["name"], "trigger": str(item["trigger"])} for item in manager.get_plugin_services(plugin_id)]}
        steps = [{"step": step, "result": perform(plugin_id, step)} for step in scene["steps"]]
        manager.stop()
        manager._plugin_registry._runtime_statuses.clear()  # noqa: SLF001
        result.append({**scene, "steps": steps})
    eventmanager.stop()
    return {"token": TOKEN, "plugins": described, "scenarios": result}


CHILDREN = {"scenarios": child_scenarios}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--remote-repo")
    parser.add_argument("--usync-repo")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t101")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        result = CHILDREN[args.child](json.loads(sys.stdin.read()))
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not all((args.output_dir, args.pg_url, args.remote_repo, args.usync_repo)):
        parser.error("需要 --output-dir、--pg-url、--remote-repo 与 --usync-repo")
    repos = dict(zip(PLUGINS, (args.remote_repo, args.usync_repo), strict=True))
    sources = {name: str(Path(repos[name], path).resolve()) for name, path in PLUGINS.items()}
    revisions = {name: {"path": path, "sha": subprocess.run(["git", "-C", repos[name], "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()}
                 for name, path in PLUGINS.items()}
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    env = {"RESOURCE_SECRET_KEY": framework.SECRET, "MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix}
    data = transfer._run_child("scenarios", python_repo, {"sources": sources}, env)  # noqa: SLF001
    steps = sum(len(item["steps"]) for item in data["scenarios"])
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "plugins": revisions, "scenarios": len(data["scenarios"]), "steps": steps})  # noqa: SLF001
    (output / "scenarios.json").write_text(json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{len(data['scenarios'])} 个场景，{steps} 步")
    return 0


if __name__ == "__main__":
    sys.exit(main())
