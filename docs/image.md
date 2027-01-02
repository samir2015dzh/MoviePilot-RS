# Docker 镜像 `moviepilot-rs`

把 Rust 主程序、前端页面和 nginx 打成一个镜像。沿用 Python 版镜像的目录、端口、环境变量和启动用户：现有的 compose 换掉镜像名就能起。

- 镜像名只有 `<Docker Hub 用户名>/moviepilot-rs`。`moviepilot`、`moviepilot-v3`、`moviepilot-v3t` 仍是 Python 版，不会被这里覆盖。
- 标签：`beta`（最近一次发布）和「版本号-提交短号」（如 `0.1.0-abcdef0`，用来固定或退回）。正式切换之前不打 `latest`。
- 架构：amd64、arm64。

**换镜像之前先读「[首次在旧数据上启动](#首次在旧数据上启动)」，并跑一遍 [`moviepilot precheck`](precheck.md)。** Rust 版与 Python 版不能同时连同一个数据库。

## 启动

```yaml
services:
  moviepilot:
    image: <Docker Hub 用户名>/moviepilot-rs:beta
    restart: unless-stopped
    # 停止时最多等这么久。Docker 默认只等 10 秒，之后直接杀掉，见「停止与重启」
    stop_grace_period: 3m
    environment:
      PUID: "1000"
      PGID: "1000"
      UMASK: "022"
      TZ: Asia/Shanghai
      DB_POSTGRESQL_HOST: postgres
      DB_POSTGRESQL_PORT: "5432"
      DB_POSTGRESQL_DATABASE: moviepilot
      DB_POSTGRESQL_USERNAME: moviepilot
      DB_POSTGRESQL_PASSWORD: <口令>
    ports:
      - "3000:3000"
    volumes:
      - <配置目录>:/config
      - <媒体目录>:/media
```

命令行子命令不启动服务，也不改动配置目录：

```bash
docker run --rm --network <网络> --env-file <同样的变量> -v <配置目录>:/config <镜像> precheck
docker exec <容器> moviepilot doctor
docker exec <容器> moviepilot database list
```

`docker exec` 进去的 `moviepilot` 会自动换成 `PUID`、`PGID` 指定的用户，不会在配置目录里留下 root 的文件。

## 停止与重启

`docker stop`（SIGTERM）与 Ctrl+C（SIGINT）走同一套收尾：不再接受新请求，等在途请求做完，停下定时任务、整理队列和后台消息，发完已决定发送的
通知，然后以退出码 0 退出。期间 nginx 照常转发，主程序退出后才停 nginx。

- **请设置 `stop_grace_period: 3m`**（`docker stop -t 180`）。平时一两秒就停，有大文件正在复制或请求没做完时可能接近两分钟。时限一到 Docker 会
  直接杀掉容器；没做完的任务留在数据库里，下次启动接着做，但正在复制的文件要重来。
- 停止过程中再次收到信号只记一条日志，不缩短等待。要立即停用 `docker kill`。
- 数据库还没连上时收到停止请求，会放弃启动直接退出。

| 情况 | 结果 |
|---|---|
| 网页或聊天命令里点重启 | 主程序收尾后以 75 退出，入口在同一个容器里重新启动它和 nginx，并重新读取 `app.env`。不依赖 `restart` 策略 |
| 主程序被杀或异常退出 | 隔 1、2、4……30 秒拉起 |
| 连续 10 次都没能运行满一分钟（如数据库连不上、版本不符） | 容器以主程序的退出码退出，由 `restart` 策略决定要不要再来 |
| nginx 异常退出 | 同样拉起；一直起不来时先让主程序收尾，再退出容器 |

容器不会只剩一个 nginx。健康检查访问主程序的 `/health/ready`，端口取实际使用的 `PORT`。

## 首次在旧数据上启动

供切换演练（#111）与正式切换（#112）引用。以下是在一次性数据库上实测的结果。

数据库：

- 版本正好是基线（`contracts/schema/baseline.revision`）时，**不改已有的表和数据**，只新增一张 `_sqlx_migrations` 表，登记一行。Python 版不认识
  这张表，但不受影响，仍能在同一个库上启动，可以退回。
- 版本不对、有多条版本记录、或有表却没有版本记录：拒绝启动，不做任何改动。
- 空库：建表并写入初始数据。
- 启动之后就是正常运行：Rust 版会接着处理库里没做完的整理、订阅搜索和后台消息，所以切换前要在 Python 版里排空队列（`precheck` 第 3 项）。

配置目录 `/config`：

| 位置 | 改动 |
|---|---|
| 目录里的全部文件 | 所有者改为 `PUID:PGID`（只改不对的；Python 版也这样）。**单独挂载到 `/config` 下面的目录不进去**，也不进旧版放浏览器内核的 `.browser/` |
| `app.env` | 写法不规范的值会改写成规范写法并加上单引号（如 `DEBUG=0` 变成 `DEBUG='False'`），与默认值相同的空值可能被删掉；第一次建立管理员时写入 `SUPERUSER`、`API_TOKEN` |
| `logs/moviepilot.log` 等 | 写日志；与 Python 版同名，会接着写 |
| `cache/`、`cookies/`、`temp/` | 不存在时建立 |
| `temp/sitebridge/` | 写入辅助进程的脚本，每次启动覆盖 |
| `.browser/` | 不读不改，留给旧版。确定不退回以后可以删掉，能腾出几百 MB |
| `certs/`、`acme.sh/` | 只在 `ENABLE_SSL=true` 时使用；开了自动签发而 `certs/latest` 是手动放的目录时，改名为 `latest.manual-<时间>` |

要保留原样，先复制一份配置目录和数据库再启动。

## 环境变量

优先级与 Python 版相同：容器环境变量（空字符串也算设置过）、`/config/app.env`、默认值。`app.env` 的值用单引号包裹。值只当作文本，不会当成命令
执行，写错时日志只指出变量名或行号，不显示内容。

下面只列与镜像有关的；其余业务设置由主程序读取，与 Python 版同名。

### 沿用

| 变量 | 默认值 | 说明 |
|---|---|---|
| `CONFIG_DIR` | `/config` | 配置目录 |
| `PUID`、`PGID` | `0` | 主程序的用户与组。容器本身要以 root 启动，不要写 compose 的 `user:` |
| `UMASK` | `000` | 新建文件的权限掩码 |
| `TZ` | `Asia/Shanghai` | 时区 |
| `HOME` | `/moviepilot` | 主目录 |
| `NGINX_PORT` | `3000` | 页面端口 |
| `PORT` | `3001` | 主程序端口，nginx 转发到这里 |
| `NGINX_CLIENT_MAX_BODY_SIZE` | `50m` | 上传大小上限 |
| `ENABLE_SSL` | `false` | 启用 HTTPS，只认小写 `true` |
| `SSL_NGINX_PORT` | `443` | HTTPS 端口 |
| `SSL_DOMAIN`、`SSL_EMAIL` | 空 | 证书的域名与提醒邮箱 |
| `AUTO_ISSUE_CERT` | `false` | 用 acme.sh 自动签发；为 `false` 时自己把 `fullchain.pem`、`privkey.pem` 放进 `/config/certs/latest` |
| `DNS_PROVIDER`、`ACME_ENV_*` | 空 | 域名服务商与它的凭据，只在签发时交给 acme.sh |
| `PROXY_HOST`、`HTTPS_PROXY` | 空 | 代理 |
| `GITHUB_PROXY`、`GITHUB_TOKEN` | 空 | 主程序更新站点资源包时使用 |
| `FLARESOLVERR_URL` | 空 | FlareSolverr 的地址；站点开着「用 FlareSolverr 打开」时用它打开页面，也可以在「设定 → 站点」填写 |
| `START_NOGOSU` | `false` | 主程序保持 root 运行 |
| `MALLOC_ARENA_MAX` | `2` | glibc 的内存分配区数量，新增。glibc 默认按核数 × 8，后台线程会轮流撑大各个分配区，用完的内存长期不归还 |
| `MOVIEPILOT_SECRETS_DIR` | `/run/secrets` | Docker Secrets，由主程序读取；入口用到的变量（端口、证书等）不从这里读，与 Python 版相同 |

### 忽略

设置了也没有作用，不用删。

| 变量 | 原因 |
|---|---|
| `VENV_PATH`、`UV_BIN`、`UV_CACHE_DIR`、`PACKAGE_CACHE_ROOT`、`PIP_PROXY` | 不在运行时安装 Python 包 |
| `PYTHON_THREAD_INHERIT_CONTEXT`、`MOVIEPILOT_PYTHON_*` | 主程序不是 Python |
| `MOVIEPILOT_DOCKER_SUPERVISOR`、`MOVIEPILOT_SUPERVISOR_PASSWORD` | 不用 supervisor |
| `MOVIEPILOT_SAFE_MODE` | 没有外部插件，不需要安全模式 |
| `MOVIEPILOT_SOURCE_CONTROL_DIR` 等控制脚本变量 | 脚本固定用镜像里的，不从 `/app` 载入 |
| `BROWSER_EMULATION`、`CLOAKBROWSER_*`、`MOVIEPILOT_BROWSER_DOWNLOAD` | 没有内置浏览器（#118）。写在 `app.env` 里的原样保留；前两类退回旧版还能用，`MOVIEPILOT_BROWSER_DOWNLOAD` 只有更早的 Rust 版镜像认识 |
| `MOVIEPILOT_FORCE_CHOWN` | 它只用来修正 `/app`、`/public` 与浏览器内核目录的所有者：前两个归 root，运行用户不需要写；后一个不再使用 |
| `DISPLAY`、`TERM` | 没有内置浏览器，不需要虚拟显示 |

`LD_PRELOAD`、`MALLOC_CONF` 不再预设（没有装 jemalloc）。compose 里写了 `LD_PRELOAD=/usr/local/lib/libjemalloc.so` 的要删掉，否则每个命令都会提示
找不到文件。

### 新增

| 变量 | 默认值 | 说明 |
|---|---|---|
| `SITEBRIDGE_PYTHON` | `/opt/venv/bin/python3` | 辅助进程的解释器，一般不用改 |
| `SITE_RESOURCE_PATH` | `/app/app/application/site` | 站点资源包目录，一般不用改；改了要自己保证运行用户能写它和它的上级目录 |
| `FORWARDED_ALLOW_IPS` | `127.0.0.1` | 受信的反向代理，逗号分隔。容器外面还有一层反向代理时，设为 `127.0.0.1,外层代理的地址`；不设的话所有访客都算同一个来源，登录限流会互相影响（日志会提示一次）。原版同样支持，只是文档没写 |
| `MOVIEPILOT_RESTART_MANAGED` | 由入口设为 `true` | 让主程序受理网页上的重启 |

## 镜像里有什么

与 Python 版镜像逐项对照。大小是安装后的体积。

| 内容 | 处理 | 理由 |
|---|---|---|
| Python 3.14（`python:3.14-slim-trixie` 基础镜像） | 保留 | 站点资源包是 CPython 3.14 的扩展 |
| Python 依赖（Python 版的锁文件有 120 多个包） | 减到 10 个，约 34 MB | 只有站点资源包用到的，版本与哈希锁在 `docker/requirements.txt` |
| uv、应用源码、插件目录、`/opt/python` | 去掉 | 主程序是编译好的单个文件，运行时不装包 |
| nginx | 保留 | 页面、反向代理、HTTPS |
| supervisor | 去掉 | 由入口脚本托管两个进程，省掉另一份系统 Python |
| tini | 保留 | 1 号进程，回收孤儿进程。不再加 `-g`：信号只给入口，不会同时打断正在移动文件的子进程 |
| gosu | 去掉 | 用系统自带的 `setpriv` |
| cron、curl | 保留 | 证书续期、下载 acme.sh、健康检查 |
| PostgreSQL 客户端 16 与 18 | 保留，约 21 MB | 数据库备份与还原；主程序按服务端版本选用 |
| Chromium 系统库、字体、Xvfb，CloakBrowser 与 Playwright | 去掉，原来约 500 MB | 没有内置浏览器（#118）；要用浏览器打开的站点交给外接的 FlareSolverr |
| 站点资源包 | 保留，约 5 MB | 构建时按固定提交从 `jxxghp/MoviePilot-Resources` 下载，不进 git 仓；运行后每 6 小时检查一次，有新版在页面上提醒，确认后下载安装，不用重启。重建容器会回到镜像自带的版本，要再更新一次 |
| ffmpeg、ffprobe、`libchromaprint-tools` | 去掉 | Rust 版没有用到：不提取音轨和指纹，通知里的语音转码也没有移植；以后移植时再装 |
| jemalloc | 去掉 | 限制 glibc 的分配区（`MALLOC_ARENA_MAX`）就够了，对比见 [`p9-acceptance.md`](p9-acceptance.md)「连续运行」 |
| git、gh、ripgrep、jq、nano、less、lsof、rsync、openssh-client、sshpass、netcat、iproute2、wget、procps、busybox | 去掉 | 给插件、AI 助手和人工排查用，主程序不调用 |
| unar、unzip | 去掉 | 主程序不调用外部解压程序 |
| fuse3 | 去掉 | 挂载网盘用，Rust 版只支持本地存储 |
| gettext-base、`zh_CN.UTF-8` | 去掉 | 配置模板由入口脚本替换；用 `C.UTF-8` 即可正常显示中文 |

与 Python 版的内存和大小对比要等 CI 构建出正式镜像、在同样条件下量过之后再填。

### 与 Python 版入口的有意差异

- nginx 图标缓存从 `/tmp` 移到 `/var/cache/nginx`：nginx 会删掉缓存目录里不认识的文件，而 `/tmp` 里有主程序的临时文件。
- 不下载浏览器内核，也不动旧版已经下载的。
- 变量不经 `eval`；日志不再打印写法不规范的值，以前可能会把域名服务商的密钥打出来。
- 健康检查用实际的端口。以前 `PORT` 写在 `app.env` 里时会查错端口。
- 系统没有 IPv6 时不监听 IPv6 地址。以前 nginx 会因此起不来。
- 配置目录不能写、端口写错、用了 `--user` 时，启动前就停下并说明原因。
- 主程序反复起不来时容器会退出，不再无限重试。
- nginx 不写访问日志，错误写到容器日志；以前在容器里一直攒。

## 构建与发布

工作流 `.github/workflows/image.yml`：

- PR 改到 Rust 代码时，在 amd64 上构建、自检并走一遍主流程（建管理员、搜索下载、整理入库、通知）；改到镜像、依赖或浏览器助手时，
  两个架构都构建。不登录，不读 Docker Hub 密钥。
- 在 `main` 上手动运行时，自检通过后推送。需要仓库密钥 `DOCKER_USERNAME`、`DOCKER_PASSWORD`（用 Docker Hub 访问令牌，权限选读写）；没有设置会在
  开头报错。在别的分支上手动运行只构建，不推送。
- 前端从 `samir2015dzh/MoviePilot-Frontend` 的固定提交现场编译，换前端时改工作流里的 `FRONTEND_REF`。不用前端仓的 Release：Python 版镜像按版本号
  下载它，带着这里没有的插件市场；正式切换前也不要重新发布它。

本机构建：

```bash
# 先在前端仓里编译，并写上版本号（少了它 doctor 会报前端资源缺失）
yarn --frozen-lockfile && yarn build && jq -r '"v" + .version' package.json > dist/version.txt
# 再在本仓库里构建
docker buildx build -f docker/Dockerfile -t moviepilot-rs:local --build-context frontend=<前端仓>/dist .
docker/selftest.sh moviepilot-rs:local
```

全流程的验收见 [`p9-acceptance.md`](p9-acceptance.md)，其中的主流程在工作流的自检之后也会跑。

`docker/selftest.sh` 在访问不到外网的一次性网络里，用空的配置目录和一次性 PostgreSQL 18 核对启动、登录、备份、网页重启、被杀后拉起、停止时不丢在途
请求、数据保留和错误提示，最后打印内存与大小。`docker/tests/control.sh` 测试各个脚本，不需要 Docker。

升级辅助进程的 Python 包：`python3 docker/lock_requirements.py <Python 仓>/uv.lock > docker/requirements.txt`。
