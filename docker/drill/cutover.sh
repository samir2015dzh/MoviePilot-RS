# shellcheck shell=sh
# 正式切换用的函数，说明见 docs/cutover.md。先设好 W（切换用的目录），再载入本文件。
# 只写 $W 目录；会改动正式环境的命令都写在文档里，不在这里。不删除任何文件。

# shellcheck disable=SC2034 # 文档里的命令用
OLD_IMAGE=moviepilot-python:before-rs
PG_MAJOR=18
# shellcheck source=/dev/null
[ ! -f "$W/cutover.env" ] || . "$W/cutover.env"

# 正式容器上由 compose 写的标签
label() { docker inspect -f "{{index .Config.Labels \"com.docker.compose.$1\"}}" "$PROD_APP"; }

# 正式库。备份与还原也用它，所以不是只读会话
db() { docker run --rm -i --network "$PROD_NET" --env-file "$W/secret/db.env" "postgres:$PG_MAJOR" "$@"; }

# 等 MoviePilot 就绪，端口取容器自己的 PORT
ready() {
    for _ in $(seq 600); do
        # shellcheck disable=SC2016 # 在容器里展开
        docker exec "$PROD_APP" sh -c 'curl -fsS -o /dev/null "http://127.0.0.1:${PORT:-3001}/health/ready"' 2> /dev/null && echo "就绪" && return 0
        sleep 0.5
    done
    echo "停：5 分钟没有就绪，看 docker logs $PROD_APP"
    return 1
}

# 与当初启动时相同的 compose 项目。去掉警告：口令里有 $ 时，警告会带出口令的片段
dc() (
    cd "$C_DIR" || exit 1
    [ -z "$C_ENV" ] || export COMPOSE_ENV_FILES="$C_ENV"
    export COMPOSE_FILE="$C_FILES" COMPOSE_PATH_SEPARATOR=,
    docker --log-level error compose -p "$C_PROJECT" --project-directory "$C_DIR" "$@"
)

# 解析后的 compose 配置含口令，只经管道交给检查程序，不显示
compose_check() {
    dc config --format json | compose_tool check "$C_SERVICE"
}
compose_tool() {
    docker run --rm -i --network none --entrypoint /opt/venv/bin/python3 -v "$W/tools:/tools:ro" "$NEW_IMAGE" -B /tools/compose.py "$@"
}

# 正在运行的容器与 compose 文件是不是一致：比较 compose 自己算的配置摘要
compose_same() {
    if [ "$(dc config --hash "$C_SERVICE" | cut -d' ' -f2)" = "$(label config-hash)" ]; then
        echo "compose 文件与正在运行的容器一致"
    else
        echo "停：compose 文件在容器启动之后改过，或不是用现在这个 compose 启动的"
        return 1
    fi
}

# compose_next <镜像>：把改好的文件写到 work/next.yml，列出与现在的不同，不动原文件
compose_next() {
    compose_tool edit "$C_SERVICE" "$1" < "$C_FILE" > "$W/work/next.yml" || return 1
    diff "$C_FILE" "$W/work/next.yml"
    return 0
}

# 同一个项目里别的容器：编号与启动时间不变，就没有被重建或重启
others() {
    docker ps -aq --filter "label=com.docker.compose.project=$C_PROJECT" | while read -r id; do
        docker inspect -f '{{index .Config.Labels "com.docker.compose.service"}} {{.Id}} {{.State.StartedAt}}' "$id"
    done | grep -v "^$C_SERVICE " | sort
}

# 容器、镜像里的变量名（不含值）与容器的挂载
names() { docker inspect -f '{{range .Config.Env}}{{println (index (split . "=") 0)}}{{end}}' "$1" | grep . | sort -u; }
mounts() { docker inspect -f '{{range .Mounts}}{{println .Type .Source "->" .Destination "可写" .RW}}{{end}}' "$PROD_APP" | grep . | sort; }
