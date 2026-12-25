# 生产库副本演练操作文档（#111）

把正在用的 MoviePilot（官方版，v3.3.7 起，下称旧版）的数据库和配置**复制一份**，在与外界隔开的网络里换成 Rust 版（下称新版），再换回来，连做两遍。
镜像标签与摘要要等含工单 #120 的新镜像推送之后更新；现在写着的 `0.1.0-0643ef7` 接管不了官方版的库，不要用。

要回答三个问题：数据对不对、要停多久、能不能退回去。正式的 MoviePilot 全程照常运行，不停、不改。

## 开始之前

- **在哪做**：全部在运行正式 MoviePilot 的那台机器上（下称宿主机）的命令行里，用 root。不是 root 就先运行 `sudo -i`。
- **要多久**：机器跑两遍一共约 10 分钟（合成数据，库 76 MB；你的库大，导出、还原会更久）。加上看结果、填表和等所有者确认，留出半天。
- **怎样做**：从上到下，一次复制一个命令框。每步都有「通过」标准；不符合就停在那一步，把屏幕上的内容发给所有者，不要跳过，不要自己想办法绕过去。
- **谁拍板**：所有者。标了「**先问所有者**」的步骤，得到明确同意才能做。
- 换了一个命令行窗口，或断线重连后，先重新运行第 1 步的第一个命令框（三个变量），再运行 `. "$D/drill.env"`。
- 文中的「预期输出」是用**合成数据**实际跑出来的，数字、名称会与你的不同，看的是形式和结论。

要准备的：

| 东西 | 从哪来 |
|---|---|
| 新版镜像名与标签 | 所有者给。标签是 `0.1.0-0643ef7`，Docker Hub 用户名由所有者给。不用会变的 `beta`；**正式切换要用同一个标签** |
| 演练脚本 | 本仓库的 `docker/drill/` 目录，所有者给 |
| 能联网的宿主机 | 要下载新版镜像（压缩后约 141 MB）与一次性 PostgreSQL 镜像 |
| 所有者在场一次 | 第 6 步用原来的账号从浏览器登录 |

### 禁止

1. 不停止、不重启、不修改正式的 MoviePilot、数据库、下载器、Emby。
2. 对正式库只运行本文写好的 `pg_dump` 和查询。
3. 不删除任何备份。第 13 步之前什么都不删；第 13 步只删演练自己建的、名字带 `mpdrill` 的东西。
4. 不把口令、Cookie、Token 和 `secret/`、`seed/`、`logs/`、`r1/`、`r2/` 目录里的任何内容发到对话、截图里。
5. 第 4 步的隔离确认没有通过之前，不启动任何一版 MoviePilot。
6. 不把演练的容器接到别的网络（第 6 步的页面代理除外），不挂载真实的媒体目录、下载目录和 `docker.sock`。
7. 不让两个版本同时连同一个库。
8. 演练到正式切换之间不更新旧版：官方版的下一个版本会改数据库结构，结构一变就要重新演练。它自带的自动更新也要先关掉。

## 第 1 步　填写本机信息

先找到正式 MoviePilot 的容器名：

```sh
docker ps --format 'table {{.Names}}\t{{.Image}}\t{{.Ports}}'
```

把下面三行改成自己的，再运行。`D` 是演练目录，要在剩余空间够的磁盘上，**必须以 `/mpdrill` 结尾**，不能放在正式的配置目录里面。

```bash
PROD_APP=moviepilot-v3
D=/volume1/docker/mpdrill
NEW_IMAGE='<Docker Hub 用户名>/moviepilot-rs:0.1.0-0643ef7'
```

其余信息自动查出来，写进 `$D/drill.env`：

```bash
mkdir -p "$D" && chmod 700 "$D"
cat > "$D/drill.env" << EOF
D='$D'
PROD_APP='$PROD_APP'
NEW_IMAGE='$NEW_IMAGE'
PROD_CONFIG='$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/config"}}{{.Source}}{{end}}{{end}}' "$PROD_APP")'
PROD_NET='$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$PROD_APP")'
RUN_AS='$(docker exec "$PROD_APP" sh -c 'echo "${PUID:-0}:${PGID:-0}"')'
PG_MAJOR=''
SUBNET='172.31.250.0/24'
WEB_ADDR='127.0.0.1'
WEB_PORT='13000'
EXTERNAL='www.baidu.com:443 api.themoviedb.org:443 api.telegram.org:443 github.com:443'
. "\$D/tools/lib.sh"
EOF
cat "$D/drill.env"
```

预期输出（路径和名字是你自己的）：

```text
D='/volume1/docker/mpdrill'
PROD_APP='moviepilot-v3'
NEW_IMAGE='<Docker Hub 用户名>/moviepilot-rs:0.1.0-0643ef7'
PROD_CONFIG='/volume1/docker/moviepilot/config'
PROD_NET='prodnet'
RUN_AS='1000:1000'
PG_MAJOR=''
（下面几行与上面的命令相同，略）
```

| 变量 | 含义 | 查不出来或不对时 |
|---|---|---|
| `PROD_APP` | 正式容器名 | 上面的 `docker ps` |
| `PROD_CONFIG` | 正式的配置目录在宿主机上的位置 | `docker inspect -f '{{json .Mounts}}' 容器名`，找 `Destination` 为 `/config` 的 `Source` |
| `PROD_NET` | 正式容器所在的 Docker 网络，也可能是 `host` 或 `bridge` | `docker inspect -f '{{json .NetworkSettings.Networks}}' 容器名` |
| `RUN_AS` | 运行用户 `PUID:PGID` | 群晖、Unraid 的容器界面里看环境变量 |
| `PG_MAJOR` | 正式库的 PostgreSQL 主版本，第 2 步查 | – |
| `SUBNET` | 演练网络的网段 | 与家里的网段或别的 Docker 网络冲突时换一个 `172.31.x.0/24` |
| `WEB_ADDR`、`WEB_PORT` | 第 6 步从浏览器看页面的地址与端口 | 端口被占用就换一个 |
| `EXTERNAL` | 用来证明连不到外网的几个地址 | 不用改 |

再记下下面几项，填进第 12 步的结果表：

```bash
echo "旧版镜像：$(docker inspect -f '{{.Config.Image}}' "$PROD_APP")"
echo "旧版镜像编号：$(docker inspect -f '{{.Image}}' "$PROD_APP")"
echo "端口：$(docker port "$PROD_APP" | tr '\n' ' ')"
echo "重启策略：$(docker inspect -f '{{.HostConfig.RestartPolicy.Name}}' "$PROD_APP")"
echo "停止时限：$(docker inspect -f '{{.Config.StopTimeout}}' "$PROD_APP")"
echo "挂载："; docker inspect -f '{{range .Mounts}}{{println "  " .Source "->" .Destination}}{{end}}' "$PROD_APP"
echo "Docker：$(docker version -f '{{.Server.Version}}')，$(uname -m)"
```

预期输出：

```text
旧版镜像：jxxghp/moviepilot-v3:latest
旧版镜像编号：sha256:f77f04bf9348…
端口：3000/tcp -> 0.0.0.0:13300
重启策略：unless-stopped
停止时限：<nil>
挂载：
   /volume1/My Media -> /media
   /volume1/docker/moviepilot/config -> /config
   /var/run/docker.sock -> /var/run/docker.sock
Docker：29.10.1，x86_64
```

正式切换要改 compose 文件，这里先把它查清（只读，不改）：

```bash
label() { docker inspect -f "{{index .Config.Labels \"com.docker.compose.$1\"}}" "$PROD_APP"; }
C_SERVICE=$(label service)
C_FILES=$(label project.config_files)
echo "compose 项目：$(label project)　MoviePilot 的服务名：$C_SERVICE　目录：$(label project.working_dir)"
echo "compose 文件：$C_FILES"
ls -l "$C_FILES"
docker compose version
echo "同一个项目里的服务："
docker ps -a --filter "label=com.docker.compose.project=$(label project)" --format '  {{.Label "com.docker.compose.service"}}  {{.Image}}'
echo "与切换有关的几种设置（行号与内容）："
grep -nE '^ *(image|build|pull_policy|user|secrets|entrypoint|command|stop_grace_period|restart|env_file|extends) *:' "$C_FILES" \
    | sed -E 's/((command|entrypoint) *:).*/\1 （可能有口令，不显示）/'
echo "自动更新或管理容器的工具："
docker ps --format '{{.Names}}  {{.Image}}' | grep -iE 'watchtower|ouroboros|diun|wud|whats-up|dockcheck|portainer|dockge|komodo|1panel' || echo "没有发现"
```

预期输出：

```text
compose 项目：stack　MoviePilot 的服务名：moviepilot　目录：/volume1/docker/stack
compose 文件：/volume1/docker/stack/mp-stack.yaml
-rw-r--r-- 1 root root 1247 Dec 23 22:54 /volume1/docker/stack/mp-stack.yaml
Docker Compose version v5.8.1
同一个项目里的服务：
moviepilot  jxxghp/moviepilot-v3:latest
postgres  postgres:18
qbittorrent  <某个镜像>
与切换有关的几种设置（行号与内容）：
4:    image: postgres:18
6:    restart: always
19:    image: <某个镜像>
21:    command: （可能有口令，不显示）
25:    image: <用户名>/moviepilot-v3:${MP_TAG}   # 主程序
26:    pull_policy: always
27:    restart: unless-stopped
33:    env_file: moviepilot.env
自动更新或管理容器的工具：
没有发现
```

- 把这一框的输出回传给所有者，发之前看一遍，里面不该有口令。**不要**运行不加参数的 `docker compose config`，它会显示全部口令。
- 项目名是空的、`ls` 说文件不存在、文件有多个（逗号隔开）：不影响演练，照样往下做，但要告诉所有者，正式切换前必须弄清。

- **通过**：`PROD_CONFIG`、`PROD_NET`、`RUN_AS` 都有值；`PROD_CONFIG` 目录里看得到 `app.env`（`ls "$PROD_CONFIG"`）。
- **停下问所有者**：挂载里有 `/run/secrets`（口令放在 Docker Secrets 里，本文没有覆盖）；没有 `/config` 这个挂载。

## 第 2 步　准备脚本、镜像和变量文件

在宿主机上把 `docker/drill/` 里的全部文件放到 `$D/tools/`，然后检查：

```sh
mkdir -p "$D/tools" && ls "$D/tools"
```

应当看到 `compose.py  cutover.sh  directories.sql  drill.py  lib.sh  snapshot.sql  targets.sql  web.conf`（前两个是正式切换用的）。然后：

```bash
. "$D/drill.env"
mkdir -p "$D/secret" "$D/seed" "$D/work" "$D/report" "$D/logs"
chmod 700 "$D/secret" "$D/seed" "$D/logs"
echo r1 > "$D/work/round"
```

下载新版镜像，核对摘要：

```bash
docker pull -q "$NEW_IMAGE"
docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$NEW_IMAGE" | grep -F 'sha256:e6695960ef9ab9343776d17e768c0997bedab0947b22bc3e51ae5e8f4a7831dd' || echo "停：镜像摘要对不上"
```

- **通过**：列出一行以 `@sha256:e6695960…831dd` 结尾的，就是所有者给的那个镜像。
- 「停：镜像摘要对不上」：下载失败、标签写错，或标签被重新推送过。停下问所有者，不要用这个镜像。
- 下载时说 `denied`、`unauthorized`、`not found`：先核对用户名和标签；仓库是私有的，就请所有者自己在这台机器上用 root 运行 `docker login`，口令由所有者输入，不要告诉执行者。

记下两个镜像的编号：

```bash
docker image inspect -f '新版镜像编号：{{.Id}}' "$NEW_IMAGE" | tee "$D/report/images.txt"
docker tag "$(docker inspect -f '{{.Image}}' "$PROD_APP")" "$OLD_IMAGE"
docker image inspect -f '旧版镜像编号：{{.Id}}' "$OLD_IMAGE" | tee -a "$D/report/images.txt"
```

旧版不重新下载，直接用正式容器现在用的那个镜像，另加一个标签 `mpdrill-old:drill`。

接着从正式容器取出它的变量。**里面有口令**，只写进权限 600 的文件，屏幕上只出现变量名：

```bash
(umask 077
docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$PROD_APP" > "$D/secret/prod.env"
docker image inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$OLD_IMAGE" > "$D/secret/image.env")
docker run --rm --network none --entrypoint /opt/venv/bin/python3 -v "$PROD_CONFIG:/prod-config:ro" -v "$D/tools:/tools:ro" \
    -v "$D/secret:/secret" -v "$D/work:/work" "$NEW_IMAGE" -B /tools/drill.py prepare
ls -l "$D/secret"
```

预期输出：

```text
正式库：postgres:5432，库名 moviepilot，用户 moviepilot
运行用户：PUID=1000 PGID=1000
容器里设置过的变量（只列名字）：DB_POSTGRESQL_PORT PGID PROXY_HOST PUID UMASK
固定了 SECRET_KEY：是
total 32
-rw------- 1 root root  39 Dec 23 17:43 admin.txt
-rw------- 1 root root 318 Dec 23 17:43 app.env
…（每个文件都是 -rw-------）
```

它生成了给副本用的 `secret/app.env`：正式容器里自己设置过的变量原样带上，但**数据库地址固定指向副本库**，口令是新生成的；页面端口固定为 3000，
HTTPS 关掉（申请证书要联网，不在演练范围）。

查正式库的版本与大小，算磁盘空间：

```bash
PG_MAJOR=18
PG_MAJOR=$(proddb psql -XAtc "SELECT current_setting('server_version_num')::int / 10000")
sed -i "s/^PG_MAJOR=.*/PG_MAJOR='$PG_MAJOR'/" "$D/drill.env"
docker pull -q "postgres:$PG_MAJOR"
proddb psql -XAt << 'SQL'
SELECT 'PostgreSQL 版本：' || current_setting('server_version');
SELECT '数据库结构版本：' || string_agg(version_num, ',') FROM alembic_version;
SELECT '数据库大小：' || pg_size_pretty(pg_database_size(current_database()));
SELECT '扩展：' || string_agg(extname, ',') FROM pg_extension;
SQL
docker run --rm --network none --entrypoint sh -v "$PROD_CONFIG:/from:ro" "$NEW_IMAGE" -c \
    'du -sm --exclude=/from/logs --exclude=/from/.browser --exclude=/from/.cache --exclude=/from/cache --exclude=/from/temp --exclude=/from/database_backup /from' \
    | awk '{print "要复制的配置：" $1 " MB"}'
df -h "$D"
```

预期输出：

```text
PostgreSQL 版本：18.7 (Debian 18.7-1.pgdg13+5)
数据库结构版本：f3a7c1d9e2b4
数据库大小：76 MB
扩展：plpgsql
要复制的配置：1 MB
Filesystem      Size  Used Avail Use% Mounted on
/dev/vda        252G   30G   40G  43% /
```

- **通过**：
  - 数据库结构版本正好是 `f3a7c1d9e2b4`；
  - 扩展只有 `plpgsql`；
  - `$D` 所在磁盘的剩余空间大于「6 倍数据库大小 + 8 倍配置大小 + 8 GB」（两遍各两份库、一份备份、三份配置，外加数据库自己的日志和镜像）。
- **停下问所有者**：结构版本不同（旧版要先升级）；还有别的扩展；空间不够；主版本不是 16 或 18（新版只在这两个版本上测试过）。

## 第 3 步　制作副本（**先问所有者**）

对正式的影响：`pg_dump` 只读，不锁住日常读写，会多占一会儿磁盘和 CPU；复制配置目录只读。挑一个没有在下载、整理的时候做，
副本里就不会带着没做完的任务。

### 3.1 从正式环境取一次（两遍共用，只做一次）

```bash
umask 077
timed "导出正式库" proddb pg_dump -Fc --no-owner --no-acl > "$D/seed/db.dump"
docker run --rm -i --network none --entrypoint pg_restore "postgres:$PG_MAJOR" -l < "$D/seed/db.dump" | grep -c 'TABLE DATA'
docker run --rm --network none --entrypoint tar -v "$PROD_CONFIG:/from:ro" -v "$D/seed:/seed" "$NEW_IMAGE" -C /from \
    --exclude=./logs --exclude=./.browser --exclude=./.cache --exclude=./cache --exclude=./temp --exclude=./database_backup \
    -czf /seed/config.tar.gz .
echo "tar 退出码 $?"
umask 022
chmod 600 "$D/seed/"*
ls -lh "$D/seed"
```

没有复制的：日志、浏览器内核、各种缓存、临时文件、旧备份。

预期输出：

```text
r1	导出正式库	1 秒	退出码 0
45
tar 退出码 0
total 2.2M
-rw------- 1 root root  364 Dec 23 17:43 config.tar.gz
-rw------- 1 root root 2.2M Dec 23 17:43 db.dump
```

- **通过**：`TABLE DATA` 的条数是 45 左右；`tar` 退出码是 0 或 1（1 表示复制时有文件正好在变，不要紧）；两个文件都不是 0 字节。

列出要用空目录代替的挂载：

```bash
docker inspect -f '{{range .Mounts}}{{println .Destination}}{{end}}' "$PROD_APP" \
    | grep '^/' | grep -vE '^/(config|etc|run|var/run|moviepilot|app|public|tmp|proc|sys)(/|$)' > "$D/work/mounts.txt"
cat "$D/work/mounts.txt"
```

- **通过**：列出的正好是媒体目录和下载目录，没有 `docker.sock`。多了少了就用文本编辑器改 `$D/work/mounts.txt`，每行一个容器里的路径。

### 3.2 建网络（两遍共用，只做一次）

```bash
docker network create --internal --subnet "$SUBNET" --gateway "${SUBNET%.*}.1" -o com.docker.network.bridge.name=mpdrill0 \
    -o com.docker.network.bridge.inhibit_ipv4=true "$NET"
```

`--internal`：没有通往外面的路。`inhibit_ipv4`：不给宿主机在这个网络里分配地址，否则容器能连到宿主机上所有对外监听的端口（下载器、正式库、NAS 管理页面）。

### 3.3 从种子还原出副本（每一遍都做）

```bash
start_pg
timed "还原副本库" copydb pg_restore --exit-on-error --no-owner --no-acl -d "$(sed -n 's/^PGDATABASE=//p' "$D/secret/copy-db.env")" < "$D/seed/db.dump"
restore_config
make_admin
snap 0-seed
head -3 "$D/report/$ROUND-db-0-seed.txt"
copydb psql -XAtc "SELECT '副本库大小：' || pg_size_pretty(pg_database_size(current_database()))"
du -sh "$R/pg"
```

- `restore_config` 会把副本 `app.env` 里的 `DB_POSTGRESQL_` 各行删掉。这样万一哪次启动漏了变量，它也不知道正式库在哪。
- `make_admin` 只在副本库里加一个临时管理员 `mpdrill-admin`，后面的脚本用它登录，不需要知道原来用户的口令。

预期输出：

```text
副本库已就绪
r1	还原副本库	3 秒	退出码 0
配置副本与空的媒体目录已就绪
已在副本库里建立临时管理员
已记录 report/r1-db-0-seed.txt
库版本 f3a7c1d9e2b4
表 alembic_version 1 b5789ee4857c
表 channelauthorization 0 -
副本库大小：70 MB
174M	/volume1/docker/mpdrill/r1/pg
```

- **通过**：没有报错，「副本库已就绪」「配置副本与空的媒体目录已就绪」「已在副本库里建立临时管理员」「已记录」四条都出现，还原副本库的退出码是 0。

## 第 4 步　隔离确认（硬关口）

这一步没有通过，就不能启动任何一版 MoviePilot：副本里有真实的站点 Cookie、下载器口令和消息渠道的密钥，连得出去就会真的签到、下载、发消息。

做法：列出要防的地址；先在正式网络里逐个连一遍，证明平时连得上、地址没写错；再在演练网络里用一次性容器逐个连，必须全部连不上。
只建立 TCP 连接就断开，不登录、不发数据。

```bash
copydb psql -XAt < "$D/tools/targets.sql" | tool targets
TOOL_NET=host tool host
TOOL_NET="$PROD_NET" tool outside
: > "$D/work/isolated"
tool inside && docker network inspect -f '{{.Id}}' "$NET" > "$D/work/isolated"
[ -s "$D/work/isolated" ] && echo "可以继续" || echo "停：不能启动"
docker network inspect -f 'internal={{.Internal}} 容器：{{range .Containers}}{{.Name}} {{end}}' "$NET"
```

预期输出：

```text
目标清单 6 项：
  外网  www.baidu.com  www.baidu.com  443
  外网  github.com  github.com  443
  正式库  正式库  postgres  5432
  代理  代理  10.77.0.1  7890
  下载器  qb  qbittorrent  8080
  媒体服务器  家里  10.77.0.1  18096
宿主机有 3 个地址、4 个对外监听的端口，共 12 项
对照（在宿主机上）：
  外网  www.baidu.com  443  通
  外网  github.com  443  通
对照（在正式网络里）：
  正式库  正式库  5432  通
  代理  代理  7890  不通（Connection refused）
  下载器  qb  8080  通
  媒体服务器  家里  18096  通
对照通过：这些地址平时连得上
在演练网络里：
  外网：试了 4 项，连得上 0 项，原因 不通（Network is unreachable）、不通（Temporary failure in name resolution）
  正式库：试了 2 项，连得上 0 项，原因 不通（Network is unreachable）、不通（Temporary failure in name resolution）
  代理：试了 1 项，连得上 0 项，原因 不通（Network is unreachable）
  下载器：试了 2 项，连得上 0 项，原因 不通（Network is unreachable）、不通（Temporary failure in name resolution）
  媒体服务器：试了 1 项，连得上 0 项，原因 不通（Network is unreachable）
  宿主机：试了 12 项，连得上 0 项，原因 不通（Network is unreachable）
  网关：试了 9 项，连得上 0 项，原因 不通（TimeoutError）
  外部域名：解析不出
隔离确认通过
可以继续
internal=true 容器：mpdrill-pg
```

（合成数据实测时，外网换成了另外两个地址，形式相同。）

- **通过**：最后出现「隔离确认通过」和「可以继续」；目标清单里看得到正式库、每一个启用的下载器和媒体服务器；`internal=true`，容器只有 `mpdrill-pg`。
- 「代理」和个别外网地址在对照里不通没有关系；正式库、下载器、媒体服务器必须通。
- **对照里连不上**（「停：对照里连不上……」）：地址写错，或那台服务没开。弄清后重跑。没有对照，「连不上」不能说明问题。
- **隔离不成立**（列出了连得上的地址）：停下，把输出发给所有者。常见的是「网关」或「宿主机」连得上，说明 Docker 太旧，不认识 `inhibit_ipv4`。
  处理办法是在宿主机防火墙上挡住这个网桥（**先问所有者**），然后从头重跑本步：

  ```sh
  iptables -I INPUT -i mpdrill0 -j DROP
  ```

  实测：建网络时去掉 `inhibit_ipv4`，会列出「网关 端口 18096 172.31.250.1:18096」这样的行（宿主机上的 Emby）；加上这条规则后重跑就通过。
  收尾时用 `iptables -D INPUT -i mpdrill0 -j DROP` 去掉。

以后每次起 MoviePilot，脚本都会核对这个网络没有被换过；网络重建过就拒绝启动，要重做本步。

## 第 5 步　旧版在副本上启动，记录基线

```bash
start_app old
copydb psql -XAtc "SELECT '副本库的连接来自：' || string_agg(DISTINCT host(client_addr), ' ') FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()"
docker inspect -f '旧版容器的地址：{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$APP"
proddb psql -XAtc "SELECT '正式库的连接来自：' || string_agg(DISTINCT coalesce(host(client_addr), '本机'), ' ') FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()"
```

预期输出：

```text
r1	启动旧版到就绪	21 秒	退出码 0
副本库的连接来自：172.31.250.3
旧版容器的地址：172.31.250.3
正式库的连接来自：10.77.0.4
```

- **通过**：副本库的连接来自旧版容器的地址；正式库的连接里**没有** `SUBNET` 网段（`172.31.250.`）的地址。不符合就立刻 `docker stop "$APP"`，停下。
- 旧版启动慢一些是正常的：它启动时会去下载浏览器内核和插件，断网时要等它们失败。插件市场装的插件在副本里不会恢复，页面上看不到，也正常。

记录页面数据和内存，然后停掉：

```bash
sleep 60
pages 1-old
memory "旧版"
stop_app
snap 1-old
compare db 0-seed 1-old
```

预期输出：

```text
用户 3 301901df405a
站点 2 b05a89042a0f
订阅 2 bc955b1d8e30
…
整理历史总数 60062
失败的整理总数 6006
r1 旧版：334.9MiB / 15.71GiB
  329 MB  MoviePilot
  33 MB  /usr/bin/python3 /usr/bin/supervisord -n -c /etc/supervisor/
  …
r1	停止	3 秒	退出码 0
容器退出码 0
已记录 report/r1-db-1-old.txt
18c18
< 表 message 61 ca570539c02d
---
> 表 message 62 96ff0e375bad
```

每行是「名称 条数 摘要」；摘要相同，内容就相同。用户比正式的多一个，是临时管理员。

- **通过**：各页的条数与你平时在页面上看到的差不多；停止的退出码是 0。
- 最后列出的是旧版自己启动一次改动的表（`<` 是之前，`>` 是之后），留作对照。

## 第 6 步　切到新版

### 6.1 备份

```bash
timed "备份副本库" copydb pg_dump -Fc --no-owner --no-acl > "$R/before/db.dump"
docker run --rm -i --network none --entrypoint pg_restore "postgres:$PG_MAJOR" -l < "$R/before/db.dump" | grep -c 'TABLE DATA'
cp -a "$R/config" "$R/before/config"
ls -lh "$R/before"
```

- **通过**：`TABLE DATA` 的条数与第 3 步相同；`db.dump` 不是 0 字节。

### 6.2 切换前检查

```bash
timed "切换前检查" precheck
```

预期输出：

```text
2. 【通过】数据库
   连接目标：mpdrill-pg:5432，库名 moviepilot
   - [说明] PostgreSQL 主版本：18
   - [说明] 44 张业务表都在
   - [说明] 44 张业务表的 714 列都在，类型和可空性都对
   - [说明] 官方版没有表 transferaiqueue、列 mcpapikey.operations，Rust 版第一次启动时会自动补上；只增加，不改动已有的表和数据

3. 【需处理】任务队列是否排空
   整理 0 条未完成，下载确认 0 条未完成，订阅搜索 0 条未完成，后台消息 1 条未完成
   - [需处理] 后台消息队列有 1 条多次失败，已经放弃（状态 dead）
   …
8. 【需处理】已经去掉的功能
   - [需处理] 用到了官方版的音乐功能（音乐订阅 1 条、音乐目录 0 条），Rust 版不处理音乐
   - [需处理] Rust 版没有插件市场，也不能安装插件，这些插件切换后不可用：RemovedPlugin
   …
9. 【通过】目录与磁盘空间
   查了 9 个目录，按当前用户（编号 1000）的权限判断，没有试着写入

结论：有 2 处需处理、0 处请人工看一眼。…
退出码 1
r1	切换前检查	0 秒	退出码 0
```

- **通过**：「退出码」是 0 或 1，没有「无法判断」。（最后一行计时里的退出码不用看。）
- 退出码 1：把「需处理」和「请人工看一眼」的逐条记下来，回传给所有者（各项含义见 [`precheck.md`](precheck.md)）。队列没排空不挡演练；
  识别词、规则、模板的问题要在正式切换前到**正式的**旧版里改好，由所有者决定。
- 第 8 项可能多出下面两条「请人工看一眼」，不挡演练，记下来回传；没有这样的站点或账号就不会出现：

  ```text
     - [请人工看一眼] 这些站点开着浏览器仿真，却没有填 FLARESOLVERR_URL：「某站」。Rust 版没有内置浏览器，只能用 FlareSolverr 打开它们，没有时测试站点、签到和生成 RSS 都会失败
     - [请人工看一眼] 站点自动更新（SiteRefresh）启用着，填了 2 行账号。Rust 版没有这个功能，切换后不会再自动登录换 Cookie
  ```
- 退出码 2，或数据库一项没有通过：停下，把输出发给所有者。

### 6.3 起新版

```bash
start_app new
sleep 5
snap 2-new
compare db 1-old 2-new
pages 2-new
compare pages 1-old 2-new
```

预期输出：

```text
r1	启动新版到就绪	1 秒	退出码 0
已记录 report/r1-db-2-new.txt
1a2
> 表 _sqlx_migrations 2 155647fef651
18c19
< 表 message 62 96ff0e375bad
---
> 表 message 63 a0bf3c8b6a02
37a39
> 表 transferaiqueue 0 -
用户 3 301901df405a
…
整理历史总数 60062
失败的整理总数 6006
两次完全相同
```

- **通过**：
  - 新增两张表：`_sqlx_migrations` 2 行，`transferaiqueue` 0 行；
  - `user`、`site`、`subscribe`、`subscribehistory`、`transferhistory`、`downloadhistory`、`plugindata` 的行数没有变；
  - 页面的比较是「两次完全相同」。
- 其他表有变化时，把上面的输出原样记进结果表。

### 6.4 自检与内存

```bash
docker exec "$APP" moviepilot doctor | tee "$D/report/$ROUND-doctor.txt"
sleep 60
memory "新版"
```

预期输出（结尾部分）：

```text
汇总: total=14 error=0 warn=2 advisory=2 fixed=0
r1 新版：67.2MiB / 15.71GiB
  58 MB  /opt/venv/bin/python3 -I /config/temp/sitebridge/sitebridge_
  55 MB  /app/moviepilot
  9 MB  nginx: master process /usr/sbin/nginx -g daemon off;
  …
```

- **通过**：`error=0`。「最近日志存在错误线索」是断网的报错，对照文末的表看。
- `/app/moviepilot` 是主程序，`sitebridge` 是辅助进程。

### 6.5 从浏览器看一眼（请所有者来做）

演练网络不能映射端口，所以另起一个只做转发的小容器 `mpdrill-web`：它一头接演练网络，一头接宿主机，只把请求转给副本的页面。
副本里的程序只能连到它的 3000 端口，而那个端口只会转回副本自己，出不去。

```bash
docker network create mpdrill-out
docker run -d --name mpdrill-web --network mpdrill-out -p "$WEB_ADDR:$WEB_PORT:3000" --sysctl net.ipv4.ip_forward=0 --no-healthcheck \
    -v "$D/tools/web.conf:/etc/nginx/web.conf:ro" --entrypoint nginx "$NEW_IMAGE" -g 'daemon off;' -c /etc/nginx/web.conf
docker network connect "$NET" mpdrill-web
sleep 2
curl -s -o /dev/null -w '页面返回 %{http_code}\n' "http://$WEB_ADDR:$WEB_PORT/"
tool inside
```

- **通过**：「页面返回 200」，并且再次出现「隔离确认通过」。没有通过就 `docker rm -f mpdrill-web`，跳过本小节，后面照常做。
- 在宿主机上打开 `http://127.0.0.1:13000`。从别的电脑看，先在那台电脑上运行 `ssh -L 13000:127.0.0.1:13000 <用户>@<宿主机>`，再打开同一个地址。
- **一定用浏览器的无痕窗口**：同一个主机名下不同端口共用 Cookie，用普通窗口会把正式页面的登录顶掉。
- 所有者用**原来的账号和口令**登录，看仪表盘、订阅、整理历史、站点、设置几页，内容应与正式的一致。海报由你的浏览器直接去外网取，能显示不代表副本连得出去。
- 口令由所有者自己在浏览器里输入，不要告诉执行者。

## 第 7 步　在新版上做几项会写库的操作

```bash
tool write
tool verify
memory "新版写入后"
```

预期输出：

```text
新增用户 mpdrill-user
识别词从 2 条加到 3 条
设置：备份保留天数从 30 改成 31
站点 1：超时改成 16 秒
删除一条整理历史（编号 61），还剩 60061 条
暂停订阅 1
手动备份 moviepilot_v3.3.0_postgresql_20261225_072747.dump
通过  识别词
通过  备份保留天数
通过  备份在列表里
通过  站点的超时
通过  删掉的整理历史没有回来
通过  订阅仍是暂停
通过  备份校验
通过  新用户能登录
r1 新版写入后：71.86MiB / 15.71GiB
```

- **通过**：`verify` 全部是「通过」。
- 出现「停：」：记下是哪一项、返回了什么，发给所有者；不要重复运行 `tool write`（用户已经建过，会报错）。

## 第 8 步　重启与停止

先像在页面上点「重启」一样重启，再整个停掉、重新启动：

```bash
tool restart
sleep 3
timed "网页重启 3 秒后到就绪" wait_ready
docker logs "$APP" 2>&1 | grep 按请求重新启动
tool verify
timed "停止" quiet docker stop -t 180 "$APP"
docker inspect -f '停止时的退出码 {{.State.ExitCode}}' "$APP"
docker start "$APP" > /dev/null
timed "再次启动到就绪" wait_ready
tool verify | grep -c 通过
```

预期输出：

```text
已受理重启
r1	网页重启 3 秒后到就绪	0 秒	退出码 0
[INFO] 按请求重新启动
通过  识别词
…
r1	停止	7 秒	退出码 0
停止时的退出码 0
r1	再次启动到就绪	1 秒	退出码 0
8
```

- **通过**：出现「按请求重新启动」；停止的退出码 0；第一次 `verify` 全部通过，最后一行的条数与第 7 步 `verify` 的条数相同（这里是 8）。

## 第 9 步　换回旧版

先停新版，再起旧版，数据库不还原：

```bash
stop_app
snap 3-new-stopped
start_app old
tool verify
pages 4-back
compare pages 1-old 4-back
```

预期输出：

```text
r1	停止	0 秒	退出码 0
容器退出码 0
已记录 report/r1-db-3-new-stopped.txt
r1	启动旧版到就绪	23 秒	退出码 0
通过  识别词
…（8 项都通过）
1c1
< 用户 3 301901df405a
---
> 用户 4 bc473c6cb79d
…
14c14
< 整理历史总数 60062
---
> 整理历史总数 60061
```

- **通过**：
  - 旧版正常启动；`verify` 全部通过，说明新版写的用户、设置、站点、识别词、历史、订阅、备份，旧版都读得出，新建的用户在旧版里能登录；
  - `compare` 只列出第 7 步改过的几项（用户、最近的整理历史、整理历史总数、订阅、识别词）。
- 起了 `mpdrill-web` 的话，请所有者刷新页面，用原来的账号再登录一次旧版。
- 起不来或读不出：停下，把 `docker logs "$APP" 2>&1 | tail -50` 看过、确认没有口令之后发给所有者。

## 第 10 步　再切到新版，然后演练「还原到切换前」

```bash
stop_app
start_app new
tool verify
pages 5-again
compare pages 4-back 5-again
stop_app
```

- **通过**：`verify` 全部通过；`compare` 是「两次完全相同」。

最后演练另一种退回：数据库与配置都回到切换前的样子。原来的库不删，只改名留着。

```bash
DB=$(sed -n 's/^PGDATABASE=//p' "$D/secret/copy-db.env")
copydb psql -Xq -v ON_ERROR_STOP=1 -v db="$DB" -v kept="${DB}_rs" -d postgres << 'SQL'
ALTER DATABASE :"db" RENAME TO :"kept";
CREATE DATABASE :"db";
SQL
timed "还原到切换前" copydb pg_restore --exit-on-error --no-owner --no-acl -d "$DB" < "$R/before/db.dump"
mv "$R/config" "$R/config-rs"
cp -a "$R/before/config" "$R/config"
snap 6-restored
compare db 1-old 6-restored
start_app old
pages 6-restored
compare pages 1-old 6-restored
stop_app
```

预期输出：

```text
r1	还原到切换前	2 秒	退出码 0
已记录 report/r1-db-6-restored.txt
两次完全相同
r1	启动旧版到就绪	22 秒	退出码 0
…
两次完全相同
r1	停止	3 秒	退出码 0
容器退出码 0
```

- **通过**：两次 `compare` 都是「两次完全相同」。

## 第 11 步　从头再来一遍

副本库、配置都从第 3.1 步取的种子重新还原，放在新的子目录 `r2` 里；第一遍的留着不删。

```bash
docker rm -f -v "$APP" "$PG" 2> /dev/null
echo r2 > "$D/work/round"
. "$D/drill.env"
echo "第二遍的目录：$R"
```

然后从 **3.3** 起，把 3.3、第 4 步到第 10 步按原样再做一遍。6.5 里的 `mpdrill-web` 已经在运行，第二遍跳过建立它的命令框，直接刷新页面。

## 第 12 步　填结果，回传

```bash
grep -h '' "$D/report/images.txt" "$D/report/times.txt" "$D/report/memory.txt"
ls "$D/report"
grep -rnEi 'cookie=|passkey=|token=|password|secret_key=' "$D/report" | cut -c1-160
```

最后一条是帮你找口令的，应当什么都不列出；列出了就把那几行删掉再回传。

把 `report/` 里的文件和下面这张表发给所有者。**只发 `report/`，不发 `secret/`、`seed/`、`logs/`、`r1/`、`r2/`。**

回传前自己看一遍：`*-precheck.txt` 有订阅名称、规则片段、目录和数据库地址，`*-doctor.txt` 有日志片段与内网地址，可能带隐私；
`*-db-*.txt`、`*-pages-*.txt` 只有条数和摘要。

| 项目 | 第一遍 | 第二遍 |
|---|---|---|
| 宿主机系统、CPU 架构、内存、Docker 版本 | | – |
| 旧版镜像与标签 | | – |
| 新版镜像标签与编号 | | – |
| compose 项目名、文件路径、MoviePilot 的服务名 | | – |
| compose 文件里除 MoviePilot 外还有哪些服务（数据库在不在里面） | | – |
| MoviePilot 有没有写 `pull_policy`、`user:`、`build:`；有没有自动更新工具 | | – |
| PostgreSQL 版本、数据库大小、整理历史条数 | | – |
| 隔离确认（通过／加了防火墙规则后通过） | | |
| 导出正式库（秒） | | – |
| 旧版启动到就绪（秒）、停止（秒）、退出码 | | |
| 备份副本库（秒）、备份大小 | | |
| `precheck` 退出码、「需处理」几条、「请人工看一眼」几条 | | |
| 新版启动到就绪（秒） | | |
| 停机到可用：停旧版＋备份＋`precheck`＋起新版（秒） | | |
| 切换后除 `_sqlx_migrations`、`transferaiqueue` 外有变化的表 | | |
| `doctor` 的汇总行 | | |
| 所有者用原账号从浏览器登录新版 | | |
| 写库操作 `verify`：新版 | | |
| 网页重启、再次启动是否正常；停止（秒）、退出码 | | |
| 换回旧版：启动（秒）、`verify` | | |
| 所有者用原账号从浏览器登录旧版 | | |
| 再切到新版：`verify` | | |
| 还原到切换前（秒）、`compare` | | |
| 内存：旧版 / 新版（主程序、辅助进程） | | |
| 不符合预期的地方 | | |

合成数据跑出来的结果（4 核、15 GB 内存的云主机，Docker 29.10.1，PostgreSQL 18，库 76 MB，整理历史约 6 万条），供对照：

| 项目 | 第一遍 | 第二遍 |
|---|---|---|
| 旧版启动到就绪、停止 | 21 秒、3 秒 | 23 秒、3 秒 |
| 备份副本库 | 1 秒，786 KB | 相同 |
| `precheck` | 退出码 1，2 处需处理（音乐订阅和一个插件，合成数据故意留的）；第 2 项数据库通过 | 相同 |
| 新版启动到就绪 | 1 秒 | 不到 1 秒 |
| 停旧版＋备份＋`precheck`＋起新版 | 约 4 秒 | 约 5 秒 |
| 除 `_sqlx_migrations`、`transferaiqueue` 外有变化的表 | `message` 多一条（断网时的认证提示） | 相同 |
| `doctor` | `error=0 warn=2` | 相同 |
| 写库操作：新版、换回旧版、再切到新版 | 各 8 项全部通过 | 相同 |
| 换回旧版启动 | 23 秒 | 28 秒 |
| 还原到切换前 | 2 秒，与切换前完全相同 | 相同 |
| 内存：旧版 | 335 MB | 334 MB |
| 内存：新版（主程序约 55，辅助进程约 58，两者有共用的部分） | 67 MB，写入后 72 MB | 62 MB，写入后 64 MB |

旧版用的是官方镜像 `jxxghp/moviepilot-v3`（v3.3.9），数据库按正式库的真实结构（`f3a7c1d9e2b4`）建，数据是合成的。跑的机器没有 IPv6，旧版的 nginx 因此起不来，只为这一点去掉了它监听 IPv6 的一行；一般的机器不用改。

## 第 13 步　收尾（**先问所有者**）

所有者看过结果、说可以清理之后再做。先看清要删的是什么：

```bash
cp -r "$D/report" "$(dirname "$D")/mpdrill-report"
docker ps -a --filter name='^mpdrill-' --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
docker network ls --filter name='^mpdrill-' --format '{{.Name}}'
ls "$D"
```

- **通过**：容器只有 `mpdrill-app`、`mpdrill-pg`、`mpdrill-web` 之中的几个；网络只有 `mpdrill-net`、`mpdrill-out`；目录里是
  `drill.env  logs  r1  r2  report  secret  seed  tools  work`。有别的就停下。

再删。只写死名字，不用通配符：

```bash
docker rm -f -v mpdrill-app mpdrill-web mpdrill-pg
docker network rm mpdrill-net mpdrill-out
docker rmi mpdrill-old:drill
docker ps --format '{{.Names}}\t{{.Status}}'
```

- 「No such container」不要紧。`docker rmi` 只去掉演练加的标签，正式容器用的镜像还在；最后一条应当看到正式的容器照常在运行。
- 第 4 步加过防火墙规则的：`iptables -D INPUT -i mpdrill0 -j DROP`。

最后删演练目录。里面有正式库的完整副本和口令，**不要留着**，也不要拷到别处。先看一眼路径，确认以 `/mpdrill` 结尾：

```sh
echo "$D"
rm -r /volume1/docker/mpdrill
```

第二行的路径**照着第一行的输出亲手填**，不要写成变量：变量是空的时候会删错地方。不放心就在文件管理器里删这个目录。
新版镜像留着，正式切换还要用。

## 断网时哪些报错正常

副本连不出去，日志里一定有很多报错。

正常，不用管：

| 日志里的样子 | 原因 |
|---|---|
| `qbittorrent 登录失败`、`Users 未获取到返回数据`、`System/Info 未获取到返回数据` | 连不到下载器、Emby |
| `Telegram API … 请求失败`、`消息拉取失败，将自动重试`、`发送文本消息失败`、`通知发送未确认` | 连不到消息渠道 |
| `用户未认证，无法使用站点功能`、`用户认证失败` | 站点认证要联网 |
| `无法连接TheMovieDb`、`未识别到媒体信息` | 连不到 TMDB |
| `插件仓库未取得任何索引`、`CloakBrowser 浏览器内核安装失败`、`检查站点资源更新失败` | 旧版启动时要下载这些 |
| `待整理文件已不存在，注销登记` | 媒体目录是空的；只改副本库 |
| `Network is unreachable`、`Temporary failure in name resolution`、`error sending request` | 断网的原话 |
| 第 8 步停止要多等几秒 | 正在重试发消息 |

不正常，要停下：

| 样子 | 说明 |
|---|---|
| 下载器、Emby、Telegram 显示**连接成功**，手机收到了消息 | 隔离失效：马上 `docker stop mpdrill-app` |
| `数据库版本`、`alembic`、`migrat` 有关的报错，`relation … does not exist`、`column … does not exist` | 数据库结构对不上 |
| `password authentication failed`、连不上 `mpdrill-pg` | 副本库没起来，或变量文件不对 |
| `Permission denied`、`Read-only file system`、`No space left on device` | 目录权限或磁盘 |
| `panicked at`、容器自己退出、反复重启 | 程序出错 |

## 演练证明不了的

副本连不出去，下面这些留给正式切换（#112，见 [`cutover.md`](cutover.md)），由所有者当场确认：

- 真实的站点认证；在用站点的搜索、下载、签到，是否要重新登录；
- qBittorrent 的连接、下载、完成后的整理（硬链接、权限、剩余空间）；
- 消息的收与发；
- Emby 的媒体库、图片与播放链接；
- TMDB 识别与刮削；用 FlareSolverr 打开的站点；
- HTTPS 证书；旧版从插件市场装的插件；
- 旧版放浏览器内核的 `.browser`：副本里不复制它，演练看不到新版会不会动它（用合成数据在切换流程里验过，权限、所有者、时间与内容都不变）；
- 真实负载下长时间运行的内存。
