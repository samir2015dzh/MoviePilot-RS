# MoviePilot-RS

MoviePilot 后端的 Rust 重写，基于个人精简版 fork（samir2015dzh/MoviePilot v3，精简工单 #1–#21 已完成）。

- 目标：在保持现有数据库结构与前端 API 兼容的前提下，用 Rust 替换 Python 后端，显著降低常驻内存。
- 前端继续使用 samir2015dzh/MoviePilot-Frontend，不改动。
- 闭源站点资源包与浏览器仿真由常驻 Python 辅助进程承载（替身模块），其余全部由 Rust 实现。
- 数据库只支持 PostgreSQL。

计划、决策与工单记录在私有交接仓库 MoviePilot-handover（`plans/2026-12-07-rust-rewrite-plan.md`）。

## 结构

cargo workspace，crate 按分层放在 `crates/`：

| crate | 职责 |
|---|---|
| `mp-core` | 公共定义（目前只有版本号） |
| `mp-config` | 部署配置：字段全集、环境变量 / `app.env` / secrets 来源、类型转换、回写 `app.env`、遗留 `DB_TYPE` 检查，与 Python 版逐项对拍 |
| `mp-log` | 日志：tracing 层，文件与控制台格式、按大小滚动、插件与作用域日志路由、运行期等级调整，与 Python 版逐字节对拍 |
| `mp-http` | HTTP 客户端基础设施（reqwest）：代理（含 SOCKS）、UA、超时、重试、证书校验、Cookie、请求头、响应解码，对应 Python `RequestUtils` |
| `mp-db` | 数据库层（目前只嵌入 `contracts/schema` 的结构基线，sqlx 接管见 #25） |
| `mp-api` | axum 路由（目前只有 `/health/live`、`/health/ready`） |
| `moviepilot` | 可执行文件 |

`contracts/` 是从 Python 版导出的契约基准，见其中的 README。

## 开发

工具链由 `rust-toolchain.toml` 固定，rustup 会自动安装。提交前跑与 CI 相同的检查：

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo deny check advisories bans licenses sources
python3 scripts/check_contracts.py
```

需要数据库的测试读取 `MOVIEPILOT_TEST_PG_URL`（可建库的管理连接串，只连一次性实例）。

本地运行（配置目录默认是可执行文件旁的 `config/`，secrets 目录默认 `/run/secrets`，本地建议显式指定）：

```bash
CONFIG_DIR=/tmp/moviepilot-config MOVIEPILOT_SECRETS_DIR=false HOST=127.0.0.1 PORT=3001 cargo run -p moviepilot
```

## 许可

GPL-3.0，与上游 MoviePilot 及复用的 moviepilot-rust 代码一致。
