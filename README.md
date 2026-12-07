# MoviePilot-RS

MoviePilot 后端的 Rust 重写，基于个人精简版 fork（samir2015dzh/MoviePilot v3，精简工单 #1–#21 已完成）。

- 目标：在保持现有数据库结构与前端 API 兼容的前提下，用 Rust 替换 Python 后端，显著降低常驻内存。
- 前端继续使用 samir2015dzh/MoviePilot-Frontend，不改动。
- 闭源站点资源包与浏览器仿真由常驻 Python 辅助进程承载（替身模块），其余全部由 Rust 实现。
- 数据库只支持 PostgreSQL。

计划、决策与工单记录在私有交接仓库 MoviePilot-handover（`plans/2026-12-07-rust-rewrite-plan.md`）。

## 许可

GPL-3.0，与上游 MoviePilot 及复用的 moviepilot-rust 代码一致。
