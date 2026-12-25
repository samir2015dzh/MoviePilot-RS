#!/usr/bin/env python3
"""用官方版自己的代码建库、写入一份正在使用的数据，或读回 Rust 版用过的库。由 `takeover.py` 调用。

在官方版镜像里运行：`PYTHONPATH=/app CONFIG_DIR=<目录> DB_POSTGRESQL_…=… python3 python_library.py build|read`

`build` 执行真实的建表与迁移，经官方版的写入代码留下订阅、历史、设置与三种没做完的队列；`read` 用同一套模型读出全部
行，核对结构版本并把关键内容输出为 JSON。
"""

import json
import sys
import types
from datetime import datetime, timedelta

import flow
from stack import ADMIN, COOKIE, PASSWORD

# 不加载站点资源包；这里只写库，用不到它
sys.modules["app.application.site.sites"] = types.ModuleType("sites")
sys.modules["app.application.site.sites"].SitesHelper = type("SitesHelper", (), {})

from app.startup.initializers.database import prepare_database, verify_database_revision

NOW = datetime.now()
PENDING_FILE = "/media/downloads/movie/Distant.Lights.2022.1080p.BluRay.x264-GRP2.mkv"


def day(ago):
    return (NOW - timedelta(days=ago)).strftime("%Y-%m-%d %H:%M:%S")


def sessions():
    from app.db.session import SessionFactory, async_session_scope

    return SessionFactory, async_session_scope


def channels():
    """官方版自己的渠道设置，用它的迁移从旧写法换算；旧键 `Notifications` 它已经不读了。"""
    from database.legacy.channel_resources_v1 import read_channel_resources

    # 真实的会话编号是数字，其他写法会被它的迁移丢掉
    telegram = {**flow.TELEGRAM, "config": {**flow.TELEGRAM["config"], "TELEGRAM_CHAT_ID": "-1001234567890"}}
    return read_channel_resources(None, [telegram]).model_dump(mode="json")


def settings_rows():
    from app.db.models.systemconfig import SystemConfig

    values = {
        "Downloaders": [flow.QB], "MediaServers": [flow.EMBY], "Directories": flow.DIRECTORIES, "ChannelSettings": channels(),
        "NotificationSwitchs": [{"type": "订阅", "action": "all"}, {"type": "整理入库", "action": "admin"}],
        "IndexerSites": [1, 2], "RssSites": [1, 2],
        "CustomIdentifiers": ["# 旧库里的识别词", "Nite Train => Night Train"],
        "CustomFilterRules": [{"id": "SMALL", "name": "小文件", "include": "", "exclude": "2160p", "size_range": "0-5000", "seeders": "0"}],
        "UserFilterRuleGroups": [{"name": "日常", "rule_string": "SMALL & !BLU > SMALL", "media_type": "", "category": ""}],
        "SubscribeFilterRuleGroups": ["日常"], "UserInstalledPlugins": ["AutoSignIn", "RemovedPlugin"],
    }
    return [SystemConfig(key=key, value=value) for key, value in values.items()]


def build():
    from app.application.security.token import get_password_hash
    from app.db.models.downloadhistory import DownloadFiles, DownloadHistory
    from app.db.models.message import Message as MessageRow
    from app.db.models.plugindata import PluginData
    from app.db.models.site import Site
    from app.db.models.subscribehistory import SubscribeHistory
    from app.db.models.systemconfig import SystemConfig
    from app.db.models.transferhistory import TransferHistory
    from app.db.models.user import User

    prepare_database()
    verify_database_revision()
    factory, _ = sessions()
    episode = "/media/library/电视剧/长夜列车 (2023)/Season 1/长夜列车 - S01E01 - 第 1 集.mkv"
    source = f"/media/downloads/tv/{flow.FIRST}.mkv"

    def item(path, size=3 << 20):
        return {"storage": "local", "type": "file", "path": path, "name": path.rsplit("/", 1)[1], "basename": path.rsplit("/", 1)[1][:-4],
                "extension": "mkv", "size": size}

    with factory() as session:
        kept = {row.key for row in session.query(SystemConfig)}
        rows = settings_rows()
        for row in rows:
            if row.key in kept:
                session.query(SystemConfig).filter(SystemConfig.key == row.key).delete()
        session.add_all(rows)
        session.query(User).delete()
        session.add_all([
            User(name=ADMIN, hashed_password=get_password_hash(PASSWORD), is_active=True, is_superuser=True, permissions={}, settings={}),
            User(name="viewer", hashed_password=get_password_hash(PASSWORD), is_active=True, is_superuser=False,
                 permissions={"discovery": True, "search": False, "subscribe": True, "manage": False}, settings={"nickname": "旧用户"}),
        ])
        for number, (host, name) in enumerate((("pt-one.test", "甲站"), ("pt-two.test", "乙站")), 1):
            session.add(Site(name=name, domain=host, url=f"https://{host}/", pri=number, cookie=COOKIE, ua="acceptance",
                             rss=f"https://{host}/torrentrss.php", is_active=True))
        for number in range(1, 61):
            session.add(DownloadHistory(path=f"/media/downloads/tv/Old.Show.S01E{number:02}.mkv", type="电视剧", title="旧剧", year="2020",
                                        media_source="themoviedb", media_id="900", seasons="S01", episodes=f"E{number:02}", downloader="qb",
                                        download_hash=f"{number:040x}", torrent_name=f"Old.Show.S01E{number:02}", torrent_site="甲站",
                                        username=ADMIN, date=day(70 - number), note={"source": "旧库"}))
            session.add(TransferHistory(src=f"/media/downloads/tv/Old.Show.S01E{number:02}.mkv", src_storage="local",
                                        src_fileitem=item(f"/media/downloads/tv/Old.Show.S01E{number:02}.mkv"),
                                        dest=f"/media/library/电视剧/旧剧 (2020)/Season 1/旧剧 - S01E{number:02}.mkv", dest_storage="local",
                                        dest_fileitem=item(f"/media/library/电视剧/旧剧 (2020)/Season 1/旧剧 - S01E{number:02}.mkv"), mode="link",
                                        type="电视剧", category="国产剧", title="旧剧", year="2020", media_source="themoviedb", media_id="900",
                                        seasons="S01", episodes=f"E{number:02}", downloader="qb", download_hash=f"{number:040x}",
                                        status=number % 10 != 0, errmsg="媒体库空间不足" if number % 10 == 0 else None, date=day(70 - number),
                                        files=[]))
            session.add(MessageRow(channel="Telegram", mtype="整理入库", title=f"旧剧 S01E{number:02} 已入库", text="质量：1080p", userid="chat-admin",
                                   reg_time=day(70 - number), action=1, note=[]))
        session.add(DownloadHistory(path=source, type="电视剧", title=flow.SHOW, year="2023", media_source="themoviedb", media_id="202", seasons="S01",
                                    episodes="E01", downloader="qb", download_hash="a" * 40, torrent_name=flow.FIRST, torrent_site="甲站",
                                    username=ADMIN, date=day(2)))
        session.add(DownloadFiles(downloader="qb", download_hash="a" * 40, fullpath=source, savepath="/media/downloads/tv",
                                  filepath=source.rsplit("/", 1)[1], torrentname=flow.FIRST, state=1))
        session.add(TransferHistory(src=source, src_storage="local", src_fileitem=item(source), dest=episode, dest_storage="local",
                                    dest_fileitem=item(episode), mode="link", type="电视剧", category="国产剧", title=flow.SHOW, year="2023",
                                    media_source="themoviedb", media_id="202", seasons="S01", episodes="E01", downloader="qb",
                                    download_hash="a" * 40, status=True, date=day(1), files=[source]))
        session.add(SubscribeHistory(name="旧剧", year="2020", type="电视剧", media_source="themoviedb", media_id="900", season=1, total_episode=60,
                                     start_episode=1, username=ADMIN, date=day(5), sites=[1], filter_groups=["日常"]))
        session.add(PluginData(plugin_id="RemovedPlugin", key="history", value={"旧插件": [1, 2, 3]}))
        session.commit()
    queues(factory)
    print(json.dumps({"revision": "ok"}))


def queues(factory):
    """三种没做完的队列都经 Python 版的写入代码产生：新增订阅与它的后台消息、订阅搜索、已登记没开始的整理。"""
    from app.application.subscription.write import add_subscribe
    from app.chain.transfer import TransferChain
    from app.application.transfer.models import TransferTask
    from app.core.context import MediaInfo
    from app.db.adapters.subscription import TransactionalSubscriptionRepository
    from app.db.adapters.subscriptionsearch import TransactionalSubscriptionSearchRepository
    from app.db.adapters.transfer.admission import TransactionalTransferAdmissionRepository
    from app.schemas import FileItem, Message
    from app.schemas.types import MediaSource, MediaType

    repository = TransactionalSubscriptionRepository(*sessions())
    media = MediaInfo(media_source=MediaSource.TMDB, media_id="202", type=MediaType.TV, title=flow.SHOW, year="2023", vote_average=8.1, overview="旧库里的订阅")
    notice = Message(mtype="订阅", title=f"{flow.SHOW} (2023) S01 已添加订阅", text="来自旧库").model_dump(mode="json")
    created, message = add_subscribe(media, repository, notification=notice, season=1, username=ADMIN, sites=[1, 2], filter_groups=["日常"],
                                     total_episode=2, lack_episode=1, start_episode=1, state="R", date=day(1), last_update=day(1))
    if not created:
        raise SystemExit(f"新增订阅失败：{message}")
    TransactionalSubscriptionSearchRepository(*sessions()).enqueue(subscription_ids=(created,), source="manual", priority=100)
    chain = TransferChain.__new__(TransferChain)
    with open(sys.argv[2], "rb") as file:
        size = len(file.read())
    name = PENDING_FILE.rsplit("/", 1)[1]
    task = TransferTask(fileitem=FileItem(storage="local", type="file", path=PENDING_FILE, name=name, basename=name[:-4], extension="mkv", size=size),
                        background=True)
    planned = getattr(chain, "_TransferChain__build_planning_input")(task)
    TransactionalTransferAdmissionRepository(factory).admit(storage="local", src_path=PENDING_FILE, planning_input=planned)


def read():
    """用 Python 版的模型逐表读出全部行，再经它的投影读订阅、备份以外会解析 JSON 的内容。"""
    from sqlalchemy import select

    from app.application.security.token import verify_password
    from app.db.adapters.subscription import TransactionalSubscriptionRepository
    from app.db.base import Base
    from app.db.models.outbox import OutboxMessage
    from app.db.models.transferhistory import TransferHistory
    from app.db.models.user import User

    prepare_database()
    verify_database_revision()
    factory, _ = sessions()
    counts = {}
    with factory() as session:
        for mapper in sorted(Base.registry.mappers, key=lambda found: found.local_table.name):
            rows = session.scalars(select(mapper.class_)).all()
            for row in rows:
                {column.key: getattr(row, column.key) for column in mapper.column_attrs}
            counts[mapper.local_table.name] = len(rows)
        user = session.scalars(select(User).where(User.name == ADMIN)).one()
        history = [(row.title, row.episodes, row.status, row.src_fileitem["path"], row.dest) for row in session.scalars(select(TransferHistory))]
        outbox = [(row.topic, row.status) for row in session.scalars(select(OutboxMessage))]
        password = verify_password(PASSWORD, user.hashed_password)
    subscriptions = [(row.name, row.season, row.state, row.lack_episode) for row in TransactionalSubscriptionRepository(*sessions()).list()]
    from app.db.oper.systemconfig import SystemConfigOper

    config = SystemConfigOper()
    with factory() as session:
        config.load_snapshot(session)
    print(json.dumps({"counts": counts, "password": password, "history": history[60:], "outbox": outbox, "subscriptions": subscriptions,
                      "directories": [item["name"] for item in config.get("Directories")], "words": config.get("CustomIdentifiers")},
                     ensure_ascii=False))


if __name__ == "__main__":
    {"build": build, "read": read}[sys.argv[1]]()
