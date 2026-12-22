#!/usr/bin/env bash
# 路由登记表变化后重新生成接口文档与清单，再核对一遍（工单 #96）。
#
#   MOVIEPILOT_TEST_PG_URL=postgresql://... scripts/update_api_docs.sh
#
# 重写的文件：
#   docs/api-coverage.json                    已实现的接口
#   docs/p8-acceptance.md                     阶段验收清单里自动生成的部分
#   crates/mp-api/src/api_docs/openapi.gz     编进程序的接口文档
#
# 只用仓里的契约，不需要 Python 版。需要提交改动的文件。
set -euo pipefail
cd "$(dirname "$0")/.."

tests=(--test readonly_http --test parity_http --test api_docs_http)
MOVIEPILOT_UPDATE_COVERAGE=1 cargo test -p mp-api "${tests[@]}" file_is_current
# 接口文档在编译时读入，重新编译后不带更新变量跑全部核对。
cargo test -p mp-api --lib "${tests[@]}"
git status --short -- docs crates/mp-api/src/api_docs
