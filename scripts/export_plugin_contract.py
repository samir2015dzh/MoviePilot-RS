#!/usr/bin/env python3
"""
从 Python 版导出插件框架与插件接口契约（工单 #98）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不联网、不加载任何真实插件：

    /path/to/MoviePilot/.venv/bin/python scripts/export_plugin_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/plugin \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：``PluginManager`` 与它的装载、生命周期、投影、日志等级控制，``PluginConfigCommand``，``EventManager``，
``Scheduler`` 的插件任务部分，``Command`` 的插件命令部分，``FastAPIDynamicRouteRegistry``，以及
``app/api/endpoints/`` 的 ``plugin.py``、``pluginloglevel.py``、``plugintarget.py``。装配沿用 Python 仓 ``tests/conftest.py`` 与启动代码的同一组函数，数据库是一次性库。

合成插件写在本脚本里，装载前放进临时目录：Alpha 用到全部触发点，Beta 每个方法都出错，Gamma 按配置初始化失败，
Delta 要求更高的站点认证等级。Rust 端用等价的替身（``crates/mp-plugin/tests/support``）回放同样的步骤。

输出 ``scenarios.json``：每个场景先写好数据库，再依次执行步骤（接口请求、事件、定时任务、命令、认证等级变化），记录每一步的
结果；会改变状态的步骤之后另记状态快照（已加载的插件、定时任务、命令、已发消息与数据库内容）。

规范化：临时目录写成 ``<plugins>``，忙时文案里的耗时不会出现（步骤逐个执行），``ETag`` 只记录有无。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import atexit
import importlib
import importlib.util
import json
import os
import sys
import threading
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_plugin_contract.py"
SCRIPTS = Path(__file__).resolve().parent
SECRET = "contract-resource-secret-key-000000000000"
API_TOKEN = "contract-api-token-0000"


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


site_contract = _load("export_site_contract")
transfer = site_contract.transfer

# ---------------------------------------------------------------------------
# 合成插件
# ---------------------------------------------------------------------------
HEADER = '''
from apscheduler.triggers.cron import CronTrigger
from app.sdk.plugin.base import _PluginBase
from app.schemas.response import Response
from app.schemas.types import EventType, MessageType
from app.sdk.events import eventmanager
'''

ALPHA = HEADER + '''
class Alpha(_PluginBase):
    plugin_name = "合成甲"
    plugin_desc = "契约用的合成插件"
    plugin_icon = "alpha.png"
    plugin_version = "1.2.3"
    plugin_author = "contract"
    author_url = "https://example.invalid/contract"
    plugin_config_prefix = "alpha_"
    plugin_order = 5
    auth_level = 1

    def init_plugin(self, config=None):
        self._config = config or {}
        self.save_data("inits", (self.get_data("inits") or 0) + 1)

    def get_state(self):
        return bool(self._config.get("enabled"))

    @staticmethod
    def get_command():
        return [{"cmd": "/alpha_run", "event": EventType.PluginAction, "desc": "运行合成甲", "category": "合成",
                 "data": {"action": "alpha_run"}},
                {"cmd": "/alpha_more", "event": EventType.PluginAction, "desc": "更多", "data": {"action": "alpha_more"}}]

    def get_api(self):
        return [{"path": "/ping", "endpoint": self.ping, "methods": ["GET"], "summary": "回显"},
                {"path": "/touch", "endpoint": self.touch, "methods": ["GET"], "auth": "bear", "summary": "写入"}]

    def ping(self, domain: str):
        return Response(success=True, message=f"已收到 {domain}")

    def touch(self, key: str = "touched"):
        self.save_data(key, True)
        return Response(success=False, message="没有可处理的内容")

    def get_service(self):
        services = [{"id": "AlphaCron", "name": "合成甲定时", "trigger": CronTrigger.from_crontab(self._config.get("cron") or "*/5 * * * *"),
                     "func": self.work, "kwargs": {}},
                    {"id": "AlphaEvery", "name": "合成甲间隔", "trigger": "interval", "func": self.work, "kwargs": {"hours": 1.5}}]
        for hour in (9, 21):
            services.append({"id": f"AlphaDaily|{hour}:05", "name": f"合成甲每日 {hour}", "trigger": "cron", "func": self.work,
                             "kwargs": {"hour": hour, "minute": 5}})
        return services

    def work(self):
        self.save_data("works", (self.get_data("works") or 0) + 1)
        self.post_message(mtype=MessageType.Plugin, title="【合成甲】", text="执行完成")

    @eventmanager.register(EventType.PluginAction)
    def on_action(self, event):
        data = event.event_data
        if not data or data.get("action") != "alpha_run":
            return
        self.save_data("last_action", {key: str(getattr(value, "value", value)) if value is not None else None for key, value in data.items()})

    @eventmanager.register([EventType.DownloadDeleted, EventType.SiteRefreshed])
    def on_site(self, event):
        self.save_data("sites", (self.get_data("sites") or []) + [event.event_data.get("site_id")])

    def get_form(self):
        return [{"component": "VForm", "content": [{"component": "VSwitch", "props": {"model": "enabled", "label": "启用插件"}}]}], {
            "enabled": False, "cron": "*/5 * * * *", "cookie": ""}

    def get_page(self):
        return [{"component": "div", "text": f"执行 {self.get_data('works') or 0} 次"}]

    def get_dashboard_meta(self):
        return [{"key": "speed", "name": "速度"}, {"key": "none", "name": "空"}]

    def get_dashboard(self, key, **kwargs):
        if key == "none":
            return None
        return {"cols": 12, "md": 6}, {"refresh": 10, "title": key or "默认"}, [{"component": "VCard", "text": key}]

    def stop_service(self):
        self.save_data("stops", (self.get_data("stops") or 0) + 1)
'''

BETA = HEADER + '''
class Beta(_PluginBase):
    plugin_name = "合成乙"
    plugin_desc = "每个方法都出错"
    plugin_icon = "https://example.invalid/beta.png"
    plugin_version = "0.1"
    plugin_author = "contract,other"
    author_url = "https://example.invalid/other"
    plugin_config_prefix = "beta_"
    plugin_order = 1
    auth_level = 1

    def init_plugin(self, config=None):
        pass

    def get_state(self):
        return True

    def get_api(self):
        pass

    def get_service(self):
        return [{"id": "BetaBroken", "name": "合成乙出错", "trigger": CronTrigger.from_crontab("30 4 * * *"), "func": self.work, "kwargs": {}}]

    def work(self):
        raise RuntimeError("任务坏了")

    @eventmanager.register(EventType.DownloadDeleted)
    def on_site(self, event):
        raise RuntimeError("事件坏了")

    def get_form(self):
        raise RuntimeError("表单坏了")

    def get_page(self):
        raise RuntimeError("数据页坏了")

    def get_dashboard(self, key, **kwargs):
        raise RuntimeError("仪表盘坏了")

    def stop_service(self):
        pass
'''

PLAIN = HEADER + '''
class {id}(_PluginBase):
    plugin_name = "{name}"
    plugin_desc = "{desc}"
    plugin_icon = "plain.png"
    plugin_version = "2.0"
    plugin_author = "contract"
    author_url = "https://example.invalid/contract"
    plugin_config_prefix = "{id}_"
    plugin_order = {order}
    auth_level = {level}

    def init_plugin(self, config=None):
        self._config = config or {{}}
        if self._config.get("boom"):
            raise ValueError("配置有误")

    def get_state(self):
        return bool(self._config.get("enabled"))

    def get_api(self):
        pass

    def get_form(self):
        return [], {{"enabled": False}}

    def get_page(self):
        pass

    def stop_service(self):
        pass
'''

SOURCES = {
    "alpha": ALPHA,
    "beta": BETA,
    "gamma": PLAIN.format(id="Gamma", name="合成丙", desc="按配置初始化失败", order=3, level=1),
    "delta": PLAIN.format(id="Delta", name="合成丁", desc="需要更高的认证等级", order=2, level=2),
}
ASSETS = {"dist/app.js": "console.log('甲');\n", "dist/chunk.mjs": "export {};\n", "dist/site.css": "a{color:red}\n",
          "logo.svg": "<svg/>\n", "data.unknownext": "原始数据\n"}

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "family": {"id": 2, "name": "family", "is_superuser": False, "permissions": {"manage": True}},
}


# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
def instance(instance_id: str, config: Any = None, *, source: str | None = None, enabled: bool = True, **rest: Any) -> dict[str, Any]:
    return {"instance_id": instance_id, "source_plugin_id": source or instance_id, "config": config, "enabled": enabled, **rest}


def http(method: str, path: str, *, user: str = "admin", body: Any = None, headers: Any = None, **query: Any) -> dict[str, Any]:
    step: dict[str, Any] = {"kind": "http", "method": method, "path": path, "user": user, "query": query}
    if body is not None:
        step["body"] = body
    if headers:
        step["headers"] = headers
    return step


def get(path: str, **rest: Any) -> dict[str, Any]:
    return http("GET", path, **rest)


def put(path: str, body: Any, **rest: Any) -> dict[str, Any]:
    return http("PUT", path, body=body, **rest)


def post(path: str, body: Any = None, **rest: Any) -> dict[str, Any]:
    return http("POST", path, body=body, **rest)


def event(name: str, data: Any) -> dict[str, Any]:
    return {"kind": "event", "event": name, "data": data}


def job(job_id: str) -> dict[str, Any]:
    return {"kind": "job", "id": job_id}


def command(text: str) -> dict[str, Any]:
    return {"kind": "command", "text": text}


def auth(level: int) -> dict[str, Any]:
    return {"kind": "auth", "level": level}


ON = {"enabled": True, "cookie": "contract-cookie"}
BIG = {"list": [{"序号": index, "名称": f"条目 {index}"} for index in range(60)], "空": {}, "无": [], "数": 1.5, "真": True}


def scenarios() -> list[dict[str, Any]]:
    def one(name: str, installed: list[str], instances: list[Any], *steps: Any, data: Any = None, level: int = 1) -> dict[str, Any]:
        return {"name": name, "level": level, "installed": installed, "instances": instances, "data": data or {}, "steps": list(steps)}

    everything = [instance("Alpha", ON), instance("Beta"), instance("Gamma", {"enabled": True, "boom": True}), instance("Delta", {"enabled": True})]
    every = ["Alpha", "Beta", "Gamma", "Delta"]
    clone = instance("AlphaTwo", {"enabled": True, "cron": "0 3 * * *"}, source="Alpha", plugin_name="甲二号", plugin_desc="另一份配置", plugin_icon="two.png")
    return [
        one("没有插件", [], [], get("/plugin/", state="installed"), get("/plugin/installed"), get("/plugin/runtime"), get("/plugin/sidebar_nav"),
            get("/plugin/sidebar_nav", user="family"), get("/plugin/remotes", token="moviepilot"), get("/plugin/remotes", token="wrong"),
            get("/plugin/remotes"), get("/plugin/dashboard/meta"), get("/plugin/runtime/capabilities"), get("/plugin/Nope"),
            get("/plugin/form/Nope"), get("/plugin/page/Nope"), get("/plugin/dashboard/Nope"), get("/plugin/dashboard/Nope/x"),
            get("/plugin/runtime/Nope/data"), get("/plugin/runtime/Nope/data/summary"), get("/plugin/loglevel/Nope"),
            put("/plugin/loglevel/Nope/Nope", {"level": "DEBUG"}), http("DELETE", "/plugin/loglevel/Nope/Nope"),
            put("/plugin/Nope", {"a": 1}), post("/plugin/reload/Nope"), get("/plugin/reset/Nope"),
            post("/plugin/instance/Nope/enabled", {"enabled": False})),
        one("启动装载", every, everything, get("/plugin/", state="installed"), get("/plugin/installed"), get("/plugin/installed", page=2, count=3), get("/plugin/runtime"),
            get("/plugin/", state="installed", query="合成"), get("/plugin/", state="installed", query="ALPHA"), get("/plugin/", state="installed", query="other"),
            get("/plugin/", state="installed", query="a"), get("/plugin/", state="installed", query="contract 甲"), get("/plugin/", state="installed", query="none"),
            get("/plugin/", state="installed", query=" "), get("/plugin/", state="installed", max_results=2), get("/plugin/", state="installed", page=2, count=1),
            get("/plugin/", state="installed", max_results=0), get("/plugin/", state="installed", page=0),
            get("/plugin/dashboard/meta"), get("/plugin/dashboard/meta", page=1, count=1), get("/plugin/runtime/capabilities"),
            get("/plugin/runtime/capabilities", plugin_id="Beta"), get("/plugin/runtime/capabilities", plugin_id="Nope"), get("/plugin/runtime/capabilities", plugin_id="")),
        one("身份", ["Alpha"], [instance("Alpha", ON)], *(get(f"/plugin/{path}", user="family") for path in (
            "", "installed", "runtime", "Alpha", "form/Alpha", "page/Alpha", "dashboard/Alpha", "dashboard/Alpha/speed", "dashboard/meta", "reset/Alpha",
            "loglevel/Alpha", "runtime/capabilities", "runtime/Alpha/data", "runtime/Alpha/data/summary")),
            put("/plugin/Alpha", {"enabled": False}, user="family"), post("/plugin/reload/Alpha", user="family"),
            post("/plugin/instance/Alpha/enabled", {"enabled": False}, user="family"),
            put("/plugin/loglevel/Alpha/Alpha", {"level": "DEBUG"}, user="family"), http("DELETE", "/plugin/loglevel/Alpha/Alpha", user="family")),
        one("表单与页面", every, everything, get("/plugin/Alpha"), get("/plugin/Beta"), get("/plugin/form/Alpha"), get("/plugin/page/Alpha"), get("/plugin/dashboard/Alpha"),
            get("/plugin/dashboard/Alpha/speed"), get("/plugin/dashboard/Alpha/none"), get("/plugin/form/Beta"), get("/plugin/page/Beta"), get("/plugin/dashboard/Beta"),
            get("/plugin/dashboard/Beta/x"), get("/plugin/form/Gamma"), get("/plugin/page/Delta"), get("/plugin/form/alpha")),
        one("改配置", ["Alpha", "Beta", "Gamma"], [instance("Alpha", ON), instance("Beta"), instance("Gamma")],
            put("/plugin/Alpha", {"enabled": True, "cron": "15 2 * * *", "extra": [1, None, "字"]}), get("/plugin/Alpha"), get("/plugin/form/Alpha"),
            put("/plugin/Alpha", {}), put("/plugin/Alpha", [1]), put("/plugin/Alpha", {"enabled": False, "cron": "15 2 * * *"}), get("/plugin/dashboard/meta"),
            get("/plugin/form/Alpha"), event("DownloadDeleted", {"site_id": 3}), put("/plugin/Alpha", ON), event("DownloadDeleted", {"site_id": 4}),
            put("/plugin/Beta", {}), put("/plugin/Beta", {"x": 1})),
        one("启停", ["Alpha"], [instance("Alpha", ON), instance("Gamma", {"enabled": True}, enabled=False)],
            post("/plugin/instance/Alpha/enabled", {"enabled": True}), post("/plugin/instance/Alpha/enabled", {"enabled": False}), get("/plugin/form/Alpha"), get("/plugin/Alpha"),
            event("DownloadDeleted", {"site_id": 1}), post("/plugin/instance/Alpha/enabled", {"enabled": False}), post("/plugin/reload/Alpha"),
            post("/plugin/instance/Alpha/enabled", {"enabled": True}), event("DownloadDeleted", {"site_id": 2}), post("/plugin/instance/Alpha/enabled", {}),
            post("/plugin/instance/Alpha/enabled", {"enabled": "oops"})),
        one("重载与重置", every, everything, post("/plugin/reload/Alpha"), post("/plugin/reload/Beta"), post("/plugin/reload/Gamma"), post("/plugin/reload/Delta"),
            get("/plugin/reset/Alpha"), get("/plugin/Alpha"), get("/plugin/form/Alpha"), get("/plugin/reset/Gamma"), get("/plugin/form/Gamma"), data={"Alpha": {"旧": 1}}),
        one("分身", ["Alpha"], [instance("Alpha", ON), clone], get("/plugin/", state="installed"), get("/plugin/installed"), get("/plugin/dashboard/meta"),
            get("/plugin/dashboard/AlphaTwo/speed"), get("/plugin/runtime/capabilities"), get("/plugin/form/AlphaTwo"), get("/plugin/runtime/AlphaTwo/data"),
            get("/plugin/loglevel/Alpha"), get("/plugin/loglevel/AlphaTwo"), put("/plugin/loglevel/Alpha/AlphaTwo", {"level": "warning"}),
            put("/plugin/loglevel/Alpha/Other", {"level": "DEBUG"}), put("/plugin/loglevel/AlphaTwo/AlphaTwo", {"level": "DEBUG"}), get("/plugin/loglevel/Alpha"),
            put("/plugin/AlphaTwo", {"enabled": True, "cron": "1 1 * * *"}), job("AlphaTwo_AlphaCron"), event("SiteRefreshed", {"site_id": 8}),
            get("/plugin/AlphaTwo/ping", domain="a.example", user="apikey"), get("/plugin/file/AlphaTwo/logo.svg"),
            post("/plugin/reload/Alpha"), post("/plugin/instance/AlphaTwo/enabled", {"enabled": False}), get("/plugin/", state="installed"),
            post("/plugin/instance/AlphaTwo/enabled", {"enabled": True}), get("/plugin/reset/AlphaTwo")),
        one("定时任务与命令", ["Alpha", "Beta"], [instance("Alpha", ON), instance("Beta")], job("Alpha_AlphaCron"), job("Alpha_AlphaEvery"), job("Alpha_AlphaDaily"),
            job("Beta_BetaBroken"), command("/alpha_run"), command("/alpha_run a  b"), command("/alpha_more"),
            put("/plugin/Alpha", {"enabled": False}), command("/alpha_run")),
        one("事件", ["Alpha", "Beta"], [instance("Alpha", ON), instance("Beta")], event("PluginAction", {"action": "alpha_run", "n": 1}), event("PluginAction", {"action": "other"}),
            event("SiteRefreshed", {"site_id": 5}), event("DownloadDeleted", {"site_id": 6}), event("DownloadAdded", {"hash": "x"})),
        one("自带接口", ["Alpha"], [instance("Alpha", ON)], get("/plugin/Alpha/ping", domain="x.example", user="apikey"), get("/plugin/Alpha/ping", user="apikey"),
            get("/plugin/Alpha/ping", domain="x.example", user="none"), get("/plugin/Alpha/ping", domain="x.example", user="admin"), get("/plugin/Alpha/touch"),
            get("/plugin/Alpha/touch", user="family", key="by_family"), get("/plugin/Alpha/touch", user="none"), get("/plugin/Alpha/touch", user="apikey", key="by_key"),
            get("/plugin/Alpha/missing", user="apikey"), get("/plugin/alpha/ping", domain="x", user="apikey"), put("/plugin/Alpha", {"enabled": False}),
            get("/plugin/Alpha/ping", domain="y.example", user="apikey"), post("/plugin/instance/Alpha/enabled", {"enabled": False}), get("/plugin/Alpha/ping", domain="z", user="apikey")),
        one("静态资源", ["Alpha"], [instance("Alpha", ON)], *(get(f"/plugin/file/{path}") for path in (
            "Alpha/dist/app.js", "alpha/dist/app.js", "ALPHA/dist/chunk.mjs", "Alpha/dist/site.css", "Alpha/logo.svg", "Alpha/data.unknownext", "Alpha//dist/app.js",
            "Alpha/dist", "Alpha/missing.js", "Alpha/dist/app.js/", "Alpha/__init__.py", "Alpha/link.txt", "Nope/dist/app.js", "Alpha/%2e%2e/beta/__init__.py", "Alpha/..%2fbeta%2f__init__.py",
            "Alpha/dist/..%2f..%2fbeta/__init__.py", "%2e%2e/alpha/logo.svg", "Alpha/%2fetc/passwd", "Alpha//etc/passwd", "Alpha/..%5cbeta", "Alpha/a..b")),
            get("/plugin/file/Alpha/dist/app.js", v="1.2.3"), get("/plugin/file/Alpha/dist/app.js", v="1.2.2"), get("/plugin/file/Alpha/dist/app.js", headers={"if-none-match": "<etag>"}),
            get("/plugin/file/Alpha/dist/app.js", v="1.2.3", headers={"if-none-match": "<etag>"}), get("/plugin/file/Alpha/dist/app.js", headers={"if-none-match": '"other"'}),
            get("/plugin/file/Alpha/dist/app.js", user="none"), get("/plugin/file/Alpha/dist/app.js", user="family")),
        one("插件数据", ["Alpha"], [instance("Alpha", ON)], get("/plugin/runtime/Alpha/data"), get("/plugin/runtime/Alpha/data", key="大"), get("/plugin/runtime/Alpha/data", key="大", max_chars=600),
            get("/plugin/runtime/Alpha/data", key="大", max_chars=1), get("/plugin/runtime/Alpha/data", max_chars=2000), get("/plugin/runtime/Alpha/data", key="没有"), get("/plugin/runtime/Alpha/data", key=""),
            get("/plugin/runtime/Alpha/data", key="site_cookie"), get("/plugin/runtime/Alpha/data", max_chars="x"), get("/plugin/runtime/Alpha/data/summary"),
            data={"Alpha": {"大": BIG, "site_cookie": "contract-cookie", "空值": None, "文": "引\"号\n", "api_key": {"token": "x"}, "数": 12, **{f"k{index:02}": index for index in range(50)}}}),
        one("日志等级", ["Alpha"], [instance("Alpha", ON, log_level="WARNING"), instance("Beta", enabled=False)], get("/plugin/loglevel/Alpha"), get("/plugin/", state="installed"),
            put("/plugin/loglevel/Alpha/Alpha", {"level": "debug"}), get("/plugin/loglevel/Alpha"), put("/plugin/loglevel/Alpha/Alpha", {"level": "INFO", "expires_at": "2099-01-02T03:04:05"}),
            get("/plugin/loglevel/Alpha"), put("/plugin/loglevel/Alpha/Alpha", {"level": "INFO", "expires_at": "2099-01-02T03:04:05+08:00"}), get("/plugin/loglevel/Alpha"),
            put("/plugin/loglevel/Alpha/Alpha", {"level": "loud"}), put("/plugin/loglevel/Alpha/Alpha", {}), put("/plugin/loglevel/Alpha/Alpha", {"level": "INFO", "expires_at": "明天"}),
            http("DELETE", "/plugin/loglevel/Alpha/Alpha"), http("DELETE", "/plugin/loglevel/Alpha/Alpha"), get("/plugin/loglevel/Alpha"), get("/plugin/loglevel/Beta")),
        one("认证等级", ["Alpha", "Delta"], [instance("Alpha", ON), instance("Delta", {"enabled": True})], get("/plugin/runtime"), get("/plugin/form/Alpha"), auth(2), get("/plugin/runtime"),
            get("/plugin/form/Delta"), post("/plugin/reload/Alpha"), level=0),
    ]


# ---------------------------------------------------------------------------
# 子进程：装配真实运行时
# ---------------------------------------------------------------------------
class Recorder:
    """记录插件发出的消息，不真正发送。"""

    def __init__(self) -> None:
        self.messages: list[Any] = []

    def post_message(self, message: Any) -> None:
        self.messages.append({"mtype": message.mtype.value if message.mtype else None, "title": message.title, "text": message.text, "link": message.link})


def write_plugins(root: Path) -> None:
    for name, source in SOURCES.items():
        (root / name).mkdir(parents=True)
        (root / name / "__init__.py").write_text(source, encoding="utf-8")
    for path, text in ASSETS.items():
        target = root / "alpha" / path
        target.parent.mkdir(exist_ok=True)
        target.write_text(text, encoding="utf-8")
    outside = root / "outside.txt"
    outside.write_text("目录之外\n", encoding="utf-8")
    (root / "alpha" / "link.txt").symlink_to(outside)


def assemble(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    """照 ``tests/conftest.py`` 与 ``app/startup/initializers/plugins.py`` 装配，插件目录换成临时目录。"""
    sys.path.insert(0, payload["python_repo"])
    import tests.conftest as conftest  # noqa: PLC0415

    fixture = conftest.configure_plugin_system_services
    wiring = getattr(fixture, "_get_wrapped_function", lambda: fixture.__wrapped__)()()
    next(wiring)
    from app.application.configuration import get_configured_system_config  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.extensions.plugin import manager as manager_module  # noqa: PLC0415
    from app.runtime.extensions.plugin.database import configure_plugin_database, get_plugin_database  # noqa: PLC0415
    from app.runtime.extensions.plugin.runtime import PluginRuntimeEnvironment, build_plugin_runtime  # noqa: PLC0415
    from app.runtime.extensions.plugin.storage import (  # noqa: PLC0415
        PluginStorage, configure_plugin_instance_directory, configure_plugin_storage, get_plugin_instance_directory, get_plugin_storage)
    from app.runtime.extensions.plugin.system import get_plugin_system  # noqa: PLC0415
    from app.startup.initializers import plugins as startup  # noqa: PLC0415

    root = Path(os.environ["CONFIG_DIR"]) / "synthetic" / "app" / "plugins"
    write_plugins(root)

    class Finder:
        """停止全部插件会卸载 ``app.plugins``，改它的搜索路径留不住，所以用查找器。"""

        @staticmethod
        def find_spec(name: str, _path: Any = None, _target: Any = None) -> Any:
            prefix, _, short = name.rpartition(".")
            if prefix != "app.plugins" or short not in SOURCES:
                return None
            return importlib.util.spec_from_file_location(name, root / short / "__init__.py", submodule_search_locations=[str(root / short)])

    sys.meta_path.insert(0, Finder)  # type: ignore[arg-type]
    settings.API_TOKEN, settings.APP_DOMAIN = API_TOKEN, "https://mp.example"
    configured = get_configured_system_config
    configure_plugin_storage(PluginStorage(
        read=lambda key: configured().get(key), write=lambda key, value: configured().set(key, value),
        async_write=lambda key, value: configured().async_set(key, value), delete=lambda key: configured().delete(key),
        read_config=startup._read_plugin_config, write_config=startup._write_plugin_config,  # noqa: SLF001
        async_write_config=startup._async_write_plugin_config, delete_config=startup._delete_plugin_config,  # noqa: SLF001
        delete_data=startup._delete_plugin_data, read_log_level=startup._read_plugin_log_level,  # noqa: SLF001
        write_log_level=startup._write_plugin_log_level))  # noqa: SLF001
    configure_plugin_database(startup._build_plugin_database())  # noqa: SLF001
    configure_plugin_instance_directory(startup._build_plugin_instance_directory())  # noqa: SLF001
    manager_module.configure_plugin_catalog_factory(startup._build_plugin_catalog)  # noqa: SLF001
    level = {"value": 0}
    manager_module.configure_site_auth_level_provider(lambda: level["value"])

    def build(host: Any) -> Any:
        return build_plugin_runtime(host, PluginRuntimeEnvironment(
            plugins_root=root, storage=get_plugin_storage, instance_directory=get_plugin_instance_directory, system=get_plugin_system,
            database=get_plugin_database, catalog_factory=lambda mapper: manager_module._plugin_catalog_factory(mapper),  # noqa: SLF001
            import_preparer=lambda **_kwargs: None, import_scanner=lambda **_kwargs: None, auth_level=lambda: level["value"],
            remote_entry=host.get_plugin_remote_entry, development=lambda: False, logger=manager_module.logger,
            set_default_target=startup._set_plugin_default_target, clear_default_target=startup._clear_plugin_default_target,  # noqa: SLF001
            runtime_declaration=lambda _plugin_id: {}), tool_build_max_attempts=1)

    manager_module.configure_plugin_runtime_factory(build)
    return {"root": root, "level": level, "wiring": wiring, "startup": startup}


def child_scenarios(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    parts = assemble(payload)
    from types import SimpleNamespace  # noqa: PLC0415

    from apscheduler.schedulers.background import BackgroundScheduler  # noqa: PLC0415
    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415
    from starlette.exceptions import HTTPException as StarletteHTTPException  # noqa: PLC0415

    from app import command as command_module  # noqa: PLC0415
    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.plugin.routes import FastAPIDynamicRouteRegistry  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api import context  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import plugin as endpoint  # noqa: PLC0415
    from app.api.endpoints import pluginloglevel, plugintarget  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application import scheduling  # noqa: PLC0415
    from app.application.commands import build_command_items, register_command_class  # noqa: PLC0415
    from app.application.configuration import get_configured_system_config  # noqa: PLC0415
    from app.application.plugin import catalog, routes  # noqa: PLC0415
    from app.db.adapters.plugindata import TransactionalPluginDataRepository  # noqa: PLC0415
    from app.db.session import SessionFactory, async_session_scope  # noqa: PLC0415
    from app.runtime.events import eventmanager  # noqa: PLC0415
    from app.runtime.extensions.plugin.manager import PluginManager  # noqa: PLC0415
    from app.runtime import log as log_module  # noqa: PLC0415
    from app.scheduler import Scheduler  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415
    from app.schemas.types import EventType, NotificationChannel, SystemConfigKey  # noqa: PLC0415
    from app.sdk.plugin import base as plugin_base  # noqa: PLC0415

    recorder, alerts = Recorder(), []
    plugin_base.PluginChain = lambda: recorder  # type: ignore[assignment,misc]
    manager = PluginManager()

    async def no_market(_force: bool = False) -> list[Any]:
        return []

    async def no_identities(_ids: list[str]) -> list[Any]:
        return []

    catalog.configure_plugin_catalog_query(catalog.PluginCatalogQuery(
        installed_plugins=manager.get_installed_plugins, local_plugins=manager.get_local_plugins, local_repo_plugins=list,
        online_candidates=no_market, process_plugins=manager.process_plugins_list, identities=no_identities, free_threaded=lambda: False))

    scheduler = Scheduler()
    scheduler.configure_services(SimpleNamespace(
        put_message=lambda **kwargs: alerts.append(kwargs), post_message=lambda message: None))
    scheduling.get_scheduler = lambda: scheduler  # type: ignore[assignment]

    command = object.__new__(command_module.Command)
    command._preset_commands = command._other_commands = {}  # noqa: SLF001
    command._rlock, command._plugin_commands, command._commands = threading.RLock(), {}, {}  # noqa: SLF001
    command.pluginmanager, command.messagehelper = manager, SimpleNamespace(put=lambda **kwargs: alerts.append(kwargs))

    def refresh_commands(_pid: Any = None) -> None:
        command._plugin_commands = command._Command__build_plugin_commands()  # noqa: SLF001
        command._commands = dict(command._plugin_commands)  # noqa: SLF001

    command.init_commands = refresh_commands
    register_command_class(lambda: command)
    # 命令执行后的事件改为等待处理完成，结果才确定。
    command_module.Command.send_plugin_event = staticmethod(lambda etype, data: eventmanager.send_event_strict(etype, data))

    def current(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        user = request.headers.get("x-contract-user")
        if user not in PRINCIPALS:
            raise HTTPException(status_code=401, detail="Not authenticated")
        return PRINCIPALS[user]

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return SimpleNamespace(is_active=True, **current(request))

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        if request.query_params.get("apikey") == API_TOKEN:
            return TokenPayload(sub=1, username="admin", super_user=True, purpose="authentication")
        data = current(request)
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], purpose="authentication")

    principal.__annotations__ = token.__annotations__ = {"request": Request}
    real_apikey = access._verify_key  # noqa: SLF001

    def apikey(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return real_apikey(request.query_params.get("apikey"), API_TOKEN, "apikey")

    apikey.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(StarletteHTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    for router in (endpoint.router, pluginloglevel.router, plugintarget.router):
        app.include_router(router, prefix="/api/v1/plugin")
    repository = TransactionalPluginDataRepository(async_session_scope)
    app.dependency_overrides.update({
        auth_deps.get_current_active_user_async: principal, auth_deps.get_current_active_user: principal, access.verify_token: token,
        access.verify_apikey: apikey, context.get_host_runtime: lambda: SimpleNamespace(plugin_data=repository)})
    endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(root_path=parts["root"].parents[1])
    endpoint.verify_resource_token = lambda value: None if value else access._decode_or_http_error(value, "resource")  # noqa: SLF001
    routes.configure_plugin_routes(FastAPIDynamicRouteRegistry(
        app=app, plugin_ids=manager.get_running_plugin_ids, plugin_apis=manager.get_plugin_apis, verify_token=access.verify_token,
        verify_apikey=access.verify_apikey, prefix="/api/v1/plugin", log=SimpleNamespace(debug=lambda *_: None, error=lambda *_: None)))
    client = TestClient(app, raise_server_exceptions=False)
    shown = ("content-type", "cache-control", "content-disposition", "x-total-count", "x-result-count", "x-page", "x-page-size")
    root = str(parts["root"])
    etag = {"value": ""}

    def exchange(step: dict[str, Any]) -> dict[str, Any]:
        query = dict(step["query"])
        headers = {key: value.replace("<etag>", etag["value"]) for key, value in step.get("headers", {}).items()}
        headers["x-contract-user"] = step["user"]
        if step["user"] == "apikey":
            query["apikey"] = API_TOKEN
        if step["user"] in PRINCIPALS:
            headers["cookie"] = "MoviePilot=contract"
        kwargs = {"content": json.dumps(step["body"]).encode()} if "body" in step else {}
        if kwargs:
            headers["content-type"] = "application/json"
        response = client.request(step["method"], "/api/v1" + step["path"], params=query or None, headers=headers, **kwargs)
        out: dict[str, Any] = {"status": response.status_code, "headers": {key: response.headers[key] for key in shown if key in response.headers}}
        if "etag" in response.headers:
            etag["value"] = response.headers["etag"]
            out["etag"] = True
        if response.headers.get("content-type", "").startswith("application/json"):
            out["json"] = json.loads(response.text.replace(root, "<plugins>"))
        else:
            out["text"] = response.text
        return out

    def rows(sql: str) -> list[Any]:
        with SessionFactory() as session:
            return [dict(row) for row in session.execute(text(sql)).mappings()]

    def snapshot() -> dict[str, Any]:
        jobs = []
        for item in scheduler._scheduler.get_jobs():  # noqa: SLF001
            state = scheduler._jobs[item.kwargs["job_id"]]  # noqa: SLF001
            jobs.append({"id": item.kwargs["job_id"], "name": item.name, "trigger": str(item.trigger), "provider": state["provider_name"]})
        data: dict[str, Any] = {}
        for row in rows("SELECT plugin_id, key, value FROM plugindata ORDER BY plugin_id, id"):
            data.setdefault(row["plugin_id"], {})[row["key"]] = row["value"]
        return {
            "running": sorted(manager.running_plugins), "jobs": sorted(jobs, key=lambda item: item["id"]), "commands": build_command_items(),
            "messages": list(recorder.messages), "alerts": [{key: str(value) for key, value in item.items()} for item in alerts],
            "installed": rows("SELECT value FROM systemconfig WHERE key = 'UserInstalledPlugins'")[0]["value"],
            "instances": rows("SELECT instance_id, source_plugin_id, is_enabled, log_level, log_expires_at, config_data FROM plugininstance ORDER BY instance_id"),
            "data": data}

    def register_everything() -> None:
        scheduler.init_plugin_jobs()
        refresh_commands()
        routes.register_plugin_api()

    def start(scenario: dict[str, Any]) -> None:
        with SessionFactory() as session:
            session.execute(text("DELETE FROM plugindata"))
            session.execute(text("DELETE FROM plugininstance"))
            for item in scenario["instances"]:
                session.execute(text(
                    "INSERT INTO plugininstance (instance_id, source_plugin_id, plugin_name, plugin_desc, plugin_icon, is_default_target, is_enabled, log_level, config_data, created_at, updated_at)"
                    " VALUES (:instance_id, :source_plugin_id, :plugin_name, :plugin_desc, :plugin_icon, false, :enabled, :log_level, CAST(:config AS json), :now, :now)"), {
                    "plugin_name": None, "plugin_desc": None, "plugin_icon": None, "log_level": None, "now": "2026-01-01T00:00:00+00:00",
                    **item, "config": None if item["config"] is None else json.dumps(item["config"])})
            for plugin_id, data in scenario["data"].items():
                for key, value in data.items():
                    session.execute(text("INSERT INTO plugindata (plugin_id, key, value) VALUES (:id, :key, CAST(:value AS json))"),
                                    {"id": plugin_id, "key": key, "value": json.dumps(value)})
            session.commit()
        get_configured_system_config().set(SystemConfigKey.UserInstalledPlugins, scenario["installed"])
        recorder.messages.clear()
        alerts.clear()
        parts["level"]["value"] = scenario["level"]
        scheduler._scheduler = BackgroundScheduler(timezone="Asia/Shanghai")  # noqa: SLF001
        scheduler._scheduler.start(paused=True)  # noqa: SLF001
        scheduler._lifecycle_state = "running"  # noqa: SLF001
        parts["startup"]._prime_plugin_instance_log_levels()  # noqa: SLF001
        manager.start()
        register_everything()

    def finish(scenario: dict[str, Any]) -> None:
        manager.stop()
        manager._plugin_registry._runtime_statuses.clear()  # noqa: SLF001
        for item in scenario["instances"]:
            log_module.clear_plugin_instance_log_level(item["instance_id"])
        scheduler._scheduler.shutdown(wait=False)  # noqa: SLF001
        scheduler._jobs.clear()  # noqa: SLF001
        for plugin_id in ("Alpha", "Beta", "Gamma", "Delta", "AlphaTwo"):
            routes.remove_plugin_api(plugin_id)

    def perform(step: dict[str, Any]) -> Any:
        if step["kind"] == "http":
            return exchange(step)
        if step["kind"] == "event":
            try:
                eventmanager.send_event_strict(EventType[step["event"]], step["data"])
            except Exception as error:  # noqa: BLE001
                return {"error": type(error).__name__}
            return {"error": None}
        if step["kind"] == "job":
            scheduler.start(step["id"])
            return {}
        if step["kind"] == "command":
            name, *args = step["text"].split()
            command.execute(name, " ".join(args), channel=NotificationChannel.Web, source="机器人", userid="u1")
            return {"found": bool(command.get(name))}
        parts["level"]["value"] = step["level"]
        # ``init_config`` 会先按安装包分类，合成插件没有安装记录；停止后全部重新启动与它的效果相同。
        manager.stop()
        manager.start()
        register_everything()
        return {}

    eventmanager.start()
    result = []
    for scenario in scenarios():
        start(scenario)
        steps, previous = [], snapshot()
        initial = previous
        for step in scenario["steps"]:
            outcome: dict[str, Any] = {"step": step, "result": perform(step)}
            state = snapshot()
            changed = {key: value for key, value in state.items() if value != previous[key]}
            if changed:
                outcome["changed"] = changed
            previous = state
            steps.append(outcome)
        finish(scenario)
        result.append({**scenario, "initial": initial, "steps": steps})
    eventmanager.stop()
    return {"principals": PRINCIPALS, "api_token": API_TOKEN, "assets": ASSETS, "scenarios": result}


CHILDREN = {"scenarios": child_scenarios}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t98")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    env = {"RESOURCE_SECRET_KEY": SECRET, "MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix}
    data = transfer._run_child("scenarios", python_repo, None, env)  # noqa: SLF001
    steps = sum(len(item["steps"]) for item in data["scenarios"])
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "scenarios": len(data["scenarios"]), "steps": steps})  # noqa: SLF001
    (output / "scenarios.json").write_text(json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{len(data['scenarios'])} 个场景，{steps} 步")
    return 0


if __name__ == "__main__":
    sys.exit(main())
