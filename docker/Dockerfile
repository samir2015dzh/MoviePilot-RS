# syntax=docker/dockerfile:1.20
# MoviePilot-RS 镜像。取舍理由、变量与用法见 docs/image.md。
#
# 可以用 --build-context 换掉的阶段：frontend（本地构建的前端，目录内容即站点根目录）、
# backend（已编译的主程序，文件名 moviepilot）。

ARG PYTHON_IMAGE=python:3.14.7-slim-trixie@sha256:51dafde81dbdb6ebde285137a295cf18a47ca95234fe388a343719cb97305b3d
ARG RUST_IMAGE=rust:1.97.0-slim-trixie@sha256:686a437ead83701e8f871e66e838c3ec55f46b5fc235b025756396ac823bdc51

FROM ${PYTHON_IMAGE} AS base


# ---------------------------------------------------------------- 主程序

FROM ${RUST_IMAGE} AS rust-deps
# 与 rust-toolchain.toml 一致（docker/tests/control.sh 核对）。直接指定版本，不让 rustup 再去下载 rustfmt、clippy。
ENV RUSTUP_TOOLCHAIN=1.97.0 CARGO_INCREMENTAL=0 SQLX_OFFLINE=true
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY --parents crates/*/Cargo.toml ./
# 先用空的源码编译全部第三方依赖：只要各个 Cargo.toml 与 Cargo.lock 不变，这一层就能复用。
RUN set -eu; \
    for manifest in crates/*/Cargo.toml; do \
        mkdir -p "${manifest%/*}/src"; \
        : > "${manifest%/*}/src/lib.rs"; \
    done; \
    rm crates/moviepilot/src/lib.rs; \
    echo 'fn main() {}' > crates/moviepilot/src/main.rs; \
    cargo build --release --locked -p moviepilot; \
    rm -rf crates target/release/moviepilot target/release/deps/*moviepilot* target/release/deps/*mp_* \
        target/release/.fingerprint/moviepilot-* target/release/.fingerprint/mp-*

FROM rust-deps AS rust-build
COPY contracts contracts
COPY crates crates
RUN cargo build --release --locked -p moviepilot

FROM scratch AS backend
COPY --from=rust-build /src/target/release/moviepilot /moviepilot


# ---------------------------------------------------------------- 外部文件

FROM base AS fetch
COPY docker/fetch.py /fetch.py

# 前端取自 fork 仓的 Release。
FROM fetch AS frontend-release
ARG FRONTEND_REPO=samir2015dzh/MoviePilot-Frontend
ARG FRONTEND_VERSION=v3.3.1
ARG FRONTEND_SHA256=""
RUN python3 /fetch.py --unzip "https://github.com/${FRONTEND_REPO}/releases/download/${FRONTEND_VERSION}/dist.zip" \
        /public "${FRONTEND_SHA256}"

FROM scratch AS frontend
COPY --from=frontend-release /public /

# 站点资源包按固定提交下载；进镜像，不进 git 仓。运行后由主程序自己更新。
FROM fetch AS resources
ARG TARGETARCH
ARG RESOURCES_REF=5c2ef031fec00bf2a71c8eccb73d4809f7b17ec7
RUN set -eu; \
    case "${TARGETARCH}" in \
        amd64) suffix=x86_64-linux-gnu ;; \
        arm64) suffix=aarch64-linux-gnu ;; \
        *) echo "不支持的架构：${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    base="https://raw.githubusercontent.com/jxxghp/MoviePilot-Resources/${RESOURCES_REF}/resources.v3"; \
    for file in user.sites.v3.bin "sites.cpython-314-${suffix}.so"; do \
        python3 /fetch.py "${base}/${file}" "/resources/${file}"; \
    done

# 内置插件的图标：接口给的是文件名，前端到 /plugin_icon/ 下取。文件名与各插件声明的一致由 docker/tests/control.sh 核对。
FROM fetch AS icons
ARG PLUGINS_REF=234c794bb95e9f07ec3094792b936eb786bf9af2
RUN set -eu; \
    base="https://raw.githubusercontent.com/jxxghp/MoviePilot-Plugins/${PLUGINS_REF}/icons"; \
    for file in Chrome_A Element_A Youtube-dl_B database download seed signin statistic teamwork upload words; do \
        python3 /fetch.py "${base}/${file}.png" "/icons/${file}.png"; \
    done


# ---------------------------------------------------------------- 辅助进程的 Python 环境

FROM base AS venv
COPY docker/requirements.txt /requirements.txt
RUN python3 -m venv --without-pip /opt/venv \
    && pip --python /opt/venv/bin/python3 install --disable-pip-version-check --no-cache-dir --no-deps \
        --require-hashes --only-binary :all: -r /requirements.txt


# ---------------------------------------------------------------- 最终镜像

FROM base AS final

ENV LANG=C.UTF-8 \
    TZ=Asia/Shanghai \
    HOME=/moviepilot \
    CONFIG_DIR=/config \
    PUID=0 \
    PGID=0 \
    UMASK=000 \
    SITEBRIDGE_PYTHON=/opt/venv/bin/python3

# 换掉这个值就重新安装系统软件包，取得安全更新；CI 传入「年-周」。
ARG SYSTEM_REFRESH=unset

# pgdg 提供两个大版本的客户端：主程序按服务端版本选 /usr/lib/postgresql/<版本>/bin 下的工具。
RUN set -eu; \
    echo "系统软件包批次：${SYSTEM_REFRESH}"; \
    export DEBIAN_FRONTEND=noninteractive; \
    apt-get update; \
    apt-get upgrade -y --no-install-recommends; \
    apt-get install -y --no-install-recommends ca-certificates cron curl nginx tini; \
    install -d /usr/share/postgresql-common/pgdg; \
    curl -fsSL --retry 3 --max-time 60 https://www.postgresql.org/media/keys/ACCC4CF8.asc \
        -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc; \
    echo 'deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] https://apt.postgresql.org/pub/repos/apt trixie-pgdg main' \
        > /etc/apt/sources.list.d/pgdg.list; \
    apt-get update; \
    apt-get install -y --no-install-recommends postgresql-client-16 postgresql-client-18; \
    rm -rf /var/lib/apt/lists/* /var/log/apt /var/log/dpkg.log /etc/nginx/sites-enabled/default

COPY --from=venv /opt/venv /opt/venv
# Chromium 的系统库、字体与 Xvfb，清单由锁定版本的 Playwright 给出；浏览器内核不在这里下载。
RUN set -eu; \
    PYTHONDONTWRITEBYTECODE=1 /opt/venv/bin/python3 -m playwright install-deps chromium; \
    rm -rf /var/lib/apt/lists/* /var/log/apt /var/log/dpkg.log

RUN set -eu; \
    groupadd -r -g 918 moviepilot; \
    useradd -r -u 918 -g moviepilot -d "${HOME}" -s /bin/bash moviepilot; \
    install -d -o moviepilot -g moviepilot "${HOME}"; \
    install -d /var/cache/nginx /config

COPY docker/nginx.common.conf /etc/nginx/common.conf
COPY docker/nginx.template.conf docker/entrypoint.sh docker/healthcheck.sh /usr/local/lib/moviepilot/
COPY docker/control /usr/local/lib/moviepilot/control
COPY docker/moviepilot /usr/local/bin/moviepilot

# 资源目录沿用 Python 版的位置：主程序默认在自己所在目录的 app/application/site 下找。
COPY --from=resources /resources /app/app/application/site
COPY --from=frontend / /public
COPY --from=icons /icons /public/plugin_icon
COPY --from=backend /moviepilot /app/moviepilot
RUN test -s /public/index.html && /app/moviepilot precheck --help > /dev/null

EXPOSE 3000
VOLUME ["/config"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["/usr/local/lib/moviepilot/healthcheck.sh"]
# 不加 -g：停止信号只发给入口，由它等主程序收尾后再停 nginx。
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/lib/moviepilot/entrypoint.sh"]
