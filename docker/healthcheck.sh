#!/bin/sh
# 主程序就绪才算健康；端口取入口实际使用的值。
port=$(cat /run/moviepilot/port 2> /dev/null) || exit 1
exec curl -fsS -o /dev/null "http://127.0.0.1:${port}/health/ready"
