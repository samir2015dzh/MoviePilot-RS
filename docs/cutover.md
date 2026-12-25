# 正式切换操作文档（#112）

> **草稿。演练（[`drill.md`](drill.md)）完成并由所有者确认、把本文定稿之前，不得照此操作。**
> 标着「待定稿」的地方要用演练的结果填。
> 镜像标签与摘要要等含工单 #120 的新镜像推送之后更新；现在写着的 `0.1.0-0643ef7` 接管不了官方版的库，不要用。

把正式的 MoviePilot 从官方版（`jxxghp/MoviePilot`，v3.3.7 起，下称旧版）换成 Rust 版（新版），观察一段时间，随时可以换回去。
本文只适用于用 **docker compose** 启动的 MoviePilot：改 compose 文件里的镜像名，只重建 MoviePilot 这一个容器，数据库等别的服务不动。

## 开始之前

- **在哪做**：运行正式 MoviePilot 的那台机器，用 root。要有 `docker compose` 命令（第 2 代；只有 `docker-compose` 的停下问所有者）。
- **要多久**：停用约「待定稿」分钟（合成数据上 5～10 秒，另加人看检查结果的时间）；之后观察「待定稿」天。
- **谁拍板**：所有者。**先问所有者**的四件事：停旧版、起新版、回退、清理旧镜像与备份。其余步骤不符合预期时，停下并把输出发给所有者。
- **所有者要在场**：切换后的真实项目只有所有者能确认（第 6 步）。
- 换了窗口或断线后，重新运行第 1 步 1.1 的第一个命令框。
- 回退之后要再切换一次，换一个新的 `W` 目录，从第 1 步做起；做过「乙」的，先把留下的 `…_rs` 库和 `…-rs` 目录改成别的名字，否则改名会冲突。

### 禁止

1. 观察期内不删备份和旧镜像。**不清理「未使用的镜像」**（`docker image prune -a`、`docker system prune`、NAS 界面上的清理）：compose 会删掉旧容器，旧镜像就成了「未使用」，会被清掉。
2. 不直接改正式库；还原时原来的库只改名，不删。
3. 不让两个版本同时连同一个库：**先停旧版，再起新版**；回退时先停新版，再起旧版。
4. 不把口令、Cookie、Token、`SECRET_KEY` 和 `secret/`、`backup/` 目录的内容发到对话、截图或日志里。
5. **演练之后不更新旧版**，回退后的观察期内也不更新：不点页面上的「更新」，不重新下载它的镜像。官方版每次发布都可能改数据库结构，新版只认演练时的那个结构；
   已经更新了的，停下，等新版跟上再重新演练。
6. 还原数据库之前先停 MoviePilot。
7. 不用 `beta` 标签：用演练时用过的同一个标签 `0.1.0-0643ef7`。
8. 对 compose 只用本文写的命令。不带服务名的 `up`、`down`、`restart`、`pull` 会动到数据库等别的服务；`docker compose config` 不加参数会把口令全部显示出来。

### 切换后会不一样的（事先告诉所有用户）

- **所有用户要重新登录一次**，无论有没有固定 `SECRET_KEY`。
- 重启后，之前的搜索结果不能再下载，要重新搜索。
- 官方版才有的功能没有了：音乐（订阅、整理、刮削、媒体库同步）、智能体对话与任务、工作流、网页推送、桌面小组件。这些数据原样留在库里，退回旧版后照常使用。
- 音乐订阅、音乐目录和已有的音乐记录都跳过，不搜索、不整理、不删除。下载器里没做完的音乐种子也不会整理，退回旧版后由它接着做。
- 用「关键词」条件的分类规则不会命中，媒体会落到后面的规则或兜底分类（`precheck` 第 8 项会列出条数）。
- 通知渠道第一次启动时从旧版的渠道设置导入。新版没有「投递规则」：消息只发给绑定的账号和一个默认目标，发不发由消息类型开关和统一的发送时段决定；机器人的使用申请一律由管理员批准。请在设置里核对一遍（`precheck` 第 8 项会列出用到了这些的渠道）。
- 插件市场没有了；没有内置的插件不能用（`precheck` 第 8 项会列出来）。
- 浏览器仿真和站点自动更新（用账号密码自动登录换 Cookie）没有了。Cookie 失效时只会提示，要靠 CookieCloud 同步或手动更新；原来开着浏览器仿真的站点，要填了 FlareSolverr 地址才打得开（`precheck` 第 8 项会列出来）。
- 很多站点会从「签到成功」变成「签到未确认」：新版看到明确的完成提示才报成功，不是坏了。
- 共享识别词：切换后第一次更新时，分不清归属的旧共享词会留下，并提醒一次，要手工清理。旧版误记成「自己手写」的识别词分辨不出来，对应的订阅撤下时仍会删掉。
- 整理后自动写 NFO 与图片，不覆盖已有的文件；「TMDB 剧集组刮削」默认停用，开了之后刮削过的单集会被锁定，换剧集组重刮要先打开「锁定的剧集也刮削」。
- 整理入库后不通知 Emby 刷新，靠 Emby 自己监控目录。与旧版相同，不是新问题。
- 旧版留下没发完的后台事件，只补发一天以内的。订阅统计上报、渠道授权回执、下载字幕这三种新版没有，不处理也不删除，退回旧版后由它接着做。
- 强行杀掉（`docker kill`、断电）后，正在做的整理等 2 分钟、订阅搜索等 15 分钟才接着做；正常停止不用等。

## 第 1 步　查清本机信息（旧版照常运行）

### 1.1 准备脚本

把本仓库 `docker/drill/` 里的全部文件放到 `$W/tools/`。`W` 是切换用的新目录，不能放在正式的配置目录里面。

把三行改成自己的，再运行：

```bash
PROD_APP=moviepilot-v3
W=/volume1/docker/mpcutover
NEW_IMAGE='<Docker Hub 用户名>/moviepilot-rs:0.1.0-0643ef7'
. "$W/tools/cutover.sh"
```

没有任何输出就对了。`cutover.sh` 里是后面用到的几个函数，只读查询或只写 `$W`；会改动正式环境的命令都写在本文里。

### 1.2 找到 compose 文件

项目名、目录、文件和服务名都从正式容器的标签里查，不要凭印象填：

```bash
C_PROJECT=$(label project)
C_SERVICE=$(label service)
C_DIR=$(label project.working_dir)
C_FILES=$(label project.config_files)
C_ENV=$(label project.environment_file)
C_FILE=$C_FILES
echo "项目：$C_PROJECT　服务：$C_SERVICE　目录：$C_DIR"
echo "文件：$C_FILES　另外指定的变量文件：${C_ENV:-没有}"
ls -l "$C_FILE"
docker compose version
echo "自动更新或管理容器的工具："
docker ps --format '{{.Names}}  {{.Image}}' | grep -iE 'watchtower|ouroboros|diun|wud|whats-up|dockcheck|portainer|dockge|komodo|1panel' || echo "没有发现"
```

预期输出：

```text
项目：stack　服务：moviepilot　目录：/volume1/docker/stack
文件：/volume1/docker/stack/mp-stack.yaml　另外指定的变量文件：没有
-rw-r--r-- 1 root root 1247 Dec 23 22:41 /volume1/docker/stack/mp-stack.yaml
Docker Compose version v5.8.1
自动更新或管理容器的工具：
没有发现
```

- **通过**：五项都查得到，`ls` 列出了文件，`docker compose version` 有版本号。
- **停下问所有者**：
  - 项目名是空的：不是用 compose 启动的，本文不适用；
  - `ls` 说文件不存在：这个项目由 Portainer 之类的工具管理，文件在它自己的容器里，直接用命令行改会和它冲突；
  - 文件有多个（用逗号隔开，`ls` 也会报不存在）：请所有者指明 MoviePilot 的 `image` 写在哪一个里，然后运行 `C_FILE=那个文件的完整路径`，再继续；
  - 有 Watchtower 这类**自动更新工具**：它可能在切换途中换掉容器，清理旧镜像时还会把留着回退的旧镜像删掉。请所有者同意后，从切换前到观察期结束一直停用它（`docker stop <它的容器名>`）；
  - 由 Dockge、Portainer 等管理、但文件在宿主机上找得到：可以继续，切换和观察期间不要在它们的界面上操作这个项目。

### 1.3 准备目录、镜像与变量文件（只做一次）

下载新版镜像，核对摘要：

```bash
docker pull -q "$NEW_IMAGE"
docker image inspect -f '{{range .RepoDigests}}{{println .}}{{end}}' "$NEW_IMAGE" | grep -F 'sha256:e6695960ef9ab9343776d17e768c0997bedab0947b22bc3e51ae5e8f4a7831dd' || echo "停：镜像摘要对不上"
```

- **通过**：列出一行以 `@sha256:e6695960…831dd` 结尾的，就是所有者给的那个镜像。
- 「停：镜像摘要对不上」：下载失败、标签写错，或标签被重新推送过。停下问所有者，不要用这个镜像。
- 下载时说 `denied`、`unauthorized`、`not found`：先核对用户名和标签；仓库是私有的，就请所有者自己在这台机器上用 root 运行 `docker login`，口令由所有者输入，不要告诉执行者。

然后：

```bash
mkdir -p "$W/secret" "$W/work" "$W/backup" "$W/report" && chmod 700 "$W" "$W/secret" "$W/backup"
PROD_CONFIG=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/config"}}{{.Source}}{{end}}{{end}}' "$PROD_APP")
PROD_NET=$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$PROD_APP")
docker tag "$(docker inspect -f '{{.Image}}' "$PROD_APP")" "$OLD_IMAGE"
(umask 077
docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$PROD_APP" > "$W/secret/prod.env"
docker image inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$OLD_IMAGE" > "$W/secret/image.env")
docker run --rm --network none --entrypoint /opt/venv/bin/python3 -v "$PROD_CONFIG:/prod-config:ro" -v "$W/tools:/tools:ro" \
    -v "$W/secret:/secret" -v "$W/work:/work" "$NEW_IMAGE" -B /tools/drill.py prepare
(umask 077; grep -v '^PGOPTIONS=' "$W/secret/prod-db.env" > "$W/secret/db.env")
PG_MAJOR=$(db psql -XAtc "SELECT current_setting('server_version_num')::int / 10000")
cat > "$W/cutover.env" << EOF
PROD_APP='$PROD_APP'
NEW_IMAGE='$NEW_IMAGE'
PROD_CONFIG='$PROD_CONFIG'
PROD_NET='$PROD_NET'
PG_MAJOR='$PG_MAJOR'
C_PROJECT='$C_PROJECT'
C_SERVICE='$C_SERVICE'
C_DIR='$C_DIR'
C_FILES='$C_FILES'
C_FILE='$C_FILE'
C_ENV='$C_ENV'
EOF
cat "$W/cutover.env"
mounts
```

再把旧镜像另存一份文件，标签万一被清理掉还能装回来（0.6–2.5 GB，看 Docker 的存储方式）：

```bash
docker save -o "$W/backup/old-image.tar" "$OLD_IMAGE" && ls -lh "$W/backup/old-image.tar"
```

- **通过**：`cutover.env` 里除 `C_ENV` 外都有值；没有报错；`old-image.tar` 有 500 MB 以上。
- **停下问所有者**：挂载里有 `/run/secrets`；compose 文件放在配置目录里面（`C_FILE` 以 `PROD_CONFIG` 开头）。
- `secret/` 里的文件含口令，权限 600，不要打开给别人看。
- 从这里起以 `cutover.env` 里记的为准，断线后重新载入的也是它。要换镜像标签，就换一个新的 `W` 目录从 1.1 重做。

### 1.4 检查 compose 文件

```bash
compose_same
compose_check
```

预期输出：

```text
compose 文件与正在运行的容器一致
项目里的服务：
  moviepilot  jxxghp/moviepilot-v3:latest  ← MoviePilot
  postgres  postgres:18
  qbittorrent  <某个镜像>
停止时限：没有写（10 秒）
重启策略：unless-stopped
pull_policy：always
compose 给的变量（只列名字）：DB_POSTGRESQL_PORT NOTE PGID PROXY_HOST PUID TZ UMASK
没有要先处理的
```

- **通过**：「compose 文件与正在运行的容器一致」，并且「没有要先处理的」。
- 不一致：旧容器启动之后有人改过 compose 文件，或当初带了别的参数。停下问所有者，弄清之前不要改文件，否则切换会带进别的变化。
- 有「停：」的，要在**切换之前、旧版还在用的时候**处理好：请所有者决定怎么改，改完用 `dc up -d --no-deps "$C_SERVICE"` 重建旧版，确认旧版正常，
  再从 1.1 重做。这样切换当天只有镜像和停止时限两处变化。各项的意思：
  - `build:`：旧镜像是本机构建的，要换成直接写镜像名；
  - `user:`：删掉，用 `PUID`、`PGID` 指定运行用户；
  - `LD_PRELOAD`、大于 2 的 `MALLOC_ARENA_MAX`：从 compose 文件或它引用的变量文件里删掉；
  - `entrypoint:`、`command:`、盖住 `/app` 或 `/public` 的挂载：删掉；
  - Docker Secrets：本文没有覆盖。

## 第 2 步　检查清单（切换前一天，旧版照常运行）

逐项打勾，有一项不行就不切换：

- [ ] 演练两遍都通过，所有者确认过结果，本文已定稿。
- [ ] 新版镜像的标签与演练时相同，1.3 核对过摘要。
- [ ] 数据库结构版本正好是 `f3a7c1d9e2b4`（官方版 v3.3.7、v3.3.8、v3.3.9 都是它）。不同就是旧版更新过，见「禁止」第 5 条。
- [ ] 旧版的自动更新是关的：`MOVIEPILOT_AUTO_UPDATE` 是 `false`，有 Watchtower 之类的已经停用；容器挂着 `docker.sock` 的，没有人会在切换前从页面上点更新。
- [ ] `app.env` 或容器变量里固定了 `SECRET_KEY`。没有就生成一个（`openssl rand -hex 32`）由所有者写进 `app.env`；不固定的话每次重启都要重新登录。
- [ ] 数据库服务端主版本是 16 或 18：新版镜像里带着这两个版本的客户端，备份与还原要用同主版本的。
- [ ] 配置目录、下载目录、媒体目录对运行用户可写；放备份的磁盘剩余空间大于「3 倍数据库 ＋ 2 倍配置目录 ＋ 5 GB」。
- [ ] 1.4 的两条都通过（自动重启策略也在里面查了）；自动更新工具已停用。
- [ ] 识别词、规则、模板已经按演练时 `precheck` 的结果在旧版里改好。

只读查询，旧版运行时可以做：

```bash
db psql -XAt << 'SQL'
SELECT '数据库结构版本：' || string_agg(version_num, ',') FROM alembic_version;
SELECT '数据库大小：' || pg_size_pretty(pg_database_size(current_database()));
SQL
df -h "$W" "$PROD_CONFIG"
```

先看一眼到时候 compose 文件会怎么改（只生成 `$W/work/next.yml`，不动原文件）：

```bash
echo "切换时："; compose_next "$NEW_IMAGE"
echo "回退时："; compose_next "$OLD_IMAGE"
```

预期输出：

```text
切换时：
25,26c25,27
<     image: <用户名>/moviepilot-v3:${MP_TAG}   # 主程序
<     pull_policy: always
---
>     image: <用户名>/moviepilot-rs:0.1.0-0643ef7
>     stop_grace_period: 3m
>     pull_policy: missing
回退时：
25,26c25,27
<     image: <用户名>/moviepilot-v3:${MP_TAG}   # 主程序
<     pull_policy: always
---
>     image: moviepilot-python:before-rs
>     stop_grace_period: 3m
>     pull_policy: missing
```

- **通过**：`<` 是原来的行，`>` 是改成的行，只有这几处：
  - `image` 换成新镜像（回退时是 `moviepilot-python:before-rs`）；
  - 多一行或改一行 `stop_grace_period: 3m`；
  - 原来写了 `pull_policy: always` 之类的，改成 `missing`。旧镜像的标签只在本机，`always` 会去网上找它，找不到就起不来。
- 出现别的行，或出现「停：」：这个文件的写法（`extends`、`&` 引用、写成一行等）自动改不了，停下，把输出发给所有者，等本文补上这个文件的改法再切换。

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

### 4.1 停之前记下现状

```bash
compose_same
[ "$(docker inspect -f '{{.Image}}' "$PROD_APP")" = "$(docker image inspect -f '{{.Id}}' "$OLD_IMAGE")" ] && echo "旧镜像的标签对得上"
cp -p "$C_FILE" "$W/backup/compose.yml"
others > "$W/work/others-before.txt"; cat "$W/work/others-before.txt"
mounts > "$W/work/mounts-before.txt"
sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' "$W/secret/own.env" | sort > "$W/work/names-before.txt"; cat "$W/work/names-before.txt"
```

- **通过**：「一致」与「对得上」都出现。中间列出的是同一个项目里别的服务，每行是服务名、容器编号、启动时间；最后是自己给 MoviePilot 设过的变量名（不含值）。
- 标签对不上：旧版在第 1 步之后换过镜像，从 1.1 重做。

### 4.2 停旧版

从这里开始服务停用。

```bash
date '+停用开始 %F %T' | tee -a "$W/report/times.txt"
docker stop -t 180 "$PROD_APP"
docker inspect -f '状态 {{.State.Status}}，退出码 {{.State.ExitCode}}' "$PROD_APP"
db psql -XAtc "SELECT '还连着这个库的：' || count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()"
ls "$PROD_CONFIG/plugins_backup"
```

- **通过**：状态 `exited`；还连着这个库的是 0；最后列出的插件里找得到平时装的那些（旧镜像自带的也在里面，会很长）。
- `plugins_backup` 是旧版停机时存的市场插件。切换后旧容器会被删掉，回退时旧版从这里装回插件；平时装了插件、这里却没有，就停下。
- 还有连接：有别的程序在用这个库，停下弄清是谁。

### 4.3 备份

```bash
umask 077
db pg_dump -Fc --no-owner --no-acl > "$W/backup/db.dump"
docker run --rm -i --network none --entrypoint pg_restore "postgres:$PG_MAJOR" -l < "$W/backup/db.dump" | grep -c 'TABLE DATA'
cp -a "$PROD_CONFIG" "$W/backup/config"
umask 022
ls -lh "$W/backup"
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/before.txt"
sha256sum "$W/backup/db.dump" | tee -a "$W/report/times.txt"
```

- **通过**：`TABLE DATA` 是 45 左右，与演练时相同；备份不是 0 字节。
- `/config` 里有旧版的浏览器内核 `.browser`（几百 MB）时会一起备份，机械硬盘上这一步要多等一会儿，停用时间随之变长。不要跳过它：回退乙要靠这份备份还原，缺了它旧版要重新下载内核。
- 第 4 步任何一条不通过：`docker start "$PROD_APP"` 恢复旧版，今天不切换。

## 第 5 步　检查，起新版（**先问所有者**）

### 5.1 切换前检查

用旧容器的变量与挂载，起一个一次性的新版容器来检查，用完即删：

```bash
docker inspect -f '{{range .Mounts}}{{printf "%s:%s" .Source .Destination}}{{if not .RW}}:ro{{end}}{{println}}{{end}}' "$PROD_APP" \
    | grep . | grep -v 'docker.sock' > "$W/work/mounts.txt"
set --
while IFS= read -r mount; do set -- "$@" -v "$mount"; done < "$W/work/mounts.txt"
docker run --rm --network "$PROD_NET" --env-file "$W/secret/own.env" "$@" "$NEW_IMAGE" precheck | tee "$W/report/precheck.txt"
```

- **通过**：没有「需处理」和「无法判断」，或剩下的几条所有者已经看过、同意带着切换。「请人工看一眼」的也要所有者看过。
- `precheck` 只读，不改任何东西。
- 不通过：`docker start "$PROD_APP"` 恢复旧版。

### 5.2 改 compose 文件

```bash
compose_next "$NEW_IMAGE"
```

- **通过**：与第 2 步「切换时」看到的完全一样。然后写进去，再核对一遍：

```bash
cat "$W/work/next.yml" > "$C_FILE"
compose_check
dc --progress plain --dry-run up -d --no-deps "$C_SERVICE"
```

预期输出：

```text
项目里的服务：
  moviepilot  <用户名>/moviepilot-rs:0.1.0-0643ef7  ← MoviePilot
  postgres  postgres:18
  qbittorrent  <某个镜像>
停止时限：3m0s
重启策略：unless-stopped
pull_policy：missing
compose 给的变量（只列名字）：DB_POSTGRESQL_PORT NOTE PGID PROXY_HOST PUID TZ UMASK
没有要先处理的
 Container moviepilot-v3 Recreate
 Container moviepilot-v3 Recreated
 Container moviepilot-v3 Starting
 Container moviepilot-v3 Started
```

- **通过**：镜像是新版的，停止时限 `3m0s`，「没有要先处理的」；最后的试运行（什么都不会真的做）只提到 MoviePilot 这一个容器。
- 不通过：`cat "$W/backup/compose.yml" > "$C_FILE"` 改回去，`docker start "$PROD_APP"` 恢复旧版。

### 5.3 起新版

一定带上 `--no-deps` 和服务名，只重建 MoviePilot。compose 会删掉旧容器，用同样的变量、挂载、端口起新的：

```bash
dc --progress plain up -d --no-deps "$C_SERVICE"
ready
date '+停用结束 %F %T' | tee -a "$W/report/times.txt"
```

- **通过**：出现「就绪」。否则把 `docker logs "$PROD_APP" 2>&1 | tail -50` 看过、确认没有口令之后发给所有者，由所有者决定要不要回退。

### 5.4 核对

```bash
others | diff "$W/work/others-before.txt" - && echo "别的容器没有动"
mounts | diff "$W/work/mounts-before.txt" - && echo "挂载相同"
names "$PROD_APP" | comm -23 "$W/work/names-before.txt" - | grep . || echo "变量一个不少"
docker inspect -f '重启策略 {{.HostConfig.RestartPolicy.Name}}，停止时限 {{.Config.StopTimeout}}' "$PROD_APP"
docker ps --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/after.txt"
diff "$W/report/before.txt" "$W/report/after.txt"
docker exec "$PROD_APP" moviepilot doctor | tee "$W/report/doctor.txt"
```

预期输出（开头部分）：

```text
别的容器没有动
挂载相同
变量一个不少
重启策略 unless-stopped，停止时限 180
moviepilot-v3	<用户名>/moviepilot-rs:0.1.0-0643ef7	Up 1 second (health: starting)
prod-postgres	postgres:18	Up 12 minutes (healthy)
prod-qb	<某个镜像>	Up 12 minutes
1a2
> 表 _sqlx_migrations 2 384c62ba54d3
37a39
> 表 transferaiqueue 0 -
```

- **通过**：
  - 「别的容器没有动」（数据库没有被重建或重启）、「挂载相同」、「变量一个不少」；
  - 重启策略是 `unless-stopped` 或 `always`，停止时限是 180；正在运行的 MoviePilot 只有一个；
  - 多出 `_sqlx_migrations`、`transferaiqueue` 两张表；旧版设过通知渠道的，`systemconfig` 会多一行（新版导入渠道设置后留的标记），这一行因此不同；
  - `user`、`site`、`subscribe`、`transferhistory`、`downloadhistory` 的行数没有变少；
  - `doctor` 的 `error=0`，「Docker 诊断入口」一项写着内建重启由外部管理器重新拉起。网页重启由新镜像的入口自动声明（`MOVIEPILOT_RESTART_MANAGED`），不用自己设。

## 第 6 步　所有者当场确认（演练里做不了的）

| 项目 | 怎样看 | 通过 |
|---|---|---|
| 登录 | 每个用户用原来的口令重新登录 | |
| 站点认证 | 设置里显示已认证 | |
| 在用的站点 | 站点管理里逐个点「测试」；各搜一次；挑一两个各下载一个小种子 | |
| qBittorrent | 设置里点「测试」；上面的下载出现在下载器里，带标签 | |
| 整理入库 | 上面的下载完成后，硬链接到媒体库，名字、权限、NFO 与图片都对 | |
| Emby | 看得到新入库的（靠它自己监控目录）；图片与播放链接能用 | |
| 消息 | 收到下载与入库的通知；在聊天里发一条命令，有回答 | |
| 签到 | 「立即运行一次」；六个专用签到（学校、彩虹岛、天空、猫站、听听歌、U2）各看一次。「签到未确认」到站点网页上看是否已签 | |
| 签到用的站点地址 | 核对彩虹岛、猫站、学校在站点管理里的实际地址，把地址（不带 Cookie）告诉所有者：与专用签到认的不一样，就会按普通站点处理 | |
| 共享识别词 | 第一次更新后按提醒清理旧的 | |
| 网页重启 | 页面上点「重启」，几秒后恢复，不用重新登录 | |

有一项不行：把现象告诉所有者，由所有者决定是等修复还是回退。

## 第 7 步　观察期

共「待定稿」天，期间保留旧镜像与备份，自动更新工具保持停用。每天看一次，记一行：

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
- 每周确认一次旧镜像还在：`docker image inspect -f '{{.Id}}' "$OLD_IMAGE"`。
- 停机用 `docker stop -t 180 "$PROD_APP"`，不用 `docker kill`；重建用 `dc up -d --no-deps "$C_SERVICE"`。改 compose 文件里的别的东西之前先问所有者。

## 回退（**先问所有者**）

退回旧版以后与切换前不同的地方：

- 在新版里改过的通知渠道不会带回去：新版只读旧版的渠道设置，不改写它，旧版用的还是切换前的样子。再切到新版时，旧版里改过的会重新导入。
- 在新版里签发、限定了「操作」的 MCP 密钥，旧版不认识这个限制，会按权限范围放行。退回前删掉这样的密钥。
- 库里多出 `transferaiqueue`、`_sqlx_migrations` 两张表和 `mcpapikey` 的一个可空列 `operations`，旧版不使用，留着不影响。

退回之前，在新版的签到插件里：把站点的「全部」改成逐个选择（旧的签到插件 2.6.1 不认识「全部」）。站点自动更新的设置（`siteconf`）新版没有动过，退回以后旧插件照旧会用里面的账号自动登录；不想让它登录，退回后在旧版里停用它。

### 甲　保留切换后的数据（一般用这种）

旧版读得出新版写的数据，数据库不用还原。

```bash
others > "$W/work/others-before.txt"
docker image inspect -f '旧镜像还在：{{.Id}}' "$OLD_IMAGE" || echo "停：旧镜像不在了，先装回来"
cp -p "$C_FILE" "$W/backup/compose-rs.yml"
compose_next "$OLD_IMAGE"
```

- **通过**：旧镜像还在；`<` 是新镜像，`>` 是 `moviepilot-python:before-rs`，只有 `image` 这一处不同。
- 旧镜像不在了：先用 `docker load -i "$W/backup/old-image.tar"` 装回来，再重跑这一框。没有它，下面的 `up` 会去网上找这个标签，找不到就起不来。

停新版，改 compose 文件，起旧版：

```bash
docker stop -t 180 "$PROD_APP"
cat "$W/work/next.yml" > "$C_FILE"
compose_check
dc --progress plain up -d --no-deps "$C_SERVICE"
ready
others | diff "$W/work/others-before.txt" - && echo "别的容器没有动"
docker ps --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
```

预期输出：

```text
moviepilot-v3
项目里的服务：
  moviepilot  moviepilot-python:before-rs  ← MoviePilot
  postgres  postgres:18
  qbittorrent  <某个镜像>
停止时限：3m0s
重启策略：unless-stopped
pull_policy：missing
compose 给的变量（只列名字）：DB_POSTGRESQL_PORT NOTE PGID PROXY_HOST PUID TZ UMASK
没有要先处理的
 Container moviepilot-v3 Recreate
 Container moviepilot-v3 Recreated
 Container moviepilot-v3 Starting
 Container moviepilot-v3 Started
就绪
别的容器没有动
moviepilot-v3	moviepilot-python:before-rs	Up 20 seconds (health: starting)
prod-postgres	postgres:18	Up 12 minutes (healthy)
prod-qb	<某个镜像>	Up 12 minutes
```

- **通过**：旧版就绪，「别的容器没有动」，用原来的口令能登录，数据都在，市场插件装回来了；正在运行的 MoviePilot 只有一个。

### 乙　连数据一起回到切换前

切换后新增的订阅、历史、设置**全部没有了**，但已经下载、整理的文件还在。只在甲不行时用。

先确认旧镜像还在：

```bash
docker image inspect -f '旧镜像还在：{{.Id}}' "$OLD_IMAGE" || echo "停：旧镜像不在了，先装回来"
```

再停 MoviePilot（不管现在是哪一版），还原数据库。现在的库和配置只改名，不删：

```bash
docker stop -t 180 "$PROD_APP"
docker ps --format '{{.Names}}' | grep -x "$PROD_APP" && echo "停：MoviePilot 还在运行"
others > "$W/work/others-before.txt"
DB=$(sed -n 's/^PGDATABASE=//p' "$W/secret/db.env")
db psql -Xq -v ON_ERROR_STOP=1 -v db="$DB" -v kept="${DB}_rs" -d postgres << 'SQL'
ALTER DATABASE :"db" RENAME TO :"kept";
CREATE DATABASE :"db";
SQL
db pg_restore --exit-on-error --no-owner --no-acl -d "$DB" < "$W/backup/db.dump"
db psql -Xq < "$W/tools/snapshot.sql" > "$W/report/restored.txt"
diff "$W/report/before.txt" "$W/report/restored.txt" && echo "与切换前完全相同"
```

- **通过**：「与切换前完全相同」。
- 数据库用户没有建库权限时，`ALTER DATABASE` 会报错，什么都没有改。停下，请所有者提供有权限的用户。

再还原配置，把 compose 文件改回旧镜像，起旧版：

```bash
mv "$PROD_CONFIG" "$PROD_CONFIG-rs"
cp -a "$W/backup/config" "$PROD_CONFIG"
cp -p "$C_FILE" "$W/backup/compose-rs.yml"
compose_next "$OLD_IMAGE"
cat "$W/work/next.yml" > "$C_FILE"
compose_check
dc --progress plain up -d --no-deps --force-recreate "$C_SERVICE"
ready
others | diff "$W/work/others-before.txt" - && echo "别的容器没有动"
docker ps --format '{{.Names}}\t{{.Image}}\t{{.Status}}'
```

预期输出（后两框合在一起）：

```text
moviepilot-v3
与切换前完全相同
25c25
<     image: <用户名>/moviepilot-rs:0.1.0-0643ef7
---
>     image: moviepilot-python:before-rs
项目里的服务：
  moviepilot  moviepilot-python:before-rs  ← MoviePilot
  postgres  postgres:18
  qbittorrent  <某个镜像>
停止时限：3m0s
重启策略：unless-stopped
pull_policy：missing
compose 给的变量（只列名字）：DB_POSTGRESQL_PORT NOTE PGID PROXY_HOST PUID TZ UMASK
没有要先处理的
 Container moviepilot-v3 Recreate
 Container moviepilot-v3 Recreated
 Container moviepilot-v3 Starting
 Container moviepilot-v3 Started
就绪
别的容器没有动
moviepilot-v3	moviepilot-python:before-rs	Up 20 seconds (health: starting)
prod-postgres	postgres:18	Up 13 minutes (healthy)
prod-qb	<某个镜像>	Up 13 minutes
```

- **通过**：镜像是 `moviepilot-python:before-rs`，旧版就绪，「别的容器没有动」，市场插件装回来了。

## 观察期结束后的清理（**先问所有者**）

由所有者明确说可以清理之后，再写这一节。要清的是：旧镜像标签 `moviepilot-python:before-rs`、`$W`（含口令、备份与另存的旧镜像）、
回退时留下的 `…_rs` 库与 `…-rs` 目录、旧配置里新版用不到的 `plugins_backup/`、`.cache/`。

## 哪些命令跑过

| 内容 | 状态 |
|---|---|
| 第 1 步到第 5 步、第 7 步、回退甲与乙 | 在本机用 compose 搭的合成正式环境（PostgreSQL、下载器替身和 MoviePilot 在同一个 compose 文件里）2026-12-23 从头跑过三遍，只换了 1.1 里的变量；compose 文件的写法三遍各不相同（`pull_policy: always`、另外指定变量文件、主文件加 override）。每次停用约 9 秒，数据库容器都没有动。2026-12-24 用 `0.1.0-0643ef7` 的代码又跑过一遍（单个 compose 文件，`pull_policy: always`），停用 6 秒。工单 #120 又用官方镜像 v3.3.9 和按正式库真实结构（`f3a7c1d9e2b4`）建的库跑了两轮（切换、回退甲、再切换、回退乙），停用 5～11 秒，整理历史、站点、订阅和官方版独有的数据都在，还原后与切换前完全相同 |
| 正式推送的镜像 | 没有拉取过。上面用的是在本机构建的镜像，摘要不同；核对摘要的命令用本机镜像的摘要试过 |
| 旧镜像被清理后用 `docker load` 装回来，再回退 | 跑过一次 |
| 1.4 里各种「停」的处理、`docker compose` 比 v5.8.1 旧的版本 | 「停」的判断试过；处理办法与旧版本没有跑过 |
| 第 6 步的全部项目 | 演练证明不了，由所有者当场确认 |
