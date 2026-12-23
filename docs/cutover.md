# 正式切换操作文档（#112）

> **草稿。演练（[`drill.md`](drill.md)）完成并由所有者确认、把本文定稿之前，不得照此操作。**
> 标着「待定稿」的地方要用演练的结果填。

把正式的 MoviePilot 从 Python 版（旧版）换成 Rust 版（新版），观察一段时间，随时可以换回去。

## 开始之前

- **在哪做**：运行正式 MoviePilot 的那台机器，用 root。
- **要多久**：停用约「待定稿」分钟（合成数据上不到 1 分钟，另加人看检查结果的时间）；之后观察「待定稿」天。
- **谁拍板**：所有者。**先问所有者**的四件事：停旧版、起新版、回退、清理旧镜像与备份。其余步骤不符合预期时，停下并把输出发给所有者。
- **所有者要在场**：切换后的真实项目只有所有者能确认（第 6 步）。
- 换了窗口或断线后，重新运行第 1 步的前两个命令框（第三个只做一次）。在 5.1 与 5.2 之间断线，5.1 也要重做：它拼好的挂载参数留在窗口里。
- 回退之后要再切换一次，换一个新的 `W` 目录，并把上次留下的旧容器、`…_rs` 库、`…-rs` 目录先改成别的名字，否则改名会冲突。

### 禁止

1. 观察期内不删备份、旧镜像、旧容器。
2. 不直接改正式库；还原时原来的库只改名，不删。
3. 不让两个版本同时连同一个库：**先停旧版，再起新版**；回退时先停新版，再起旧版。
4. 不把口令、Cookie、Token、`SECRET_KEY` 和 `secret/`、`backup/` 目录的内容发到对话、截图或日志里。
5. 切换与观察期间，不在前端仓库 `MoviePilot-Frontend` 运行发布：会覆盖 v3.3.1，旧版镜像按版本号下载它，到时退不回去。
6. 还原数据库之前先停 MoviePilot。
7. 不用 `beta` 标签：用演练时用过的同一个「版本号-提交短号」标签。

### 切换后会不一样的（事先告诉所有用户）

- **所有用户要重新登录一次**，无论有没有固定 `SECRET_KEY`。
- 重启后，之前的搜索结果不能再下载，要重新搜索。
- 插件市场没有了；没有内置的插件不能用（`precheck` 第 8 项会列出来）。
- 很多站点会从「签到成功」变成「签到未确认」：新版看到明确的完成提示才报成功，不是坏了。
- 共享识别词：切换后第一次更新时，分不清归属的旧共享词会留下，并提醒一次，要手工清理。旧版误记成「自己手写」的识别词分辨不出来，对应的订阅撤下时仍会删掉。
- 整理后自动写 NFO 与图片，不覆盖已有的文件；「TMDB 剧集组刮削」默认停用，开了之后刮削过的单集会被锁定，换剧集组重刮要先打开「锁定的剧集也刮削」。
- 整理入库后不通知 Emby 刷新，靠 Emby 自己监控目录。与旧版相同，不是新问题。
- 旧版留下没发完的后台事件，只补发一天以内的。
- 强行杀掉（`docker kill`、断电）后，正在做的整理等 2 分钟、订阅搜索等 15 分钟才接着做；正常停止不用等。

## 第 1 步　填写本机信息

与演练第 1、2 步相同，但用新的目录 `mpcutover`。

```bash
PROD_APP=moviepilot-v3
W=/volume1/docker/mpcutover
NEW_IMAGE='<Docker Hub 用户名>/moviepilot-rs:<版本标签>'
```

```bash
PROD_CONFIG=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/config"}}{{.Source}}{{end}}{{end}}' "$PROD_APP")
PROD_NET=$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$PROD_APP")
PG_MAJOR=18
OLD_IMAGE=moviepilot-python:before-rs
[ ! -f "$W/cutover.env" ] || . "$W/cutover.env"
db() { docker run --rm -i --network "$PROD_NET" --env-file "$W/secret/db.env" "postgres:$PG_MAJOR" "$@"; }
ready() { for _ in $(seq 600); do docker exec "$PROD_APP" curl -fsS -o /dev/null http://127.0.0.1:3001/health/ready 2> /dev/null && echo "就绪" && return; sleep 0.5; done; echo "停：5 分钟没有就绪"; }
```

`ready` 里的 3001 是主程序端口；改过 `PORT` 的换成自己的。

第一次还要准备目录、镜像与变量文件，`docker/drill/` 的脚本放在 `$W/tools/`：

```bash
mkdir -p "$W/tools" "$W/secret" "$W/work" "$W/backup" "$W/report" && chmod 700 "$W" "$W/secret" "$W/backup"
docker pull -q "$NEW_IMAGE"
docker tag "$(docker inspect -f '{{.Image}}' "$PROD_APP")" "$OLD_IMAGE"
(umask 077
docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$PROD_APP" > "$W/secret/prod.env"
docker image inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$OLD_IMAGE" > "$W/secret/image.env"
docker inspect "$PROD_APP" > "$W/secret/old-container.json")
docker run --rm --network none --entrypoint /opt/venv/bin/python3 -v "$PROD_CONFIG:/prod-config:ro" -v "$W/tools:/tools:ro" \
    -v "$W/secret:/secret" -v "$W/work:/work" "$NEW_IMAGE" -B /tools/drill.py prepare
(umask 077; grep -v '^PGOPTIONS=' "$W/secret/prod-db.env" > "$W/secret/db.env")
docker inspect -f '{{range .Mounts}}{{println .Source .Destination}}{{end}}' "$PROD_APP" | grep -v 'docker.sock'
docker port "$PROD_APP"
cat > "$W/cutover.env" << EOF
PROD_CONFIG='$PROD_CONFIG'
PROD_NET='$PROD_NET'
PG_MAJOR='$(db psql -XAtc "SELECT current_setting('server_version_num')::int / 10000")'
EOF
. "$W/cutover.env"
echo "PostgreSQL 主版本：$PG_MAJOR"
```

`secret/own.env` 是原来容器里自己设置过的变量，起新版时原样带上。它含口令，权限 600。

## 第 2 步　检查清单（切换前一天，旧版照常运行）

逐项打勾，有一项不行就不切换：

- [ ] 演练两遍都通过，所有者确认过结果，本文已定稿。
- [ ] 新版镜像标签与演练时相同。
- [ ] 数据库结构版本正好是 `29ece6065139`。
- [ ] `app.env` 或容器变量里固定了 `SECRET_KEY`。没有就生成一个（`openssl rand -hex 32`）由所有者写进 `app.env`；不固定的话每次重启都要重新登录。
- [ ] 数据库服务端主版本是 16 或 18：新版镜像里带着这两个版本的客户端，备份与还原要用同主版本的。
- [ ] 配置目录、下载目录、媒体目录对运行用户可写；放备份的磁盘剩余空间大于「3 倍数据库 ＋ 2 倍配置目录 ＋ 3 GB」。
- [ ] 容器有自动重启策略（`unless-stopped` 或 `always`）。
- [ ] 起新版的参数里有停止时限 3 分钟：compose 写 `stop_grace_period: 3m`，命令行写 `--stop-timeout 180`。
- [ ] 不写 `user:`；写过 `LD_PRELOAD=…libjemalloc.so` 的删掉。`MALLOC_ARENA_MAX` 不用设，镜像里已经是 2；自己设过更大的删掉，否则内存会涨。
- [ ] 识别词、规则、模板已经按演练时 `precheck` 的结果在旧版里改好。

只读查询，旧版运行时可以做：

```bash
db psql -XAt << 'SQL'
SELECT '数据库结构版本：' || string_agg(version_num, ',') FROM alembic_version;
SELECT '数据库大小：' || pg_size_pretty(pg_database_size(current_database()));
SQL
docker inspect -f '重启策略：{{.HostConfig.RestartPolicy.Name}}' "$PROD_APP"
df -h "$W" "$PROD_CONFIG"
```

## 第 3 步　排空队列

停止添加新的下载、订阅和手动整理，等旧版把手上的做完。每隔几分钟查一次：

```bash
db psql -XAt << 'SQL'
SELECT '整理', count(*) FROM transferpending;
SELECT '下载确认', count(*) FROM downloadpending;
SELECT '订阅搜索', count(*) FROM subscriptionsearchtask WHERE state IN ('queued', 'running');
SELECT '后台消息', status, count(*) FROM outboxmessage WHERE status <> 'completed' GROUP BY status;
SQL
```

- **通过**：前三项是 0，后台消息没有列出，或只剩 `dead`（多次失败已放弃，不会再发）。
- 整理失败、等人工复核的，在旧版的整理历史里处理。清不掉的由所有者决定要不要带着切换。

## 第 4 步　停旧版，备份（**先问所有者**）

从这里开始服务停用。

```bash
date '+停用开始 %F %T' | tee -a "$W/report/times.txt"
docker stop -t 180 "$PROD_APP"
docker inspect -f '状态 {{.State.Status}}，退出码 {{.State.ExitCode}}' "$PROD_APP"
db psql -XAtc "SELECT '还连着这个库的：' || count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()"
umask 077
db pg_dump -Fc --no-owner --no-acl > "$W/backup/db.dump"
docker run --rm -i --network none --entrypoint pg_restore "postgres:$PG_MAJOR" -l < "$W/backup/db.dump" | grep -c 'TABLE DATA'
cp -a "$PROD_CONFIG" "$W/backup/config"
umask 022
ls -lh "$W/backup"
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/before.txt"
sha256sum "$W/backup/db.dump" | tee -a "$W/report/times.txt"
```

- **通过**：状态 `exited`；还连着这个库的是 0；`TABLE DATA` 是 35 左右，与演练时相同；备份不是 0 字节。
- 还有连接：有别的程序在用这个库，停下弄清是谁。
- 任何一条不通过：`docker start "$PROD_APP"` 恢复旧版，今天不切换。

## 第 5 步　检查，起新版（**先问所有者**）

### 5.1 切换前检查

```bash
set --
docker inspect -f '{{range .Mounts}}{{println .Destination}}{{end}}' "$PROD_APP" | grep '^/' | grep -v 'docker.sock' > "$W/work/destinations.txt"
while IFS= read -r path; do
    set -- "$@" -v "$(docker inspect -f "{{range .Mounts}}{{if eq .Destination \"$path\"}}{{.Source}}{{end}}{{end}}" "$PROD_APP"):$path"
done < "$W/work/destinations.txt"
docker run --rm --network "$PROD_NET" --env-file "$W/secret/own.env" "$@" "$NEW_IMAGE" precheck | tee "$W/report/precheck.txt"
```

- **通过**：没有「需处理」和「无法判断」，或剩下的几条所有者已经看过、同意带着切换。「请人工看一眼」的也要所有者看过。
- 挂载参数是从旧容器照抄的，不带 `docker.sock`；原来写成只读的挂载要自己补上 `:ro`。
- `precheck` 只读，不改任何东西。这里不要把挂载写成 `:ro`，否则每个目录都会报「不能写」。
- 不通过：`docker start "$PROD_APP"` 恢复旧版。

### 5.2 起新版

旧容器改名留着，关掉它的自动重启，免得宿主机重启后两个版本一起起来。

用 `docker run`（待定稿：按演练回传的启动方式只留一种；`-p` 照原来的端口写）：

```bash
docker update --restart no "$PROD_APP" > /dev/null
docker rename "$PROD_APP" "$PROD_APP-python"
docker run -d --name "$PROD_APP" --network "$PROD_NET" -p 3000:3000 --restart unless-stopped --stop-timeout 180 \
    --env-file "$W/secret/own.env" "$@" "$NEW_IMAGE"
ready
date '+停用结束 %F %T' | tee -a "$W/report/times.txt"
```

用 compose：先 `cp docker-compose.yml "$W/backup/"`，再改两处，然后 `docker compose up -d`。compose 会删掉旧容器，回退靠 `$OLD_IMAGE` 这个标签。

```yaml
    image: <Docker Hub 用户名>/moviepilot-rs:<版本标签>
    stop_grace_period: 3m
```

群晖、Unraid 的界面：待定稿。

### 5.3 核对

```bash
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/after.txt"
diff "$W/report/before.txt" "$W/report/after.txt"
docker exec "$PROD_APP" moviepilot doctor | tee "$W/report/doctor.txt"
docker inspect -f '重启策略 {{.HostConfig.RestartPolicy.Name}}，停止时限 {{.Config.StopTimeout}}' "$PROD_APP"
docker ps --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
```

- **通过**：
  - 多出 `_sqlx_migrations` 一张表；`user`、`site`、`subscribe`、`transferhistory`、`downloadhistory` 的行数没有变少；
  - `doctor` 的 `error=0`，「Docker 诊断入口」一项写着内建重启由外部管理器重新拉起。网页重启由新镜像的入口自动声明（`MOVIEPILOT_RESTART_MANAGED`），不用自己设；
  - 重启策略是 `unless-stopped` 或 `always`，停止时限是 180；
  - 正在运行的 MoviePilot 只有一个。

## 第 6 步　所有者当场确认（演练里做不了的）

| 项目 | 怎样看 | 通过 |
|---|---|---|
| 登录 | 每个用户用原来的口令重新登录 | |
| 站点认证 | 设置里显示已认证 | |
| 12 个在用站点 | 站点管理里逐个点「测试」；各搜一次；挑一两个各下载一个小种子 | |
| qBittorrent | 设置里点「测试」；上面的下载出现在下载器里，带标签 | |
| 整理入库 | 上面的下载完成后，硬链接到媒体库，名字、权限、NFO 与图片都对 | |
| Emby | 看得到新入库的（靠它自己监控目录）；图片与播放链接能用 | |
| 消息 | 收到下载与入库的通知；在聊天里发一条命令，有回答 | |
| 签到 | 「立即运行一次」；六个专用签到（学校、彩虹岛、天空、猫站、听听歌、U2）各看一次。「签到未确认」到站点网页上看是否已签 | |
| 签到用的站点地址 | 核对彩虹岛、猫站、学校在站点管理里的实际地址，把地址（不带 Cookie）告诉所有者：与专用签到认的不一样，就会按普通站点处理 | |
| 签到插件的自动登录 `siteconf` | 每行写完整的主机名；密码里不能有竖线 `\|`，有就先到站点改密码 | |
| 共享识别词 | 第一次更新后按提醒清理旧的 | |
| 网页重启 | 页面上点「重启」，几秒后恢复，不用重新登录 | |

有一项不行：把现象告诉所有者，由所有者决定是等修复还是回退。

## 第 7 步　观察期

共「待定稿」天，期间保留旧镜像、旧容器与备份。每天看一次，记一行：

```bash
docker inspect -f '{{.Name}} 启动于 {{.State.StartedAt}}，重启 {{.RestartCount}} 次，健康 {{.State.Health.Status}}' "$PROD_APP"
echo "$(date '+%F %T') $(docker stats --no-stream --format '{{.MemUsage}}' "$PROD_APP")" | tee -a "$W/report/memory.txt"
docker logs --since 24h "$PROD_APP" 2>&1 | grep -cE 'ERROR|panicked'
db psql -XAtc "SELECT status, count(*) FROM outboxmessage GROUP BY status"
db psql -XAtc "SELECT execution_state, count(*) FROM transferpending GROUP BY 1"
df -h "$PROD_CONFIG" | tail -1
```

- 看什么：容器有没有自己重启；内存是不是一直涨（开始几天会涨，之后应走平，把每天的数字发给所有者）；报错条数有没有突然变多；
  后台消息的 `dead`、整理的条数有没有堆积；签到、订阅、入库、通知是否照常。
- 停机、升级一律用 `docker stop -t 180`，不用 `docker kill`。

## 回退（**先问所有者**）

退回之前，在新版的签到插件里：把站点的「全部」改成逐个选择（旧的签到插件 2.6.1 不认识「全部」）；自动登录已经停手的站点先从 `siteconf` 里删掉。

### 甲　保留切换后的数据（一般用这种）

旧版读得出新版写的数据，数据库不用还原。

```bash
docker stop -t 180 "$PROD_APP"
docker update --restart no "$PROD_APP" > /dev/null
docker rename "$PROD_APP" "$PROD_APP-rs"
docker rename "$PROD_APP-python" "$PROD_APP"
docker update --restart unless-stopped "$PROD_APP" > /dev/null
docker start "$PROD_APP"
ready
docker ps --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
```

compose：把 `image` 改成 `moviepilot-python:before-rs`，`docker compose up -d`。

- **通过**：旧版就绪，用原来的口令能登录，数据都在；正在运行的 MoviePilot 只有一个。

### 乙　连数据一起回到切换前

切换后新增的订阅、历史、设置**全部没有了**，但已经下载、整理的文件还在。只在甲不行时用。

先做甲的前五行（停新版、两次改名），**不要启动**旧版，然后还原。现在的库和配置只改名，不删：

```bash
docker ps --format '{{.Names}}' | grep -x "$PROD_APP" && echo "停：MoviePilot 还在运行"
DB=$(sed -n 's/^PGDATABASE=//p' "$W/secret/db.env")
db psql -Xq -v ON_ERROR_STOP=1 -v db="$DB" -v kept="${DB}_rs" -d postgres << 'SQL'
ALTER DATABASE :"db" RENAME TO :"kept";
CREATE DATABASE :"db";
SQL
db pg_restore --exit-on-error --no-owner --no-acl -d "$DB" < "$W/backup/db.dump"
mv "$PROD_CONFIG" "$PROD_CONFIG-rs"
cp -a "$W/backup/config" "$PROD_CONFIG"
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/restored.txt"
diff "$W/report/before.txt" "$W/report/restored.txt" && echo "与切换前完全相同"
docker start "$PROD_APP"
ready
```

- **通过**：「与切换前完全相同」，旧版就绪。
- 数据库用户没有建库权限时，`ALTER DATABASE` 会报错，什么都没有改。停下，请所有者提供有权限的用户。

## 观察期结束后的清理（**先问所有者**）

由所有者明确说可以清理之后，再写这一节。要清的是：旧容器 `…-python`、旧镜像标签 `moviepilot-python:before-rs`、`$W`（含口令与备份）、
回退时留下的 `…_rs` 库与 `…-rs` 目录、旧配置里新版用不到的 `plugins_backup/`、`.cache/`。

## 哪些命令跑过

| 内容 | 状态 |
|---|---|
| 第 1 步到第 5 步、第 7 步、回退甲与乙 | 2026-12-23 在本机用合成的正式环境跑过两遍（只换了第 1 步的三个变量和端口），停用 8 秒、10 秒；`docker run` 方式 |
| compose、群晖、Unraid 的启动方式 | 没有跑过，等演练回传实际的启动方式 |
| 第 6 步的全部项目 | 演练证明不了，由所有者当场确认 |
