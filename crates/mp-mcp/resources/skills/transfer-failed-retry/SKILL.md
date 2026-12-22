---
name: transfer-failed-retry
version: 9
description: >-
  Work the MoviePilot failed-transfer AI queue: claim a failed transfer with a lease,
  verify media identity and season/episode, then resolve it by safely replanning the
  durable recognition rejection, skipping it, or handing it to manual review.
allowed-tools: moviepilot_api_read moviepilot_api_write
allowed-api-operations: >-
  transfer.ai_queue.list transfer.ai_queue.claim transfer.ai_queue.resolve transfer.history
  transfer.history.replan media.recognize media.search media.detail media.seasons storage.list
  transfer.file
---

# Transfer Failed Retry

Use structured MoviePilot API operations only and discover their current schemas.
Read operations go through `moviepilot_api_read`; `transfer.ai_queue.claim`,
`transfer.ai_queue.resolve`, `transfer.history.replan` and a non-preview
`transfer.file` go through `moviepilot_api_write`. A call on the wrong tool is
rejected with `wrong_tool_tier`.

## AI Queue Flow

Failed transfers enter the queue automatically (when `TRANSFER_AI_QUEUE_ENABLE`
is on) or when a user taps 「加入 AI 队列」 in the failure notification. A webhook
`transfer.ai_queue.enqueued` event may announce new items; always re-read the queue
rather than trusting the event body.

1. List pending items with `transfer.ai_queue.list` (`status=pending`, optional
   `since` cursor). Each item carries the failed history context, `attempts`,
   `max_attempts` and the remaining retry budget.
2. Claim exactly one item with `transfer.ai_queue.claim` before analysis. Keep the
   returned `claim_token`; the lease expires after `lease_seconds` (default 900).
   A conflict means another agent owns it or it went to manual review: move on.
3. Analyze the history as in the Required Flow below.
4. Resolve with `transfer.ai_queue.resolve` using the `claim_token` and a fresh
   `idempotency_key`. Retrying the same key returns the first result unchanged.
   - `replan`: verified `settlement_revision`, `media_source`, `media_id`,
     `media_type` (`movie`/`tv`) and optional `season`/`episode`. A rejected
     replan counts one attempt and returns the item to `pending`, or to
     `manual_review` once attempts reach the limit.
   - `skip`: the file is not media or should not be organized; give a `note`.
   - `manual`: uncertain identity, file-effect evidence, storage faults, or
     anything needing a human; give a `note`.

## Required Flow

1. Inspect the exact history from the claimed item. Record source/storage,
   destination, mode, identity, season/episode, status, error, and durable task
   context. Never act on another record.
2. Verify source availability with `storage.list`. Resolve with `manual` for
   missing files, storage/permission/configuration faults, uncertain effects, or
   exhausted retry budgets. Do not delete targets or change global rules.
3. Analyze the filename and error. Verify identity with `media.recognize` or
   `media.search`, and check TV season/episode with `media.detail` or
   `media.seasons`. Do not reuse a wrong failed identification unchanged.
   `Season 2 - 03` requires verifying S02E03 rather than assuming S01.
4. Preview with `transfer.file` and `preview=true` using the original source,
   destination, mode, and verified identity and season/episode. Inspect the
   preview before submitting any correction.
5. Replan only failed planning rejections with no file effects. Replanning keeps
   the task, original plan/step evidence, settlement receipts, source
   deduplication, and consumed retry budget. Never use history deletion, ordinary
   redo, a non-preview `transfer.file`, target cleanup, or evidence deletion to
   bypass a durable task's checks.
6. Report verified corrections, accepted/queued replans, and remaining blockers
   accurately. A queued replan is not a completed transfer; confirm the final
   state later with `transfer.history`.

Outside the queue, a user may ask for a direct correction: use
`transfer.history.replan` with the same verified fields plus the history's
`task_id`.

## 回写输入

将失败历史 ID 放在 `path_params.history_id`，认领返回的 `claim_token` 与新生成的
`idempotency_key` 放在 `body`。`settlement_revision` 取认领结果中的
`settlement_revision`；`media_source`、`media_id` 和 `media_type` 必须使用同一次
媒体查询核实的值，预览与回写保留相同的身份及季集。`media_type` 使用 `movie`
或 `tv`。重新规划会清空旧识别结果并按提交的来源原生标识直接查询。

以下示例的历史 ID、令牌、幂等键、结算版本和媒体身份均须替换为本次查询的实际值。

```json
{
  "operation_id": "transfer.ai_queue.resolve",
  "path_params": {"history_id": 123},
  "body": {
    "claim_token": "token-from-claim",
    "idempotency_key": "resolve-123-attempt-1",
    "action": "replan",
    "settlement_revision": 1,
    "media_source": "themoviedb",
    "media_id": "117061",
    "media_type": "tv",
    "season": 2,
    "episode": 3,
    "note": "文件名 Season 2 - 03 核实为 S02E03"
  }
}
```
