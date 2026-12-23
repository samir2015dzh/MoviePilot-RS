"""演练用的工具，在新镜像的 Python 里运行（见 lib.sh 的 tool），说明见 docs/drill.md。只用标准库，不打印任何口令。

    prepare                         从正式容器的变量与 app.env 生成副本要用的变量文件
    targets                         从标准输入读「类别<TAB>名称<TAB>网址或地址:端口」，再加上外网，写成目标清单
    host                            列出宿主机的地址与监听端口，并连外网作对照（要用宿主机网络运行）
    outside                         在正式网络里逐项连接正式库、下载器等，作对照
    inside                          在演练网络里逐项连接，任何一项连得上就不通过
    pages <文件>                    登录副本，把各页面的条数与摘要写进文件
    write / verify                  做几项会写库的操作 / 核对这些操作的结果还在
    restart                         像在页面上点「重启」一样重启主程序
"""

import hashlib
import http.client
import json
import os
import re
import secrets
import socket
import sys
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SECRET, WORK = Path("/secret"), Path("/work")
BASE = "http://mpdrill-app:3000/api/v1"
#: 作外网的代表；有的在国内本来就连不上，对照里至少要有一个连得上
EXTERNAL = "www.baidu.com:443 api.themoviedb.org:443 api.telegram.org:443 github.com:443"


def fail(message, code=1):
    print(f"停：{message}", file=sys.stderr)
    sys.exit(code)


def save(path, text, mode=0o600):
    path.touch(mode)
    path.chmod(mode)
    path.write_text(text, encoding="utf-8")


# ---------------------------------------------------------------- 变量文件

def env_lines(path):
    return [line for line in path.read_text(encoding="utf-8").splitlines() if "=" in line]


def app_env(path):
    """`app.env` 的变量；值按 Python 版的写法去掉单引号与转义。"""
    found = {}
    if path.is_file():
        for line in path.read_text(encoding="utf-8-sig").splitlines():
            matched = re.match(r"\s*(?:export\s+)?([A-Za-z_]\w*)\s*=\s*(.*?)\s*$", line)
            if matched:
                value = matched[2]
                quoted = re.match(r"'((?:[^'\\]|\\.)*)'", value) or re.match(r'"((?:[^"\\]|\\.)*)"', value)
                found[matched[1]] = re.sub(r"\\(['\"\\])", r"\1", quoted[1]) if quoted else re.split(r"\s+#", value)[0]
    return found


def prepare():
    image = set(env_lines(SECRET / "image.env"))
    # 只要用户自己设置的，不要旧镜像自带的（PATH、LD_PRELOAD 等不能带给新镜像）
    own = dict(line.split("=", 1) for line in env_lines(SECRET / "prod.env") if line not in image)
    settings = {**app_env(Path("/prod-config/app.env")), **own}
    host = settings.get("DB_POSTGRESQL_HOST", "localhost")
    port = settings.get("DB_POSTGRESQL_PORT") or "5432"
    user, name = settings.get("DB_POSTGRESQL_USERNAME", "moviepilot"), settings.get("DB_POSTGRESQL_DATABASE", "moviepilot")
    if host.startswith("/"):
        fail("正式库用的是 Unix 套接字，本文没有覆盖，请告诉所有者")
    save(SECRET / "prod-db.env", f"PGHOST={host}\nPGPORT={port}\nPGUSER={user}\nPGDATABASE={name}\n"
         f"PGPASSWORD={settings.get('DB_POSTGRESQL_PASSWORD', 'moviepilot')}\nPGCONNECT_TIMEOUT=10\n"
         "PGOPTIONS=-c default_transaction_read_only=on\n")
    password = secrets.token_hex(16)
    save(SECRET / "pg.env", f"POSTGRES_USER={user}\nPOSTGRES_DB={name}\nPOSTGRES_PASSWORD={password}\n")
    save(SECRET / "copy-db.env", f"PGHOST=mpdrill-pg\nPGPORT=5432\nPGUSER={user}\nPGDATABASE={name}\nPGPASSWORD={password}\n")
    save(SECRET / "admin.txt", f"mpdrill-admin\n{secrets.token_hex(12)}\n")
    save(SECRET / "own.env", "".join(f"{key}={value}\n" for key, value in own.items()))
    fixed = {"DB_POSTGRESQL_HOST": "mpdrill-pg", "DB_POSTGRESQL_PORT": "5432", "DB_POSTGRESQL_DATABASE": name,
             "DB_POSTGRESQL_USERNAME": user, "DB_POSTGRESQL_PASSWORD": password, "NGINX_PORT": "3000", "PORT": "3001",
             "ENABLE_SSL": "false", "MOVIEPILOT_BROWSER_DOWNLOAD": "false"}
    save(SECRET / "app.env", "".join(f"{key}={value}\n" for key, value in {**own, **fixed}.items()))
    addresses = [f"正式库\t正式库\t{host}:{port}"]
    if settings.get("PROXY_HOST"):
        proxy = split_address(settings["PROXY_HOST"])
        addresses.append(f"代理\t代理\t{proxy[0]}:{proxy[1]}")
    save(WORK / "addresses.txt", "\n".join(addresses) + "\n")
    print(f"正式库：{host}:{port}，库名 {name}，用户 {user}")
    print(f"运行用户：PUID={own.get('PUID', '0')} PGID={own.get('PGID', '0')}")
    print(f"容器里设置过的变量（只列名字）：{' '.join(sorted(own)) or '没有'}")
    print(f"固定了 SECRET_KEY：{'是' if settings.get('SECRET_KEY') else '否'}")


# ---------------------------------------------------------------- 隔离

def split_address(text):
    parsed = urllib.parse.urlsplit(text if "://" in text else f"//{text}")
    return parsed.hostname, parsed.port or (443 if parsed.scheme == "https" else 80)


def targets():
    found = [f"外网\t{item.split(':')[0]}\t{item}" for item in (os.environ.get("EXTERNAL") or EXTERNAL).split()]
    found += (WORK / "addresses.txt").read_text().splitlines()
    found += [line for line in sys.stdin.read().splitlines() if line.count("\t") == 2]
    rows = []
    for line in found:
        kind, name, address = line.split("\t")
        host, port = split_address(address)
        if host:
            rows.append(f"{kind}\t{name}\t{host}\t{port}")
    save(WORK / "targets.tsv", "\n".join(dict.fromkeys(rows)) + "\n")
    print(f"目标清单 {len(set(rows))} 项：")
    for row in dict.fromkeys(rows):
        print("  " + row.replace("\t", "  "))


def host_addresses():
    lines = Path("/proc/net/fib_trie").read_text().splitlines()
    found = {re.search(r"[\d.]{7,}", lines[number - 1])[0] for number, line in enumerate(lines) if "/32 host LOCAL" in line}
    return sorted(address for address in found if not address.startswith("127."))


def host():
    ports = {}
    for file in ("tcp", "tcp6"):
        table = Path(f"/proc/net/{file}")
        for line in table.read_text().splitlines()[1:] if table.exists() else []:
            local, state = line.split()[1], line.split()[3]
            address, port = local.split(":")
            if state != "0A":
                continue
            plain = ".".join(str(byte) for byte in reversed(bytes.fromhex(address[-8:])))
            if not plain.startswith("127.") and address != "00000000000000000000000001000000":
                ports.setdefault(int(port, 16), set()).add(plain)
    addresses = host_addresses()
    rows = [f"宿主机\t端口 {port}\t{address}\t{port}" for port, listening in sorted(ports.items()) for address in addresses
            if "0.0.0.0" in listening or address in listening]
    save(WORK / "host.tsv", "\n".join(rows) + "\n")
    print(f"宿主机有 {len(addresses)} 个地址、{len(ports)} 个对外监听的端口，共 {len(rows)} 项")
    known = control("在宿主机上", lambda kind: kind == "外网")
    save(WORK / "outside.tsv", "".join("\t".join(row) + "\n" for row in known))
    if not any(row[5] == "通" for row in known):
        fail("宿主机一个外网地址都连不上，证明不了演练网络与外网隔开。换几个连得上的地址写进 EXTERNAL，再继续")


def connect(address, port, seconds=3):
    try:
        socket.create_connection((address, int(port)), seconds).close()
        return "通"
    except OSError as error:
        return f"不通（{error.strerror or type(error).__name__}）"


def control(where, wanted):
    """对照：逐项解析并连接 `wanted` 选中的类别，返回带地址与结果的各行。"""
    def probe(row):
        try:
            address = socket.getaddrinfo(row[2], int(row[3]), socket.AF_INET, socket.SOCK_STREAM)[0][4][0]
        except OSError:
            return [*row, "-", "不通（域名解析不出）"]
        return [*row, address, connect(address, row[3])]

    rows = [line.split("\t") for line in (WORK / "targets.tsv").read_text().splitlines()]
    with ThreadPoolExecutor(16) as pool:
        found = list(pool.map(probe, [row for row in rows if wanted(row[0])]))
    print(f"对照（{where}）：")
    for row in found:
        print(f"  {row[0]}  {row[1]}  {row[3]}  {row[5]}")
    return found


def outside():
    found = control("在正式网络里", lambda kind: kind != "外网")
    with open(WORK / "outside.tsv", "a", encoding="utf-8") as file:
        file.writelines("\t".join(row) + "\n" for row in found)
    # 正式库、下载器、媒体服务器平时一定连得上；连不上说明地址不对，里面连不上也就证明不了什么
    wrong = [row[1] for row in found if row[0] != "代理" and row[5] != "通"]
    if wrong:
        fail(f"对照里连不上：{'、'.join(wrong)}。先弄清地址是否正确，再继续")
    print("对照通过：这些地址平时连得上")


def inside():
    known = [line.split("\t") for line in (WORK / "outside.tsv").read_text().splitlines()]
    hosts = [line.split("\t") for line in (WORK / "host.tsv").read_text().splitlines() if line]
    subnet = os.environ["SUBNET"]
    gateway = subnet.split("/")[0].rsplit(".", 1)[0] + ".1"
    ports = sorted({row[3] for row in hosts} | {"22", "80", "443", "2375", "5432"}, key=int)
    probes = [(row[0], row[1], address, row[3]) for row in known for address in dict.fromkeys((row[2], row[4])) if address != "-"]
    probes += [(kind, name, address, port) for kind, name, address, port in hosts]
    probes += [("网关", f"端口 {port}", gateway, port) for port in ports]
    with ThreadPoolExecutor(64) as pool:
        results = list(pool.map(lambda item: connect(item[2], item[3]), probes))
    print("在演练网络里：")
    failed = []
    for kind in dict.fromkeys(item[0] for item in probes):
        mine = [(item, result) for item, result in zip(probes, results) if item[0] == kind]
        opened = [item for item, result in mine if result == "通"]
        print(f"  {kind}：试了 {len(mine)} 项，连得上 {len(opened)} 项，原因 {'、'.join(sorted({result for _, result in mine if result != '通'}))}")
        failed += [f"{kind} {item[1]} {item[2]}:{item[3]}" for item in opened]
    routes = [line.split() for line in Path("/proc/net/route").read_text().splitlines()[1:]]
    if any(route[1] == "00000000" for route in routes):
        failed.append("有默认路由")
    interfaces = Path("/proc/net/if_inet6")
    if interfaces.exists() and any(not line.endswith(" lo") for line in interfaces.read_text().splitlines()):
        failed.append("网卡上有 IPv6 地址")
    try:
        socket.gethostbyname("www.baidu.com")
        failed.append("能解析外部域名")
    except OSError:
        print("  外部域名：解析不出")
    if failed:
        sys.stdout.flush()
        fail("隔离不成立，下面这些在演练网络里连得上或不该出现：\n  " + "\n  ".join(failed))
    print("隔离确认通过")


# ---------------------------------------------------------------- 接口

TOKEN = None


def call(method, path, body=None, form=None):
    data, headers = None, {}
    if form is not None:
        data, headers["Content-Type"] = urllib.parse.urlencode(form).encode(), "application/x-www-form-urlencoded"
    elif body is not None or method in ("POST", "PUT"):
        data, headers["Content-Type"] = json.dumps(body, ensure_ascii=False).encode() if body is not None else b"", "application/json"
    if TOKEN:
        headers["Authorization"] = f"Bearer {TOKEN}"
    request = urllib.request.Request(BASE + urllib.parse.quote(path, safe="/?&=%"), data, headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=120) as reply:
            found = json.loads(reply.read() or b"null")
    except urllib.error.HTTPError as error:
        fail(f"{method} {path} 返回 {error.code}")
    except (OSError, http.client.HTTPException) as error:
        fail(f"{method} {path} 没有应答：{error}")
    if isinstance(found, dict) and "success" in found:
        if not found["success"]:
            fail(f"{method} {path} 没有成功：{found.get('message')}")
        return found.get("data")
    return found


def login(name=None, password=None):
    global TOKEN
    if name is None:
        name, password = (SECRET / "admin.txt").read_text().split()
    TOKEN = None
    TOKEN = call("POST", "/login/access-token", form={"username": name, "password": password})["access_token"]


def setting(key):
    return (call("GET", f"/system/setting/{key}") or {}).get("value")


def digest(value):
    return hashlib.md5(json.dumps(value, ensure_ascii=False, sort_keys=True).encode()).hexdigest()[:12]


def rows(found, *keys):
    return sorted(([item.get(key) for key in keys] for item in found or []), key=str)


def pages(path):
    login()
    history = call("GET", "/history/transfer?page=1&count=100")
    failed = call("GET", "/history/transfer?page=1&count=100&status=false")
    shown = {
        "用户": rows(call("GET", "/user/"), "name", "is_superuser", "is_active"),
        "站点": rows(call("GET", "/site/"), "id", "name", "url", "pri", "is_active"),
        "订阅": rows(call("GET", "/subscribe/"), "id", "name", "season", "state", "total_episode", "lack_episode"),
        "电影订阅历史": rows(call("GET", "/subscribe/history/电影?page=1&count=100"), "id", "name"),
        "电视剧订阅历史": rows(call("GET", "/subscribe/history/电视剧?page=1&count=100"), "id", "name"),
        "最近的整理历史": rows(history["list"], "id", "title", "src", "dest", "status"),
        "最近失败的整理": rows(failed["list"], "id", "title", "errmsg"),
        "最近的下载历史": rows(call("GET", "/history/download?page=1&count=100"), "id", "title", "torrent_name"),
        "下载器": rows(setting("Downloaders"), "name", "type", "enabled"),
        "媒体服务器": rows(setting("MediaServers"), "name", "type", "enabled"),
        "目录": rows(setting("Directories"), "name", "download_path", "library_path"),
        "自定义识别词": setting("CustomIdentifiers") or [],
        "过滤规则组": setting("UserFilterRuleGroups") or [],
    }
    lines = [f"{name} {len(value)} {digest(value)}" for name, value in shown.items()]
    lines += [f"整理历史总数 {history['total']}", f"失败的整理总数 {failed['total']}"]
    Path(path).write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))


def write():
    login()
    done = {"password": secrets.token_hex(12), "word": f"mpdrill{secrets.token_hex(3)} => 演练"}
    call("POST", "/user/", {"name": "mpdrill-user", "password": done["password"], "is_active": True, "is_superuser": False})
    print("新增用户 mpdrill-user")
    words = setting("CustomIdentifiers") or []
    call("POST", "/system/setting/CustomIdentifiers", [*words, done["word"]])
    print(f"识别词从 {len(words)} 条加到 {len(words) + 1} 条")
    days = call("GET", "/system/env")["DB_BACKUP_RETENTION_DAYS"]
    done["days"] = days + 1
    call("POST", "/system/env", {"DB_BACKUP_RETENTION_DAYS": done["days"]})
    print(f"设置：备份保留天数从 {days} 改成 {done['days']}")
    sites = call("GET", "/site/")
    if sites:
        site = call("GET", f"/site/{sites[0]['id']}")
        done["site"], done["timeout"] = site["id"], (site.get("timeout") or 15) + 1
        call("PUT", "/site/", {**site, "timeout": done["timeout"]})
        print(f"站点 {site['id']}：超时改成 {done['timeout']} 秒")
    history = call("GET", "/history/transfer?page=1&count=1")
    if history["list"]:
        done["history"], done["total"] = history["list"][0]["id"], history["total"] - 1
        call("DELETE", "/history/transfer", history["list"][0])
        print(f"删除一条整理历史（编号 {done['history']}），还剩 {done['total']} 条")
    subscriptions = call("GET", "/subscribe/")
    if subscriptions:
        done["subscription"] = subscriptions[0]["id"]
        call("PUT", f"/subscribe/status/{done['subscription']}?state=S")
        print(f"暂停订阅 {done['subscription']}")
    done["backup"] = call("POST", "/system/database/backups")["name"]
    print(f"手动备份 {done['backup']}")
    save(SECRET / "written.json", json.dumps(done))


def verify():
    login()
    done = json.loads((SECRET / "written.json").read_text())
    checks = {"识别词": done["word"] in (setting("CustomIdentifiers") or []),
              "备份保留天数": call("GET", "/system/env")["DB_BACKUP_RETENTION_DAYS"] == done["days"],
              "备份在列表里": done["backup"] in [item["name"] for item in call("GET", "/system/database/backups")]}
    if "site" in done:
        checks["站点的超时"] = call("GET", f"/site/{done['site']}")["timeout"] == done["timeout"]
    if "history" in done:
        found = call("GET", "/history/transfer?page=1&count=100")
        checks["删掉的整理历史没有回来"] = found["total"] == done["total"] and done["history"] not in [item["id"] for item in found["list"]]
    if "subscription" in done:
        checks["订阅仍是暂停"] = {item["id"]: item["state"] for item in call("GET", "/subscribe/")}.get(done["subscription"]) == "S"
    call("POST", f"/system/database/backups/{done['backup']}/verify")
    checks["备份校验"] = True
    login("mpdrill-user", done["password"])
    checks["新用户能登录"] = True
    for name, passed in checks.items():
        print(f"{'通过' if passed else '不符'}  {name}")
    if not all(checks.values()):
        sys.exit(1)


def restart():
    login()
    call("GET", "/system/restart")
    print("已受理重启")


if __name__ == "__main__":
    commands = {"prepare": prepare, "targets": targets, "host": host, "outside": outside, "inside": inside, "pages": pages,
                "write": write, "verify": verify, "restart": restart}
    if len(sys.argv) < 2 or sys.argv[1] not in commands:
        fail(__doc__, 2)
    commands[sys.argv[1]](*sys.argv[2:])
