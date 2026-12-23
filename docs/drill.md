# 生产库副本演练操作文档（#111）

把正在用的 MoviePilot（Python 版，下称旧版）的数据库和配置**复制一份**，在与外界隔开的网络里换成 Rust 版（下称新版），再换回来，连做两遍。
要回答三个问题：数据对不对、要停多久、能不能退回去。正式的 MoviePilot 全程照常运行，不停、不改。

## 开始之前

- **在哪做**：全部在运行正式 MoviePilot 的那台机器上（下称宿主机）的命令行里，用 root。不是 root 就先运行 `sudo -i`。
- **要多久**：@@TOTAL@@
- **怎样做**：从上到下，一次复制一个命令框。每步都有「通过」标准；不符合就停在那一步，把屏幕上的内容发给所有者，不要跳过，不要自己想办法绕过去。
- **谁拍板**：所有者。标了「**先问所有者**」的步骤，得到明确同意才能做。
- 换了一个命令行窗口，或断线重连后，先重新运行第 1 步的第一个命令框（三个变量），再运行 `. "$D/drill.env"`。
- 文中的「预期输出」是用**合成数据**实际跑出来的，数字、名称会与你的不同，看的是形式和结论。

要准备的：

| 东西 | 从哪来 |
|---|---|
| 新版镜像名与标签 | 所有者给。必须是「版本号-提交短号」形式的标签（如 `0.1.0-abcdef0`），不用会变的 `beta`；**正式切换要用同一个标签** |
| 演练脚本 | 本仓库的 `docker/drill/` 目录，所有者给 |
| 能联网的宿主机 | 要下载新版镜像（压缩后约 330 MB）与一次性 PostgreSQL 镜像 |
| 所有者在场一次 | 第 6 步用原来的账号从浏览器登录 |

### 禁止

1. 不停止、不重启、不修改正式的 MoviePilot、数据库、下载器、Emby。
2. 对正式库只运行本文写好的 `pg_dump` 和查询。
3. 不删除任何备份。第 13 步之前什么都不删；第 13 步只删演练自己建的、名字带 `mpdrill` 的东西。
4. 不把口令、Cookie、Token 和 `secret/`、`seed/`、`logs/` 目录里的任何内容发到对话、截图里。
5. 第 4 步的隔离确认没有通过之前，不启动任何一版 MoviePilot。
6. 不把演练的容器接到别的网络（第 6 步的页面代理除外），不挂载真实的媒体目录、下载目录和 `docker.sock`。
7. 不让两个版本同时连同一个库。
8. 不在前端仓库 `MoviePilot-Frontend` 运行发布：会覆盖 v3.3.1，旧版镜像按这个版本号下载它。

## 第 1 步　填写本机信息

先找到正式 MoviePilot 的容器名：

```sh
docker ps --format 'table {{.Names}}\t{{.Image}}\t{{.Ports}}'
```

把下面三行改成自己的，再运行。`D` 是演练目录，要在剩余空间够的磁盘上，**必须以 `/mpdrill` 结尾**，不能放在正式的配置目录里面。

```bash
PROD_APP=moviepilot-v3
D=/volume1/docker/mpdrill
NEW_IMAGE='<Docker Hub 用户名>/moviepilot-rs:<版本标签>'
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

@@OUT:env@@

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
echo "compose 文件（空的就不是 compose 启动的）：$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project.config_files"}}' "$PROD_APP")"
echo "挂载："; docker inspect -f '{{range .Mounts}}{{println "  " .Source "->" .Destination}}{{end}}' "$PROD_APP"
echo "Docker：$(docker version -f '{{.Server.Version}}')，$(uname -m)"
```

预期输出：

@@OUT:info@@

- **通过**：`PROD_CONFIG`、`PROD_NET`、`RUN_AS` 都有值；`PROD_CONFIG` 目录里看得到 `app.env`（`ls "$PROD_CONFIG"`）。
- **停下问所有者**：挂载里有 `/run/secrets`（口令放在 Docker Secrets 里，本文没有覆盖）；没有 `/config` 这个挂载。

## 第 2 步　准备脚本、镜像和变量文件

在宿主机上把 `docker/drill/` 里的全部文件放到 `$D/tools/`，然后检查：

```sh
mkdir -p "$D/tools" && ls "$D/tools"
```

应当看到 `directories.sql  drill.py  lib.sh  snapshot.sql  targets.sql  web.conf`。然后：

```bash
. "$D/drill.env"
mkdir -p "$D/secret" "$D/seed" "$D/work" "$D/report" "$D/logs"
chmod 700 "$D/secret" "$D/seed" "$D/logs"
echo r1 > "$D/work/round"
docker pull -q "$NEW_IMAGE"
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

@@OUT:prepare@@

它生成了给副本用的 `secret/app.env`：正式容器里自己设置过的变量原样带上，但**数据库地址固定指向副本库**，口令是新生成的；页面端口固定为 3000，
HTTPS 关掉（申请证书要联网，不在演练范围），新版启动时不下载浏览器内核。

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

@@OUT:size@@

- **通过**：
  - 数据库结构版本正好是 `29ece6065139`；
  - 扩展只有 `plpgsql`；
  - `$D` 所在磁盘的剩余空间大于「10 倍数据库大小 + 6 倍配置大小 + 5 GB」（两遍各一份库、两份备份、两份配置，外加镜像）。
- **停下问所有者**：结构版本不同（旧版要先升级）；还有别的扩展；空间不够；主版本不是 16 或 18（新版只在这两个版本上测试过）。

## 第 3 步　制作副本（**先问所有者**）

对正式的影响：`pg_dump` 只读，不锁住日常读写，会多占一会儿磁盘和 CPU；复制配置目录只读。挑一个没有在下载、整理的时候做，
副本里就不会带着没做完的任务。

### 3.1 从正式环境取一次（两遍共用，只做一次）

```bash
umask 077
timed "导出正式库" proddb pg_dump -Fc --no-owner --no-acl > "$D/seed/db.dump"
cat "$D/report/times.txt"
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

@@OUT:seed@@

- **通过**：`TABLE DATA` 的条数是 @@TABLES@@ 左右；`tar` 退出码是 0 或 1（1 表示复制时有文件正好在变，不要紧）；两个文件都不是 0 字节。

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
head -5 "$D/report/$ROUND-db-0-seed.txt"
du -sh "$R/pg"
```

- `restore_config` 会把副本 `app.env` 里的 `DB_POSTGRESQL_` 各行删掉。这样万一哪次启动漏了变量，它也不知道正式库在哪。
- `make_admin` 只在副本库里加一个临时管理员 `mpdrill-admin`，后面的脚本用它登录，不需要知道原来用户的口令。

预期输出：

@@OUT:restore@@

- **通过**：没有报错，四条「已…」都出现。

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

@@OUT:isolation@@

- **通过**：最后出现「隔离确认通过」和「可以继续」；目标清单里看得到正式库、每一个启用的下载器和媒体服务器；`internal=true`，容器只有 `mpdrill-pg`。
- **对照里连不上**（「停：对照里连不上……」）：地址写错，或那台服务没开。弄清后重跑。没有对照，「连不上」不能说明问题。
- **隔离不成立**（列出了连得上的地址）：停下，把输出发给所有者。常见的是「网关」或「宿主机」连得上，说明 Docker 太旧，不认识 `inhibit_ipv4`。
  处理办法是在宿主机防火墙上挡住这个网桥（**先问所有者**），然后从头重跑本步：

  ```sh
  iptables -I INPUT -i mpdrill0 -j DROP
  ```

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

@@OUT:old@@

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

@@OUT:baseline@@

- **通过**：各页的条数与你平时在页面上看到的差不多；停止的退出码是 0。
- 最后列出的是旧版自己启动一次改动的表（`<` 是之前，`>` 是之后），留作对照。

## 第 6 步　切到新版

### 6.1 备份

```bash
timed "备份副本库" copydb pg_dump -Fc --no-owner --no-acl > "$R/before/db.dump"
tail -1 "$R/before/db.dump" > /dev/null && tail -n 1 "$D/report/times.txt"
docker run --rm -i --network none --entrypoint pg_restore "postgres:$PG_MAJOR" -l < "$R/before/db.dump" | grep -c 'TABLE DATA'
cp -a "$R/config" "$R/before/config"
ls -lh "$R/before"
```

- **通过**：`TABLE DATA` 的条数与第 3 步相同；`db.dump` 不是 0 字节。

### 6.2 切换前检查

```bash
precheck
```

预期输出：

@@OUT:precheck@@

- **通过**：退出码是 0 或 1，没有「无法判断」。
- 退出码 1：把「需处理」和「请人工看一眼」的逐条记下来，回传给所有者（各项含义见 [`precheck.md`](precheck.md)）。队列没排空不挡演练；
  识别词、规则、模板的问题要在正式切换前到**正式的**旧版里改好，由所有者决定。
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

@@OUT:new@@

- **通过**：
  - 新增一张 `_sqlx_migrations`，1 行；
  - `user`、`site`、`subscribe`、`subscribehistory`、`transferhistory`、`downloadhistory`、`plugindata` 的行数没有变；
  - 各页面的条数与旧版的基线相同。
- 其他表有变化时，把上面的输出原样记进结果表。

### 6.4 自检与内存

```bash
docker exec "$APP" moviepilot doctor | tee "$D/report/$ROUND-doctor.txt"
sleep 60
memory "新版"
```

## 第 7 步　在新版上做几项会写库的操作

```bash
tool write
tool verify
```

## 第 8 步　重启与停止

## 第 9 步　换回旧版

## 第 10 步　再切到新版

## 第 11 步　从头再来一遍

## 第 12 步　填结果，回传

## 第 13 步　收尾（**先问所有者**）

## 断网时哪些报错正常

## 演练证明不了的
