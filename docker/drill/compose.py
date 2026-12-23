"""正式切换用的 compose 工具，在新镜像的 Python 里运行（见 cutover.sh），说明见 docs/cutover.md。只用标准库，不打印任何变量的值。

    check <服务名>          读 `docker compose config --format json`，列出与切换有关的设置，有要先处理的就写「停：」
    edit <服务名> <镜像>    读 compose 文件，输出改好的文件：改 image，停止时限改成 3 分钟，每次都重新下载的 pull_policy 改成 missing
"""

import json
import re
import sys

GRACE = "3m"
# 本地已有镜像时不会再去下载的写法；其余的（always、daily、build 等）会让回退用的本地标签起不来
KEEP_LOCAL = ("missing", "if_not_present", "never")


def fail(text):
    sys.exit(f"停：{text}")


def check(name):
    project = json.load(sys.stdin)
    services = project.get("services", {})
    if name not in services:
        fail(f"compose 文件里没有服务 {name}")
    service = services[name]
    environment = service.get("environment") or {}
    policy = service.get("pull_policy")
    print("项目里的服务：")
    for key, value in sorted(services.items()):
        print(f"  {key}  {value.get('image', '（本地构建）')}{'  ← MoviePilot' if key == name else ''}")
    print(f"停止时限：{service.get('stop_grace_period', '没有写（10 秒）')}")
    print(f"重启策略：{service.get('restart', '没有写')}")
    print(f"pull_policy：{policy or '没有写'}")
    print(f"compose 给的变量（只列名字）：{' '.join(sorted(environment)) or '没有'}")

    stops = []
    if "build" in service:
        stops.append("写了 build:，镜像是在本机构建的")
    if service.get("user"):
        stops.append("写了 user:，新版要以 root 启动，再按 PUID、PGID 切换")
    if service.get("secrets"):
        stops.append("用了 Docker Secrets，本文没有覆盖")
    for key in ("entrypoint", "command"):
        if service.get(key):
            stops.append(f"写了 {key}:，会盖掉新镜像自己的启动方式")
    if service.get("restart") not in ("always", "unless-stopped"):
        stops.append("没有自动重启策略（restart: unless-stopped）")
    if environment.get("LD_PRELOAD"):
        stops.append("设了 LD_PRELOAD，新镜像里没有那个文件，要删掉")
    arenas = str(environment.get("MALLOC_ARENA_MAX") or "2")
    if not arenas.isdigit() or int(arenas) > 2:
        stops.append("设了大于 2 的 MALLOC_ARENA_MAX，内存会涨，要删掉")
    for volume in service.get("volumes") or []:
        if re.match(r"/(app|public)(/|$)", volume.get("target", "")):
            stops.append(f"挂载盖住了程序目录 {volume['target']}")
    for text in stops:
        print(f"停：{text}")
    print(f"有 {len(stops)} 处要先处理" if stops else "没有要先处理的")
    sys.exit(1 if stops else 0)


def indent(line):
    return len(line) - len(line.lstrip(" "))


def is_content(line):
    return bool(line.strip()) and not line.lstrip().startswith("#")


def edit(name, image):
    # 按字节读写，换行符与其余内容原样保留
    lines = sys.stdin.buffer.read().decode("utf-8").splitlines(keepends=True)
    tops = [i for i, line in enumerate(lines) if re.match(r"services\s*:\s*(#.*)?$", line.rstrip())]
    if len(tops) != 1:
        fail("没有找到 services: 这一行")
    key = re.compile(rf"""(["']?){re.escape(name)}\1\s*:\s*(#.*)?$""")
    start = level = None
    for i in range(tops[0] + 1, len(lines)):
        if not is_content(lines[i]):
            continue
        if indent(lines[i]) == 0:
            break
        level = level or indent(lines[i])
        if indent(lines[i]) == level and key.match(lines[i].strip()):
            start = i
            break
    if start is None:
        fail(f"没有在 services: 下面找到单独一行的 {name}:")
    end = next((i for i in range(start + 1, len(lines)) if is_content(lines[i]) and indent(lines[i]) <= level), len(lines))
    body = [i for i in range(start + 1, end) if is_content(lines[i])]
    if not body:
        fail(f"服务 {name} 下面没有内容")
    pad = lines[body[0]][: indent(lines[body[0]])]

    def rows(field):
        return [i for i in body if re.match(rf"{re.escape(pad)}{field}\s*:", lines[i])]

    ending = "\r\n" if lines[start].endswith("\r\n") else "\n"
    found = rows("image")
    if len(found) != 1:
        fail(f"服务 {name} 下面应当正好有一行 image:，找到 {len(found)} 行")
    for i in rows("pull_policy"):
        if lines[i].split(":", 1)[1].split("#")[0].strip().strip("\"'") not in KEEP_LOCAL:
            lines[i] = f"{pad}pull_policy: missing{ending}"
    grace = rows("stop_grace_period")
    for i in grace:
        lines[i] = f"{pad}stop_grace_period: {GRACE}{ending}"
    lines[found[0]] = f"{pad}image: {image}{ending}" + ("" if grace else f"{pad}stop_grace_period: {GRACE}{ending}")
    sys.stdout.buffer.write("".join(lines).encode("utf-8"))


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "check":
        check(sys.argv[2])
    elif len(sys.argv) == 4 and sys.argv[1] == "edit":
        edit(sys.argv[2], sys.argv[3])
    else:
        sys.exit(__doc__)
