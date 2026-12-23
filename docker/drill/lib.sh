# shellcheck shell=sh
# 演练用的函数，由 drill.env 载入，说明见 docs/drill.md。
# 只操作名字以 mpdrill 开头的容器与网络，只写 $D 目录；不删除任何文件。

NET=mpdrill-net
APP=mpdrill-app
PG=mpdrill-pg
OLD_IMAGE=mpdrill-old:drill
ROUND=$(cat "$D/work/round" 2> /dev/null || echo r1)
# 每一遍的副本库、配置与空目录各在自己的子目录里
R=$D/$ROUND

die() {
    echo "停：$*" >&2
    return 1
}

quiet() { "$@" > /dev/null; }

now() { date +%s; }

# timed <名称> <命令…>：运行命令，把秒数记到 report/times.txt 并显示（走标准错误，不混进命令的输出）
timed() {
    timed_name=$1
    shift
    timed_from=$(now)
    "$@"
    timed_code=$?
    printf '%s\t%s\t%s 秒\t退出码 %s\n' "$ROUND" "$timed_name" "$(($(now) - timed_from))" "$timed_code" | tee -a "$D/report/times.txt" >&2
    return $timed_code
}

# 用新镜像里的 Python 跑 drill.py，用完即删。TOOL_NET 指定网络，默认是演练网络
tool() {
    # 演练网络里不转发域名查询，与主容器相同；别的网络用它自己的设置
    tool_dns='--dns 127.0.0.1'
    [ -z "$TOOL_NET" ] || tool_dns=''
    # shellcheck disable=SC2086 # 为空时不能留下空参数
    docker run --rm -i --network "${TOOL_NET:-$NET}" $tool_dns --entrypoint /opt/venv/bin/python3 -e SUBNET="$SUBNET" -e EXTERNAL="$EXTERNAL" \
        -v "$D/tools:/tools:ro" -v "$D/secret:/secret" -v "$D/work:/work" -v "$D/report:/report" "$NEW_IMAGE" -B /tools/drill.py "$@"
}

# 正式库：会话是只读的，地址与口令来自 secret/prod-db.env
proddb() {
    docker run --rm -i --network "$PROD_NET" --env-file "$D/secret/prod-db.env" "postgres:$PG_MAJOR" "$@"
}

# 副本库
copydb() {
    docker run --rm -i --network "$NET" --env-file "$D/secret/copy-db.env" "postgres:$PG_MAJOR" "$@"
}

start_pg() {
    mkdir -p "$R/pg" "$R/before"
    docker run -d --name "$PG" --network "$NET" --env-file "$D/secret/pg.env" -e PGDATA=/data/pgdata -v "$R/pg:/data" \
        "postgres:$PG_MAJOR" > /dev/null || return 1
    for _ in $(seq 60); do
        docker exec "$PG" pg_isready -q -h 127.0.0.1 && echo "副本库已就绪" && return 0
        sleep 1
    done
    die "副本库 60 秒内没有就绪，看 docker logs $PG"
}

# 用 seed/ 里的配置还原一份，去掉其中的数据库地址，并建立空的媒体目录
restore_config() {
    [ ! -e "$R/config" ] || die "$R/config 已经存在" || return 1
    mkdir -p "$R/config" "$R/mnt"
    docker run --rm --network none --entrypoint sh -v "$D/seed:/seed:ro" -v "$R/config:/config" "$NEW_IMAGE" -c '
        tar -xzf /seed/config.tar.gz -C /config || exit 1
        [ ! -f /config/app.env ] || sed -i "/^[[:space:]]*DB_POSTGRESQL_/d" /config/app.env' || return 1
    # 单独挂载的目录，加上设置里的下载目录与媒体库目录，都建成空的
    copydb psql -XAt < "$D/tools/directories.sql" > "$D/work/directories.txt" || return 1
    cat "$D/work/mounts.txt" "$D/work/directories.txt" | while IFS= read -r path; do
        case "$path" in
            *..*) ;;
            /*) mkdir -p "$R/mnt$path" ;;
        esac
    done
    chown -R "$RUN_AS" "$R/mnt"
    echo "配置副本与空的媒体目录已就绪"
}

# 隔离确认通过时记下了网络的编号；网络重建过就要重新确认
isolated() {
    [ -s "$D/work/isolated" ] && [ "$(cat "$D/work/isolated")" = "$(docker network inspect -f '{{.Id}}' "$NET")" ]
}

ready() { docker exec "$APP" curl -fsS -o /dev/null http://127.0.0.1:3001/health/ready 2> /dev/null; }

wait_ready() {
    for _ in $(seq 1200); do
        ready && return 0
        [ "$(docker inspect -f '{{.State.Running}}' "$APP")" = true ] || die "容器已退出，看 docker logs $APP" || return 1
        sleep 0.5
    done
    die "10 分钟没有就绪，看 docker logs $APP"
}

# run_app <镜像> <docker run 的参数…>：固定用演练网络、副本的变量、副本的配置与空的媒体目录
run_app() {
    isolated || die "隔离确认没有通过，或网络重建过。先做第 4 步" || return 1
    run_image=$1
    shift
    set -- "$@" -v "$R/config:/config"
    while IFS= read -r path; do
        set -- "$@" -v "$R/mnt$path:$path"
    done < "$D/work/mounts.txt"
    # shellcheck disable=SC2086 # RUN_COMMAND 为空时不能留下空参数
    docker run --name "$APP" --network "$NET" --dns 127.0.0.1 --env-file "$D/secret/app.env" "$@" "$run_image" $RUN_COMMAND
}

launch() {
    RUN_COMMAND=''
    run_app "$1" -d --restart no --stop-timeout 180 > /dev/null && wait_ready
}

# start_app old|new：在副本上启动旧版或新版，等到就绪
start_app() {
    case "$1" in
        old) timed "启动旧版到就绪" launch "$OLD_IMAGE" ;;
        new) timed "启动新版到就绪" launch "$NEW_IMAGE" ;;
        *) die "用法：start_app old 或 start_app new" ;;
    esac
}

# 停止主容器，日志存到 logs/，再删掉容器（数据都在 $R 里）
stop_app() {
    timed "停止" quiet docker stop -t 180 "$APP" || return 1
    echo "容器退出码 $(docker inspect -f '{{.State.ExitCode}}' "$APP")"
    docker logs "$APP" > "$D/logs/$ROUND-$(date +%H%M%S).log" 2>&1
    docker rm "$APP" > /dev/null
}

# 切换前检查：不启动服务、不写任何东西，用完即删。不用只读挂载，否则「目录」一项会把每个目录都报成不能写
precheck() {
    RUN_COMMAND=precheck
    run_app "$NEW_IMAGE" --rm > "$D/report/$ROUND-precheck.txt" 2>&1
    precheck_code=$?
    cat "$D/report/$ROUND-precheck.txt"
    echo "退出码 $precheck_code"
}

# 在副本库里建一个临时管理员，口令只在 secret/admin.txt，不需要知道原来用户的口令
make_admin() {
    { read -r admin && read -r password; } < "$D/secret/admin.txt"
    hash=$(printf "CREATE EXTENSION IF NOT EXISTS pgcrypto; SELECT crypt('%s', gen_salt('bf', 12));" "$password" |
        copydb psql -XqAt -v ON_ERROR_STOP=1 -d postgres) || return 1
    # pgcrypto 写的前缀是 $2a$，换成两版自己写的 $2b$
    hash="\$2b\$$(printf '%s' "$hash" | cut -c5-)"
    copydb psql -Xq -v ON_ERROR_STOP=1 -v name="$admin" -v hash="$hash" << 'SQL' && echo "已在副本库里建立临时管理员"
INSERT INTO "user" (name, hashed_password, is_active, is_superuser, permissions, settings, notification_identity)
VALUES (:'name', :'hash', true, true, '{}', '{}', md5(random()::text));
SQL
}

# snap 记录每张表的行数与摘要，pages 记录各页面的条数与摘要；compare <db|pages> <先> <后> 列出两次记录不同的行
snap() {
    copydb psql -Xq < "$D/tools/snapshot.sql" > "$D/report/$ROUND-db-$1.txt" && echo "已记录 report/$ROUND-db-$1.txt"
}
pages() { tool pages "/report/$ROUND-pages-$1.txt"; }
compare() {
    diff "$D/report/$ROUND-$1-$2.txt" "$D/report/$ROUND-$1-$3.txt" && echo "两次完全相同"
    return 0
}

memory() {
    {
        echo "$ROUND $1：$(docker stats --no-stream --format '{{.MemUsage}}' "$APP")"
        docker exec "$APP" sh -c 'for d in /proc/[0-9]*; do
            n=$(tr "\0" " " < "$d/cmdline" 2> /dev/null | cut -c1-60)
            [ -z "$n" ] || awk -v n="$n" "/^VmRSS/ && \$2 > 5000 {printf \"  %d MB  %s\n\", \$2 / 1024, n}" "$d/status" 2> /dev/null
        done; true' | sort -k1,1rn
    } | tee -a "$D/report/memory.txt"
}
