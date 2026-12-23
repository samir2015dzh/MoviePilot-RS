#!/bin/bash
# 生成并核对要推送的镜像名。只允许 <用户名>/moviepilot-rs，标签只允许 beta 与「版本号-提交短号」：
# moviepilot、moviepilot-v3、moviepilot-v3t 是正在使用的 Python 版镜像，可能会被自动拉取，不能覆盖；
# latest 在正式切换（#112）之前不打。
#
#   image-ref.sh <用户名> <版本号> <完整提交号>   逐行输出要推送的完整名称
#   image-ref.sh --check <完整名称>               推送前再核对一次
set -euo pipefail

fail() {
    echo "::error::$1" >&2
    exit 1
}

check() {
    [[ "$1" =~ ^[a-z0-9]+([._-][a-z0-9]+)*/moviepilot-rs:(beta|[0-9]+\.[0-9]+\.[0-9]+-[0-9a-f]{7})$ ]] ||
        fail "镜像名不在允许范围内，只能推送 moviepilot-rs 的 beta 与版本标签"
}

if [ "${1:-}" = "--check" ]; then
    check "${2:-}"
    exit 0
fi
[ $# -eq 3 ] || fail "用法：image-ref.sh <用户名> <版本号> <完整提交号>"
[ -n "$1" ] || fail "没有 Docker Hub 用户名，请在仓库的 Actions 密钥里设置 DOCKER_USERNAME 与 DOCKER_PASSWORD"
[[ "$3" =~ ^[0-9a-f]{40}$ ]] || fail "提交号应为 40 位十六进制"
for tag in "$2-${3:0:7}" beta; do
    ref="$1/moviepilot-rs:${tag}"
    check "${ref}"
    printf '%s\n' "${ref}"
done
