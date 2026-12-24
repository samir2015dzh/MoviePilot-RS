---
name: database-operation
version: 26
description: >-
  Use this skill when you need to inspect, query, maintain, or carefully modify
  the MoviePilot database through the admin-only database_operation tool, which
  connects with MoviePilot's own settings and never needs database passwords or
  connection strings in the prompt. Applicable scenarios
  include data statistics, counts, aggregations, inspecting or fixing records,
  cleanup requests, and questions like "how many downloads", "show site stats",
  "delete old records", or "why is this subscription stuck".
allowed-tools: database_operation
---

# Database Operation

Use the `database_operation` tool for all database access. It is hidden unless an
administrator enables `MCP_DATABASE_TOOL_ENABLE`, and only unrestricted
administrator keys can call it. Do not extract database passwords, API tokens, or
full PostgreSQL DSNs from the prompt.

## Scope And Boundaries

This skill is the direct SQL boundary. It is appropriate when the agent must
inspect records, run data statistics, repair stuck state, or perform an
explicitly requested database update.

Prefer safer product surfaces first:

| Request | Preferred skill |
|---|---|
| Normal MoviePilot product operation | `moviepilot-api` structured operations |
| Operation outside the structured API catalog | A more specific Skill or explicit unsupported result |
| Slash commands or plugin/system command dispatch | `command-dispatch` |
| Manual file organization | `organize-files` |
| Retry failed transfer history records | `transfer-failed-retry` |

Use this skill as the final fallback for data access or mutation. It may run
`SELECT`, `INSERT`, `UPDATE`, `DELETE`, and schema-changing statements through
the tool, but broad or destructive writes still require explicit user
authorization.

System settings have two managed sources and should not normally be edited here:

- Runtime `Settings` variables are queried and updated by `moviepilot-api`
  operations `config.system.get` / `config.system.update`; updates perform type
  conversion and persist to `app.env`.
- `SystemConfigKey` values are stored in the database `systemconfig` table, but
  the same API operations must be preferred because they enforce registered
  keys, value normalization, secret redaction, and
  configuration-change events.

Use direct SQL against `systemconfig` only for an explicitly authorized repair
when the managed API cannot complete the operation. The tool blocks any
statement that reads or writes `systemconfig` until you pass `show_secrets=true`, so
inspect the exact row first, avoid broad writes, and verify the managed API can
read the repaired value.

## Calls

```json
{"action": "tables", "arguments": {}}
{"action": "schema", "arguments": {"table_name": "downloadhistory"}}
{"action": "query", "arguments": {"sql": "SELECT COUNT(*) AS total FROM downloadhistory"}}
{"action": "write", "arguments": {"sql": "UPDATE subscribe SET state = 'S' WHERE id = 123"}}
```

`query` with `write=true` is also supported for compatibility, but prefer `write` for
`INSERT`, `UPDATE`, `DELETE`, and schema changes. Both require confirmation.

Statements that touch a credential table are rejected until you add
`show_secrets=true` and confirm, in read and write mode alike. The credential tables are
`systemconfig`, `site`, `user`, `userconfig`, `passkey`, `mcpapikey`, `channelbinding`,
`plugindata`, `plugininstance`, `outboxmessage`, `message`, `downloadfailure`,
`subscriptionsearchtask`, `subscriptionsearchbatch`, `subscriptionsitebudget`,
`webpushsubscription`, `widgetregistration`, `agentchat`, `agenttask`, `agenttaskrun`,
`agentinvocation`, `channelinboundreceipt`, `channelruletaskgrant`, `workflow`.
The gate is per table, not per column, so even a count over one of them needs the flag.
Prefer `moviepilot-api` operations for settings, sites, and users: they redact secrets
for you. Pass the flag only for an explicitly authorized inspection or repair.

## Workflow

1. Prefer existing MoviePilot tools or APIs for normal product workflows.
2. Use this skill for direct database inspection only when no existing tool covers the request.
3. For unknown schema, run `tables` first, then `schema <table>`.
4. For `SELECT` queries, execute directly with a narrow projection and an explicit `LIMIT` when reading rows.
5. For `INSERT`, `UPDATE`, `DELETE`, `DROP`, `ALTER`, `TRUNCATE`, `CREATE`, or `REPLACE`, use `write` and report the affected row count.

## Built-in Safety

- `query` runs in a read-only database transaction that is always rolled back.
- `write` executes data updates and schema-changing statements directly.
- `query` with `write=true` remains available as a compatibility alias for write statements.
- Multiple SQL statements in one invocation are rejected.
- Keywords and semicolons inside SQL literals, quoted identifiers, and comments
  do not change a query into a write or a multi-statement request. Unclosed
  lexical structures remain invalid.
- Plain `SELECT` queries get a default `LIMIT 100` if no limit is present.
- The credential tables listed above stay unreadable and unwritable until you pass
  `show_secrets=true` and confirm. The check follows the tables a statement really
  touches, through views, functions, partitions, and quoted identifiers, so spelling the
  name differently does not avoid the gate. All other tables stay directly readable.
- Functions that reach server files, other databases or server control, and
  `COPY` to or from files or programs, are rejected.
- Results are returned exactly as stored. The agent may use sensitive values
  internally when needed, but must not echo secrets in the final user-facing
  response unless the user explicitly asks to inspect that value.

## Safety Rules

1. Confirm before destructive or broad write operations when the user has not already clearly authorized the exact change.
2. Suggest a backup before destructive operations such as `DELETE`, `DROP`, or `TRUNCATE`.
3. Never run `UPDATE` or `DELETE` without a `WHERE` clause unless the user explicitly intends to affect all rows.
4. Raw secrets, cookies, passkeys, hashed passwords, OTP secrets, API keys, or tokens may appear in tool output. Use them only for the requested operation and avoid repeating them in the final response unless explicitly requested. Never add `show_secrets=true` to widen a search for a value another surface can already report.
5. Keep output small. Summarize large results instead of dumping them.

## Core Tables

`tables` returns the tables that exist in the current instance. The catalog below covers every MoviePilot ORM table plus Alembic metadata. Always treat the live `schema <table>` result as authoritative.

### `alembic_version`
- Purpose: Records the Alembic migration revision currently applied to the database.
- Useful queries: Diagnosing startup migration failures or a database/code revision mismatch.
- Write boundary: Never edit it directly; advance or roll back revisions only through Alembic.
- Columns: `version_num`

### `channelauthorization`
- Purpose: Stores per-instance channel authorization, approval state, scopes, and immutable business ownership.
- Useful queries: Inspecting requests, member capabilities, suspension, and legacy whitelist migration.
- Write boundary: Owned by channel authorization; never bypass approval, account linking, or live revocation with direct writes.
- Columns: `id`, `notification_id`, `channel`, `sender_id`, `display_name`, `status`, `role`, `scopes`, `user_id`, `user_identity`, `linked_user_id`, `created_at`, `updated_at`, `origin`, `reviewed_by`, `aliases`

### `channelbinding`
- Purpose: Stores web-initiated one-time channel binding digests and their five-minute expiry.
- Useful queries: Checking expiry or consumption without reading or reconstructing the original binding code.
- Write boundary: Consumed atomically by two-sided identity verification; never extend expiry, forge digests, or replace owners directly.
- Columns: `id`, `user_id`, `user_identity`, `expires_at`

### `downloadfailure`
- Purpose: Stores stable fingerprints, media/torrent context, errors, and retry scheduling for failed downloads.
- Useful queries: Analyzing failure causes, retry counts, next retry time, and affected media or sites.
- Write boundary: Owned by download-failure compensation; retry or clean records through its business API.
- Columns: `id`, `fingerprint`, `type`, `title`, `year`, `media_source`, `media_id`, `seasons`, `episodes`, `site`, `site_name`, `torrent_id`, `torrent_name`, `torrent_size`, `downloader`, `source`, `error_message`, `retry_count`, `first_failed_at`, `last_failed_at`, `next_retry_at`

### `downloadfiles`
- Purpose: Maps downloader task hashes to full paths, save directories, relative files, and active state.
- Useful queries: Finding task files by downloader/download_hash or diagnosing savepath associations.
- Write boundary: Maintained by download and transfer flows; do not manually change state or path mappings.
- Columns: `id`, `downloader`, `download_hash`, `fullpath`, `savepath`, `filepath`, `torrentname`, `state`

### `downloadhistory`
- Purpose: Stores media identity, torrent, downloader, user, and recognition context for submitted downloads.
- Useful queries: Reviewing download history or tracing a media identity or hash back to its source.
- Write boundary: Written by the download use case; delete or correct records through the download-history API.
- Columns: `id`, `path`, `type`, `title`, `year`, `media_source`, `media_id`, `seasons`, `episodes`, `image`, `poster`, `downloader`, `download_hash`, `torrent_name`, `torrent_description`, `torrent_site`, `userid`, `username`, `channel`, `date`, `note`, `media_category_id`, `media_category`, `classification_rule_id`, `classification_policy_revision`, `classification_source`, `episode_group`, `custom_words`, `music_type`, `owner_identity`, `task_reference`

### `downloadpending`
- Purpose: Stores recovery state for download submissions accepted by a downloader but not yet confirmed as a visible task.
- Useful queries: Inspecting pending infohashes, target scopes, subscription links, expiry timestamps, and duplicate-submission locks.
- Write boundary: Recovery state owned by download reconciliation; never delete or alter rows manually to bypass duplicate protection, and ordinary history retention does not purge it.
- Columns: `id`, `pending_key`, `target_key`, `type`, `title`, `year`, `media_source`, `media_id`, `season`, `episodes`, `downloader`, `hashes`, `torrent_name`, `source`, `subscription_id`, `payload`, `submitted_at`, `last_checked_at`, `expires_at`

### `mcpapikey`
- Purpose: Stores per-user personal MCP API key metadata, expiry, last-used timestamp, and SHA-256 digests; raw secrets are never stored and credentials are restricted to MCP endpoints.
- Useful queries: Authorized diagnostics of a user's MCP key ownership, expiry, or revocation status without disclosing digests.
- Write boundary: Security-sensitive; create or revoke only through the authenticated /api/v1/mcp/keys API. Never insert keys, extend expiry, change ownership, or copy digests into login credentials.
- Columns: `id`, `key_id`, `user_id`, `owner`, `name`, `key_prefix`, `secret_digest`, `read_only`, `scopes`, `created_at`, `expires_at`, `last_used_at`, `operations`

### `mediaserveritem`
- Purpose: Stores the local index and canonical media identity projected from media-server libraries.
- Useful queries: Checking library presence, server/library/path placement, and season information.
- Write boundary: This is a rebuildable projection; writes and cleanup belong to media-server synchronization.
- Columns: `id`, `server`, `library`, `item_id`, `item_type`, `title`, `original_title`, `year`, `media_source`, `media_id`, `path`, `seasoninfo`, `note`, `lst_mod_date`, `title_initial`

### `message`
- Purpose: Stores inbound and outbound messages, channels, content, attachments, users, and timestamps.
- Useful queries: Paging notification history, distinguishing direction, or tracing duplicates by source.
- Write boundary: Written by messaging and notification services; clean it through the message API or retention job.
- Columns: `id`, `channel`, `source`, `mtype`, `title`, `text`, `image`, `poster`, `link`, `userid`, `reg_time`, `action`, `note`

### `outboxmessage`
- Purpose: Stores externally visible side-effect intents committed atomically with business transactions.
- Useful queries: Diagnosing pending/processing/failed state, leases, attempts, and the last error.
- Write boundary: Owned by the Outbox Dispatcher state machine; never mark completion or delete undelivered events manually.
- Columns: `id`, `event_key`, `topic`, `payload_version`, `payload`, `status`, `attempt`, `next_retry_at`, `lease_until`, `last_error`, `created_at`, `completed_at`, `notification_progress`

### `passkey`
- Purpose: Stores WebAuthn/PassKey credentials, public keys, signature counters, and activation state.
- Useful queries: Authorized authentication diagnostics such as ownership, activation, and last use.
- Write boundary: Security-sensitive; manage it only through the PassKey API and never disclose credential material.
- Columns: `id`, `user_id`, `credential_id`, `public_key`, `sign_count`, `name`, `aaguid`, `created_at`, `last_used_at`, `is_active`, `transports`, `rp_id`, `platform`, `user_handle`

### `plugindata`
- Purpose: Stores plugin-owned JSON values isolated by plugin_id and key.
- Useful queries: Diagnosing persistence or migration issues for one explicitly identified plugin and key.
- Write boundary: The plugin owns these values; prefer plugin capabilities or the plugin-data API.
- Columns: `id`, `plugin_id`, `key`, `value`

### `pluginidentity`
- Purpose: Stores trusted source, payload source, version, receipt, and CAS revision for a physical plugin package.
- Useful queries: Auditing source binding, package generation, payload application, or identity conflicts.
- Write boundary: Plugin supply-chain state owned exclusively by installation and update transactions.
- Columns: `id`, `plugin_id`, `normalized_plugin_id`, `trusted_source_type`, `trusted_source_key`, `binding_basis`, `payload_source_type`, `payload_source_key`, `declared_version`, `package_generation`, `declared_metadata`, `payload_receipt`, `revision`, `created_at`, `updated_at`, `bound_at`, `payload_applied_at`

### `plugininstallation`
- Purpose: Stores plugin installation phase, membership target, identity revisions, and backup state.
- Useful queries: Diagnosing interrupted installations, rollback conditions, and package or backup presence.
- Write boundary: Owned by the plugin installation state machine; never advance phase or overwrite evidence manually.
- Columns: `id`, `transaction_id`, `plugin_id`, `phase`, `membership_before`, `host_enabled_before`, `membership_target`, `identity_before_revision`, `identity_target_revision`, `package_existed`, `persistent_backup_existed`, `created_at`, `updated_at`, `schema_version`

### `plugininstance`
- Purpose: Stores one row per shared-source plugin runtime instance, covering both clones and the host plugin itself (instance_id equals source_plugin_id, so equality identifies the host and inequality a clone), together with that instance's display overrides, its own log-level override and the moment that override expires, and the plugin's own configuration payload. A clone exists exactly while its row exists, so deleting the row uninstalls the clone and discards its configuration.
- Useful queries: Diagnosing clone naming and ownership, inspecting what a plugin or one of its clones is configured with, or finding which instance currently overrides the global log level and until when.
- Write boundary: Owned by the plugin instance, plugin configuration, and plugin log-level APIs; never edit rows directly.
- Columns: `id`, `instance_id`, `source_plugin_id`, `plugin_name`, `plugin_desc`, `plugin_icon`, `is_default_target`, `is_enabled`, `log_level`, `log_expires_at`, `config_data`, `created_at`, `updated_at`

### `searchsession`
- Purpose: Stores the page cursor and pending candidates of one unfinished subscription search task, without site credentials; removed when the task ends and purged after 14 days without updates.
- Useful queries: Diagnosing a paused or resumed paged search through task_id, version, and updated_at.
- Write boundary: Written only under the queue task lease with version CAS; never edit payloads, they can skip pages or resubmit candidates.
- Columns: `id`, `task_id`, `version`, `payload`, `updated_at`

### `site`
- Purpose: Stores private-tracker URLs, RSS, credentials, rate limits, proxy state, and downloader binding.
- Useful queries: Inspecting enablement, domain, rate limits, or downloader binding with minimal credential exposure.
- Write boundary: Contains cookies, API keys, and tokens; manage it through the site API.
- Columns: `id`, `name`, `domain`, `url`, `pri`, `rss`, `cookie`, `ua`, `apikey`, `token`, `proxy`, `filter`, `render`, `public`, `note`, `limit_interval`, `limit_count`, `limit_seconds`, `timeout`, `is_active`, `lst_mod_date`, `downloader`

### `siteicon`
- Purpose: Caches site names, domains, icon URLs, and Base64 icon content.
- Useful queries: Diagnosing missing icons, incorrect domain mapping, or cache generation.
- Write boundary: Rebuildable cache owned by site-icon synchronization; direct writes are not recommended.
- Columns: `id`, `name`, `domain`, `url`, `base64`

### `sitestatistic`
- Purpose: Aggregates site request successes, failures, durations, latest state, and diagnostic notes.
- Useful queries: Comparing site availability, failure rate, and the most recent access state.
- Write boundary: Accumulated by site access statistics; never edit counters to conceal runtime behavior.
- Columns: `id`, `domain`, `success`, `fail`, `seconds`, `lst_state`, `lst_mod_date`, `note`

### `siteuserdata`
- Purpose: Stores tracker account level, traffic, ratio, seeding, and unread-message data.
- Useful queries: Inspecting account state, traffic trends, seeding volume, and the latest collection error.
- Write boundary: A site-scraping projection refreshed by synchronization; do not edit it directly.
- Columns: `id`, `domain`, `name`, `username`, `userid`, `user_level`, `join_at`, `bonus`, `upload`, `download`, `ratio`, `seeding`, `leeching`, `seeding_size`, `leeching_size`, `seeding_info`, `message_unread`, `message_unread_contents`, `err_msg`, `updated_day`, `updated_time`

### `subscribe`
- Purpose: Stores active movie or TV subscriptions, filters, progress, and download targets.
- Useful queries: Inspecting state, missing episodes, quality rules, site scope, and match progress.
- Write boundary: Create, update, search, or delete through the subscription API to preserve state-machine consistency.
- Columns: `id`, `activity_key`, `identity_key`, `name`, `year`, `type`, `search_interval`, `keyword`, `media_source`, `media_id`, `season`, `poster`, `backdrop`, `vote`, `description`, `filter`, `include`, `exclude`, `quality`, `resolution`, `effect`, `total_episode`, `start_episode`, `lack_episode`, `note`, `state`, `last_search`, `last_update`, `date`, `username`, `sites`, `downloader`, `best_version`, `best_version_full`, `current_priority`, `episode_priority`, `save_path`, `search_imdbid`, `manual_total_episode`, `custom_words`, `media_category_id`, `media_category`, `filter_groups`, `episode_group`, `music_type`, `total_tracks`, `downloaded_tracks`, `audio_quality`, `audio_format`, `min_bitrate`, `min_bit_depth`, `min_sample_rate`, `current_audio_format`, `current_bitrate`, `current_bit_depth`, `current_sample_rate`, `owner_identity`

### `subscribeactivity`
- Purpose: Structured subscription business events and resumable search-round progress, recorded after the feature upgrade.
- Useful queries: Inspecting event summaries, frozen filter rules, safe resource decisions and retry attempts through the authenticated subscription activity API.
- Write boundary: Owned by subscription transactions and activity observation. Never reconstruct events by parsing runtime logs or modify submitted-download facts directly.
- Columns: `id`, `activity_key`, `event_id`, `kind`, `source`, `status`, `started_at`, `finished_at`, `counts`, `details`, `tracking`
- `activity_key` links the original subscription to its completed history independently of reused integer IDs. `tracking` contains internal hashed deduplication keys and is excluded from API responses.

### `subscribehistory`
- Purpose: Stores snapshots of completed or archived subscriptions and their final filter state.
- Useful queries: Auditing historical subscriptions, media identity, completion criteria, and filter configuration.
- Write boundary: Generated by subscription completion and archival; restore or delete through its business API.
- Columns: `id`, `activity_key`, `name`, `year`, `type`, `search_interval`, `keyword`, `media_source`, `media_id`, `season`, `poster`, `backdrop`, `vote`, `description`, `filter`, `include`, `exclude`, `quality`, `resolution`, `effect`, `total_episode`, `start_episode`, `date`, `username`, `sites`, `best_version`, `best_version_full`, `current_priority`, `episode_priority`, `save_path`, `search_imdbid`, `custom_words`, `media_category_id`, `media_category`, `classification_rule_id`, `classification_policy_revision`, `classification_source`, `filter_groups`, `episode_group`, `music_type`, `total_tracks`, `audio_quality`, `audio_format`, `min_bitrate`, `min_bit_depth`, `min_sample_rate`, `current_audio_format`, `current_bitrate`, `current_bit_depth`, `current_sample_rate`, `owner_identity`

### `subscriptionsearchbatch`
- Purpose: Stores durable subscription search batches, source, aggregate state, counts, and cancellation requests.
- Useful queries: Inspecting user-visible search progress, recovery state, cancellation, and terminal outcomes.
- Write boundary: Owned by subscription search orchestration; create and cancel batches through the subscription API.
- Columns: `id`, `batch_id`, `source`, `state`, `priority`, `total_count`, `finished_count`, `failed_count`, `cancelled_count`, `skipped_count`, `cancel_requested`, `created_at`, `updated_at`, `started_at`, `finished_at`, `last_error`

### `subscriptionsearchtask`
- Purpose: Stores one durable subscription search task per batch and subscription with leases and execution phases.
- Useful queries: Diagnosing queued, running, failed, cancelled, or recovered work and its current site.
- Write boundary: Advanced only by the search queue lease state machine; never rewrite leases or terminal states manually.
- Columns: `id`, `task_id`, `batch_id`, `subscription_id`, `active_key`, `source`, `priority`, `position`, `state`, `phase`, `current_site_id`, `pending_site_ids`, `attempt_count`, `cancel_requested`, `lease_owner`, `lease_token`, `lease_expires_at`, `available_at`, `created_at`, `updated_at`, `started_at`, `finished_at`, `last_error`

### `subscriptionsitebudget`
- Purpose: Stores per-site subscription search concurrency, cooldown, health, and fairness state.
- Useful queries: Diagnosing site pressure, cooldown deferrals, recent failures, and active search ownership.
- Write boundary: Owned by the subscription site-budget coordinator; do not clear cooldowns or counters by direct SQL.
- Columns: `id`, `site_id`, `lease_owner`, `lease_token`, `lease_expires_at`, `next_allowed_at`, `consecutive_failures`, `success_streak`, `last_outcome`, `last_error`, `updated_at`

### `systemconfig`
- Purpose: Stores JSON business configuration values keyed by SystemConfigKey.
- Useful queries: Verifying the physical value only when the managed settings API behaves unexpectedly.
- Write boundary: Use config.system.get/update first; direct writes bypass validation, events, and plugin admission.
- Columns: `id`, `key`, `value`

### `transferaiqueue`
- Purpose: Stores one AI-queue entry per failed transfer history: status, lease owner and expiry, attempts, last action, and the idempotent resolution snapshot.
- Useful queries: Inspecting which failed transfers wait for an external agent, who holds a lease, and why an entry went to manual review.
- Write boundary: Owned by transfer.ai_queue.list/claim/resolve; never edit claim tokens, statuses, or attempts directly. Resolve entries only through the API with the claim token and an idempotency key.
- Columns: `id`, `history_id`, `task_id`, `settlement_revision`, `status`, `origin`, `attempts`, `claim_owner`, `claim_token`, `claim_expires_at`, `last_action`, `last_message`, `idempotency_key`, `resolution`, `created_at`, `updated_at`

### `transferexecutionstep`
- Purpose: Stores intent, attempt identity, state, and result evidence for each durable transfer operation.
- Useful queries: Diagnosing stuck, failed, or repeated steps by task_id or operation_id.
- Write boundary: Owned by the transfer execution state machine and lease CAS; never force state transitions manually.
- Columns: `id`, `task_id`, `operation_id`, `checkpoint_fingerprint`, `ordinal`, `phase`, `kind`, `state`, `attempt_token`, `attempt_count`, `intent_version`, `intent_payload`, `result_version`, `result_payload`, `last_error`, `prepared_at`, `started_at`, `completed_at`, `updated_at`

### `transferhistory`
- Purpose: Stores transfer source, destination, mode, media identity, download linkage, and outcome.
- Useful queries: Reviewing success/failure history, destination paths, media classification, and download linkage.
- Write boundary: Written by transfer settlement or the external registration API; never insert history rows directly. External rows preserve administrator audit and file verification evidence; actor_id is the authoritative identity and actor_name is a bounded display snapshot. Old rows have unknown origin.
- Columns: `id`, `transfer_task_id`, `transfer_settlement_revision`, `origin`, `registration`, `src`, `src_storage`, `src_fileitem`, `dest`, `dest_storage`, `dest_fileitem`, `mode`, `type`, `media_category_id`, `category`, `classification_rule_id`, `classification_policy_revision`, `classification_source`, `title`, `year`, `media_source`, `media_id`, `seasons`, `episodes`, `image`, `downloader`, `download_hash`, `status`, `errmsg`, `retry_count`, `auto_paused`, `failure_stage`, `recovery_action`, `cleanup_status`, `cleanup_error`, `date`, `files`, `episode_group`, `music_type`, `total_tracks`, `audio_format`, `audio_lossless`, `bit_depth`, `sample_rate`, `bitrate`, `episode_format`, `episode_detail`, `episode_offset`, `episode_part`

### `transferpending`
- Purpose: Durably stores pending transfer input, plans, checkpoints, leases, retries, manual review state, and one short-lived pending manual identity authorization.
- Useful queries: Diagnosing restart recovery, expired leases, retry_wait, terminal failures, or manual review.
- Write boundary: Core durable state machine advanced only by planning, execution, retry, and review services.
- Columns: `id`, `task_id`, `storage`, `src_path`, `created_at`, `state`, `updated_at`, `last_error`, `input_version`, `planning_input`, `input_fingerprint`, `checkpoint_version`, `checkpoint_payload`, `planned_at`, `lease_owner`, `lease_token`, `lease_expires_at`, `heartbeat_at`, `attempt_count`, `execution_state`, `execution_version`, `execution_payload`, `execution_fingerprint`, `retry_generation`, `retry_count`, `retry_due_at`, `retry_requested_by`, `retry_reason`, `manual_identity_authorization`, `settlement_revision`, `terminal_history_id`, `manual_review_revision`, `reviewed_at`, `reviewed_by`, `review_reason`, `review_decision`

### `transfersettlementreceipt`
- Purpose: Stores immutable terminal settlement receipts with contiguous revisions per transfer task.
- Useful queries: Verifying that history, pending deletion, and execution fingerprints were settled reliably.
- Write boundary: Idempotency and audit evidence; append revisions only and never overwrite or delete old receipts.
- Columns: `id`, `task_id`, `history_id`, `settlement_revision`, `outcome`, `execution_fingerprint`, `lease_token`, `history_status`, `src`, `src_storage`, `pending_deleted`, `error`, `created_at`, `updated_at`

### `user`
- Purpose: Stores user accounts, password hashes, administrator state, OTP, permissions, and preferences.
- Useful queries: Authorized diagnostics of account state, permissions, or authentication configuration.
- Write boundary: Security-sensitive; manage through user, permission, password, and two-factor APIs.
- Columns: `id`, `name`, `account_type`, `email`, `hashed_password`, `is_active`, `is_superuser`, `avatar`, `is_otp`, `otp_secret`, `permissions`, `settings`, `notification_identity`

### `userconfig`
- Purpose: Stores per-user JSON configuration isolated by username and key.
- Useful queries: Inspecting UI preferences, message clear cursors, or other personalized state.
- Write boundary: Modify through the owning user or messaging API to preserve key semantics.
- Columns: `id`, `username`, `key`, `value`

## Database Action Contract

- `tables`: `arguments={}` lists current database tables.
- `schema`: `arguments={"table_name":"downloadhistory"}`; table_name must come from `tables`.
- `query`: `arguments={"sql":"SELECT ...","limit":100,"write":false}`; provide exactly one of sql and file. SELECT/WITH/EXPLAIN are allowed by default.
- `write`: `arguments={"sql":"UPDATE ... WHERE ..."}`; provide exactly one of sql and file and only one statement.
- `file` is a local SQL path readable by the MoviePilot process, up to 1 MiB. MCP clients normally send `sql` directly.

Use the live `schema` result instead of guessing columns from older documentation. Treat `media_source` and `media_id` as one atomic identity pair.

## Common Queries

Total downloads:

```sql
SELECT COUNT(*) AS total FROM downloadhistory
```

Recent download history:

```sql
SELECT title, year, type, torrent_site, date FROM downloadhistory ORDER BY id DESC LIMIT 10
```

Failed transfers:

```sql
SELECT id, title, src, errmsg, date FROM transferhistory WHERE status = 0 ORDER BY id DESC LIMIT 10
```

Active subscriptions:

```sql
SELECT name, year, type, season, state, lack_episode FROM subscribe WHERE state = 'R' LIMIT 50
```

Site upload/download statistics:

```sql
SELECT name, domain, upload, download, ratio, bonus, seeding, user_level FROM siteuserdata ORDER BY upload DESC LIMIT 50
```

Media library statistics:

```sql
SELECT server, library, COUNT(*) AS count FROM mediaserveritem GROUP BY server, library
```

Site access success rate:

```sql
SELECT domain, success, fail, ROUND(success * 100.0 / (success + fail), 1) AS success_rate FROM sitestatistic WHERE success + fail > 0 ORDER BY success_rate DESC LIMIT 50
```

Plugin data keys:

```sql
SELECT plugin_id, key FROM plugindata ORDER BY plugin_id, key LIMIT 100
```

## SQL Dialect Notes

MoviePilot only runs on PostgreSQL:

| Feature | PostgreSQL |
|---|---|
| Boolean values | `false` / `true` |
| String concat | `||` or `CONCAT()` |
| Current time | `NOW()` |
| JSON access | `col->>'key'` (cast `json` columns to `jsonb` or `text` before comparing) |
| Case-insensitive match | `ILIKE` |

## Troubleshooting

- Connection failure: run `system.doctor` on `moviepilot_api_read`.
- Table not found: call `tables`, then inspect the table with `schema`.

## Tables of the Official Release

These tables belong to features this version does not have. It neither reads nor writes them and keeps the rows,
so the official release still finds them after switching back. Do not modify them.

- `agentchat` (agent conversations): `id`, `session_id`, `client_session_id`, `user_id`, `username`, `channel`, `source`, `original_chat_id`, `title`, `preview`, `agent_messages`, `display_messages`, `message_count`, `created_at`, `updated_at`, `display_epoch`, `display_revision`, `history_key`, `history_protected`, `history_turns`, `history_pending_count`
- `agentinvocation` (agent invocation receipts): `id`, `principal_id`, `session_id`, `invocation_id`, `tool_name`, `arguments_digest`, `claim_token`, `status`, `summary`, `created_at`, `updated_at`
- `agenttask` (agent task definitions): `id`, `name`, `content`, `trigger_type`, `cron_expression`, `run_at`, `enabled`, `user_id`, `username`, `session_id`, `channel`, `source`, `original_chat_id`, `last_status`, `last_run_at`, `last_result`, `last_run_id`, `run_count`, `created_at`, `updated_at`, `execution_user_id`, `execution_user_identity`, `execution_authorization_id`
- `agenttaskrun` (agent task runs): `id`, `run_id`, `task_id`, `trigger_source`, `name`, `content`, `trigger_type`, `cron_expression`, `run_at`, `user_id`, `username`, `session_id`, `channel`, `message_source`, `original_chat_id`, `status`, `started_at`, `finished_at`, `result`, `execution_user_id`, `execution_user_identity`, `execution_authorization_id`
- `channelinboundreceipt` (inbound channel message receipts): `id`, `expires_at`
- `channelruletaskgrant` (temporary channel grants): `id`, `member_id`, `member_version`, `policy_revision`, `scopes`
- `downloadtask` (download task bindings): `id`, `downloader`, `download_hash`, `owner_identity`, `history_id`
- `musicartistalias` (music artist aliases): `id`, `musicbrainz_artist_id`, `canonical_name`, `alias_name`, `alias_key`, `alias_locale`, `alias_type`, `alias_primary`, `display_name`
- `webpushsubscription` (Web Push subscriptions): `id`, `endpoint_digest`, `endpoint`, `p256dh`, `auth`, `user_id`, `owner`, `revision`
- `widgetregistration` (home screen widget credentials): `id`, `registration_id`, `installation_id`, `user_id`, `owner`, `secret_digest`, `expires_at`
- `workflow` (workflows): `id`, `name`, `description`, `timer`, `trigger_type`, `event_type`, `event_conditions`, `state`, `current_action`, `result`, `run_count`, `actions`, `flows`, `context`, `execution_config`, `execution_state`, `add_time`, `last_time`, `definition_revision`
