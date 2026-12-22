# 外部 Agent 接入指南

MoviePilot 不再内置 LLM 编排。对话、规划与模型选择由外部 Agent（Claude Code、Codex、自建 Agent 等）
负责，MoviePilot 通过 MCP 提供分级业务工具、只读资源与诊断能力，并通过 Webhook 推送需要处理的事件。
连接、认证、工具分级与确认流程见 [MCP 接入说明](mcp-api.md)，本文只给出几个完整的任务配方。

## 1. 接入清单

1. 在「设置 → 系统」中复制 `API_TOKEN`，或由用户在个人资料中签发 `mpm_` 个人 MCP 密钥；
   需要收敛权限时为密钥设置 `read_only`、`scopes` 或 `operations` 白名单。
2. MCP 地址为 `https://<后端地址>/api/v1/mcp`，请求头 `X-API-KEY: <密钥>`。
3. 调用 `tools/list` 发现 `moviepilot_api_read`、`moviepilot_api_write`、`moviepilot_api_dangerous`
   及其它工具；`resources/list` 列出可读取的 Skill 文档（如 `moviepilot://skills/moviepilot-api/SKILL.md`）。
4. 写入与高危操作第一次调用会返回 `confirmation_required`，向用户说明影响并取得同意后，
   携带返回的 `confirmation_token` 以相同参数重试。
5. 排障时先用 `system.doctor` 读取自检结果，再用 `system.log.read` 按级别或关键字读取日志。

## 2. 配方：订阅优先 ADWeb 发布组（过滤规则组）

目标：电视剧订阅优先下载 ADWeb 组的 4K 资源，其次 ADWeb 1080P，再回落到普通 4K / 1080P。

1. 读取现有规则，避免重复创建：

   ```json
   {"name": "moviepilot_api_read", "arguments": {"operation_id": "filter.custom"}}
   ```

   内置规则标识（如 `4K`、`1080P`、`BLU`、`REMUX`）用 `filter.builtin` 查询。

2. 新建匹配发布组的自定义规则（`include` 为正则，匹配种子标题与副标题；需确认）：

   ```json
   {"name": "moviepilot_api_write", "arguments": {
     "operation_id": "filter.custom.add",
     "body": {"rule_id": "ADWEB", "name": "ADWeb 发布组", "include": "ADWeb"}
   }}
   ```

3. 组合规则组。`&` 为与、`|` 为或、`!` 为非、括号分组，`>` 从左到右表示优先级层级（需确认）：

   ```json
   {"name": "moviepilot_api_write", "arguments": {
     "operation_id": "filter.group.add",
     "body": {
       "name": "ADWeb 优先",
       "media_type": "tv",
       "rule_string": "ADWEB & 4K > ADWEB & 1080P > 4K & !BLU > 1080P & !BLU"
     }
   }}
   ```

4. 用真实标题验证命中层级，`rulegroup_name` 必须与 `filter.groups` 返回的名称一致：

   ```json
   {"name": "moviepilot_api_write", "arguments": {
     "operation_id": "filter.test",
     "query": {"rulegroup_name": "ADWeb 优先", "title": "Show.S01E01.2160p.WEB-DL.H265.AAC-Nest@ADWeb"}
   }}
   ```

5. 应用规则组，二选一：

   - 单个订阅：`subscription.update` 只提交 `id` 与 `filter_groups`，其余字段省略即保留原值。

     ```json
     {"name": "moviepilot_api_write", "arguments": {
       "operation_id": "subscription.update",
       "body": {"id": 42, "filter_groups": ["ADWeb 优先"]}
     }}
     ```

   - 全部新订阅的默认值：先用 `config.system.describe` 读取 `SubscribeFilterRuleGroups` 的当前值与
     `revision`，再追加规则组，并回传 `expected_revision` 防止覆盖并发修改：

     ```json
     {"name": "moviepilot_api_write", "arguments": {
       "operation_id": "config.system.update",
       "body": {
         "setting_key": "SubscribeFilterRuleGroups",
         "operation": "upsert_list_item",
         "value": "ADWeb 优先",
         "expected_revision": "<describe 返回的 revision>"
       }
     }}
     ```

6. 用 `filter.groups`（`include_usage=true`）确认规则组已被目标订阅或默认设置引用。

删除规则或规则组属于 `moviepilot_api_dangerous`；被订阅引用的规则组应先解除引用再删除。

## 3. 整理失败 AI 队列

管理员在「设置 → 系统 → 高级设置 → 实验室」开启「整理失败进入 AI 队列」（`TRANSFER_AI_QUEUE_ENABLE`）后：

- 识别或规划阶段的整理失败、且没有文件副作用、仍有重试预算的持久任务会自动入队（`origin=auto`）；
- 其它失败的通知中出现「加入 AI 队列」按钮，用户点击后入队（`origin=manual`），按钮变为「已进入 AI 队列」；
- 入队与转人工时，如已配置 Webhook，会推送事件（见下一节）。

队列条目状态：`pending`（待认领）、`claimed`（租约中）、`resolved`（已处理）、`declined`（放弃）、
`manual_review`（转人工）。处理流程：

1. **列出**：`transfer.ai_queue.list`（read），`query.status` 默认 `pending`，可传逗号分隔的多个状态或 `all`；
   `since` 是排他主键游标，`limit` 1–100。每个条目包含 `history`（标题、类型、季集、源/目标路径、
   `errmsg`、`failure_stage` 等）、`attempts`、`max_attempts` 与 `remaining_retry_budget`。
2. **认领**：`transfer.ai_queue.claim`（write，不逐次确认），`path_params.history_id` 为失败历史主键，
   `body` 可选 `owner`（展示用名称）与 `lease_seconds`（60–3600，默认 900）。响应包含一次性
   `claim_token`；条目已被他人认领且租约未过期时返回 HTTP 409，应换下一条。租约到期仍未回写的条目
   保持 `claimed` 但可被再次认领（`status=claimed` 且 `claim_expires_at` 已过），每次到期计一次处理次数，
   达到上限时转 `manual_review`。
3. **分析**：按 `transfer-failed-retry` Skill（`moviepilot://skills/transfer-failed-retry/SKILL.md`）
   核实源文件（`storage.list`）、媒体身份（`media.recognize` / `media.search` / `media.detail`）与季集，
   并用 `transfer.file` 的 `preview=true` 预览目标位置。
4. **回写**：`transfer.ai_queue.resolve`（write，不逐次确认），`path_params.history_id`，`body` 必填
   `claim_token`、`idempotency_key`（调用方生成，同一键重放返回首次结果并标记 `replayed=true`）与 `action`：
   - `replan`：另需 `settlement_revision`（取认领结果中的值）、`media_source`、`media_id`、`media_type`
     （`movie`/`tv`），可选 `season`、`episode`。宿主复用持久任务的重新规划路径，保留原任务证据与重试预算；
     被拒绝时 `accepted=false`，计一次处理并回到 `pending`，达到 `max_attempts` 后转 `manual_review`。
   - `skip`：不是媒体或无需整理，附 `note`。
   - `manual`：身份不确定、存在文件副作用、存储或权限故障等需要人工处理的情况，附 `note`。

`replan` 受理只代表已重新排队，不代表文件已整理完成；之后用 `transfer.history` 核验最终状态。

## 4. Webhook 推送

在同一「实验室」页填写「整理事件 Webhook 地址」（`TRANSFER_WEBHOOK_URL`）与「Webhook 签名密钥」
（`TRANSFER_WEBHOOK_SECRET`）。两者只保存在实例配置中，不写入事件载荷、Outbox 记录或日志；
地址留空即不推送。

### 事件

| `event` | 触发时机 | `data` |
| --- | --- | --- |
| `transfer.failed` | 每次整理失败结算 | `history_id`、`download_hash`、`downloader`、`file`（`storage`/`path`/`name`/`size`）、`media`（`title`/`year`/`type`/`tmdb_id`/`douban_id`/`season_episode`）、`error`、`failure_stage` |
| `transfer.ai_queue.enqueued` | 条目进入 AI 队列 | 与 `transfer.ai_queue.list` 的条目相同（不含 `claim_token`） |
| `transfer.ai_queue.manual_review` | 条目转人工复核 | 同上 |

事件只是提示，处理前应重新调用 `transfer.ai_queue.list` 或 `transfer.history` 读取最新状态。

### 请求格式

```http
POST <TRANSFER_WEBHOOK_URL>
Content-Type: application/json; charset=utf-8
User-Agent: MoviePilot-Webhook/1
X-MoviePilot-Event: transfer.ai_queue.enqueued
X-MoviePilot-Delivery: transfer.ai_queue.enqueued:5:1:2026-12-06T00:00:00.000000+00:00
X-MoviePilot-Timestamp: 1796428800
X-MoviePilot-Signature: sha256=<hex>

{"data":{...},"delivery_id":"transfer.ai_queue.enqueued:5:1:2026-12-06T00:00:00.000000+00:00","event":"transfer.ai_queue.enqueued","occurred_at":"2026-12-06T00:00:00.000000+00:00"}
```

- 请求体是按键排序、无多余空白的 UTF-8 JSON：`{event, delivery_id, occurred_at, data}`。
- `X-MoviePilot-Delivery` 与 `delivery_id` 相同，同一事件重试时保持不变，接收方应据此去重。
- 配置了密钥时，`X-MoviePilot-Signature` 为 `sha256=` 加上
  `HMAC-SHA256(secret, "<X-MoviePilot-Timestamp>.<原始请求体字节>")` 的十六进制摘要；未配置密钥时不发送该头。

签名必须基于收到的原始字节计算，不要先解析再重新序列化 JSON。

### 投递与重试

- 事件先写入 Outbox，再由后台派发器投递；进程重启后未完成的投递会继续。
- 每次请求超时 10 秒，不跟随重定向，不使用系统代理环境变量。只有 2xx 视为成功；3xx、4xx、5xx 与网络错误都会重试。
- 最多尝试 5 次，失败后按 `2^(第几次-1)` 秒退避（1、2、4、8 秒，单次上限 3600 秒），第 5 次仍失败进入死信，不再投递。
- 错误记录只保留状态码等摘要，不包含地址或密钥。
