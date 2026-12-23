---
name: moviepilot-api
version: 93
description: >-
  Use this skill for MoviePilot product operations such as media search, torrent
  search, downloads, subscriptions, library checks, sites, storage, schedulers,
  plugins, filter rules, and system settings. It authorizes the
  structured moviepilot_api_read, moviepilot_api_write and moviepilot_api_dangerous
  gateways only; it does not authorize arbitrary HTTP,
  legacy Agent tools, MCP compatibility commands, authentication headers, or API
  tokens.
allowed-tools: moviepilot_api_read moviepilot_api_write moviepilot_api_dangerous
allowed-api-operations: >-
  media.search media.person.search media.person.credits media.recognize media.scrape
  media.episode_schedule media.detail subscription.add subscription.update subscription.search
  subscription.list subscription.history subscription.delete download.add download.tasks.active
  download.clients download.paths download.history.list download.history.delete
  transfer.history.delete site.update site.list site.userdata site.test site.cookie.update
  library.exists library.latest storage.settings storage.list transfer.history
  transfer.history.register transfer.file scheduler.list scheduler.run plugin.installed
  plugin.capabilities plugin.config.get plugin.config.update plugin.reload slash.list
  config.identifiers.get config.identifiers.update search.torrents search.results filter.builtin
  filter.custom filter.groups filter.custom.add filter.custom.update filter.custom.delete
  filter.group.add filter.group.update filter.group.delete plugin.data config.system.list
  config.system.describe config.system.get config.system.update slash.run system.doctor
  system.log.read system.update.status system.update.check system.update.download system.restart
  system.update.install dashboard.media.statistics dashboard.storage dashboard.processes
  dashboard.system dashboard.downloader scheduler.progress dashboard.transfer.statistics
  dashboard.cpu dashboard.memory dashboard.network media.sources media.recognize_file
  media.cache.get media.cache.delete media.cache.clear media.classification.fields
  media.classification.policy.get media.classification.policy.validate
  media.classification.policy.preview media.classification.policy.impact
  media.classification.policy.history media.classification.policy.update
  media.classification.policy.rollback media.episode_groups media.episode_group.seasons
  media.seasons search.title site.add site.delete site.auth.options site.authenticate
  site.cookiecloud.sync site.cookie.set site.reset site.priorities.update site.userdata.refresh
  site.userdata.latest site.category site.resource site.searchable site.rss site.statistics
  site.statistic site.mapping site.supporting subscription.get subscription.find
  subscription.delete_by_media subscription.status.update subscription.reset subscription.search_all
  subscription.refresh subscription.metadata.refresh subscription.history.delete
  subscription.user.list subscription.files subscription.execution.list subscription.execution.get
  subscription.execution.cancel storage.manage storage.mkdir storage.rename storage.delete
  transfer.queue transfer.queue.delete transfer.name transfer.target_path transfer.manual_history
  transfer.episode_format.recommend transfer.manual_reviews transfer.manual_review
  transfer.manual_review.resolve transfer.ai_queue.list transfer.ai_queue.claim
  transfer.ai_queue.resolve transfer.history.replan transfer.history.clear torrent.cache.get
  torrent.cache.delete torrent.cache.clear torrent.cache.refresh torrent.cache.reidentify
  database.backups.list database.backups.create database.backups.verify database.backups.delete
  filter.test system.network.targets system.network.test system.module.list system.module.catalog
  system.module.settings system.module.test plugin.runtime.status plugin.reset config.user.get
  config.public.get plugin.loglevel.get plugin.loglevel.set plugin.loglevel.clear
  plugin.instance.set_enabled
---

# MoviePilot API

`torrent.cache.reidentify` releases that resource's automatic download-failure
cooldown and invalid-link marker only after recognition and cache persistence
succeed. It does not submit a download or bypass site limits or duplicate-task
protection. Retry with `subscription.search` or an explicit download afterward;
if cleanup fails, inspect the returned error before claiming retry is available.
Smart subscription search ends a target's deep fallback when all collected
eligible candidates are cooling, while retaining missing episodes. Read the
terminal execution state, submitted count, and `error` summary for the reason and
earliest retry time; do not interpret a completed search as a completed download.

When a plugin mutation is busy or its outcome is unknown, inspect `plugin.runtime.status`
before retrying. `active_operation` identifies the running plugin, operation, hook, and
elapsed time. A caller timeout or cancellation does not stop the hook and must never
trigger automatic replay of the same mutation.

`plugin.config.update` replaces the complete configuration. Preserve every field
not intentionally removed. The gateway rejects an empty object or redacted
credential placeholders such as `***`; do not guess their original values. If the
available configuration contains placeholders, use the plugin configuration UI.

Unhandled exceptions outside the durable transfer step ledger stop automatic
replay and create an `unhandled_execution_review` diagnostic. Find
the cause and inspect the files before resolving it as `not_applied`;
roll back untracked effects first when needed. This diagnostic rejects `applied`
and does not replace the evidence for any recorded file operations.

Use the tiered business gateways for normal MoviePilot operations. Every
operation belongs to exactly one tier and must be called through that tier's tool:
`moviepilot_api_read` for reads, `moviepilot_api_write` for recoverable writes, and
`moviepilot_api_dangerous` for destructive, arbitrary-execution or manual-recovery
operations. A call on the wrong tool returns `wrong_tool_tier` naming the right one.
Each tool accepts only `operation_id`, `path_params`, `query`, `body`, and an
optional `confirmation_token`. The host chooses the fixed HTTP method and path,
creates the current user's authentication token, applies authorization and
confirmation policy, and returns the API response.

Operations that require confirmation first return `confirmation_required` with a
single-use `confirmation_token` and `execution_outcome: not_executed`. Explain the
effect to the user, obtain consent, then retry with the token and exactly the same
other arguments.

`slash.run` confirms that a command was triggered, not that execution finished.
Channel receipts use the host-verified sender; calls without a channel use the
existing administrator notification route and may have no delivery target.

`subscription.add`, `subscription.update`, and `subscription.delete` require
authorization for the action and scope and use the channel member identity verified by the host,
including for channel administrators. Creation belongs to that user; ordinary
users may update or delete only their own subscriptions. A channel member needs
current approval from a MoviePilot administrator; account binding is optional
and must not substitute an administrator identity.

`subscription.list` uses the current user identity and subscription ownership filtering.
The separate global subscription integration endpoint requires a valid API_TOKEN
and administrator identity. It is outside this skill's allowed operations and must
never be used to bypass user scope.

Telegram, WeChat and WeChat ClawBot each match the current channel ID against
one binding field (`telegram_userid`, `wechat_userid`, `wechatclawbot_userid`).
The match must identify exactly one active MoviePilot user. Do not copy another
user's ID into a binding field as a workaround or bypass an ambiguous binding.

For `subscription.update`, omit settings that should stay unchanged. Send JSON
`null` to clear a supported optional setting; see [Subscription APIs](api/subscription.md)
for the exact fields and the form empty-string compatibility rule.

Downloads use an existing media category as the downloader category, without
changing library or metadata categories.
qBittorrent still follows MoviePilot's configured automatic-management toggle:
when enabled, its category rules control the save location; when disabled,
MoviePilot omits the category and explicitly disables automatic management so
the requested `save_path` applies. Existing tasks are not reclassified or moved.

This file is intentionally kept as the routing and execution guide. Detailed
operation contracts live in the linked category files under `api/`; load only
the one category file needed for the selected operation. The subscription
activity REST route is documented in `api/subscription.md`, but it does not add
an Agent or MCP operation. Do not load every category file by default.

Never provide a URL, method, authentication header, API key, or access token.
Never fall back to a retired tool name or `moviepilot tool` MCP command. If an
operation is not listed in this skill, do not simulate it through arbitrary HTTP;
use a more specific skill or explain that the structured operation is unavailable.

## Overall Workflow

Conversions from other video sources to TMDB reuse cached community mappings
before matching names and share successful results. Browsing only looks up known
mappings to add a TheMovieDb link and preserves the original source identity.
`GET /api/v1/media/mapping` and `POST /api/v1/media/mapping/match` (an explicit
user click that runs the subscription conversion when no mapping is known) are
frontend helpers, without Agent operations; continue using `media.detail` and do
not construct extra HTTP requests.

1. Select the exact `operation_id` from the category index below.
2. Read `moviepilot://skills/moviepilot-api/api/<category>.md` with MCP
   `resources/read` to load the complete standalone category contract.
3. The selected category file already includes the shared body Models needed to
   construct its calls; do not load a second Models document.
4. Build one gateway call with only declared fields. Preserve source-native
   identifiers and use the documented pagination fields. Pass object and array
   bodies as native JSON values, and pass null only when the selected operation
   allows it. String bodies are never accepted.
   If a model JSON-encodes the whole body, every gateway entrypoint restores one
   layer of object, array, or null before validation and dispatch. Nested string
   values stay unchanged, and the selected operation's contract still applies.
   Never flatten operation fields next to `operation_id`: put each in its declared
   `path_params`, `query`, or `body` container. Do not copy pagination or filters
   from another operation. An `invalid_input` response names the failing field
   and includes `input_contract`; correct that field and all required fields
   before retrying. Invalid input is rejected before the API request is sent.
5. For a side effect, check authorization for the action, target, and scope.
   Reuse the user's explicit request or earlier authorization without asking
   again; ask only for missing material choices or expanded scope. Honor any
   confirmation required by the host, then execute the gateway call once.
6. Inspect `success`, `execution_outcome`, errors, empty results, and collection
   metadata before reporting or taking a dependent action. Never report a failure as success.
7. Verify writes with the category's read-back operation when the contract
   requires it; do not repeat a write whose outcome is `unknown`.

### Call Shape Examples

Replace example IDs with the exact identifiers returned by earlier calls. These
are separate operation contracts, not interchangeable parameter templates.

```json
{"operation_id":"media.detail","path_params":{"media_id":"27205"},"query":{"media_source":"tmdb","type_name":"\u7535\u5f71"}}
{"operation_id":"subscription.execution.list","query":{"limit":10}}
{"operation_id":"site.rss","query":{"page":1,"count":20}}
```

`media.detail` requires both the source-native ID and its source/type. Recent
subscription executions use `limit`, not `page` or `count`. `site.rss` lists
RSS-enabled sites; it does not accept a `site_id` filter.

`media.detail` and `transfer.file` accept `movie` or `tv` in
`type_name`; `subscription.add` accepts the same values in `type`. The
corresponding Chinese labels remain supported.

## API Category Index

Each category file contains the complete operation contracts for its namespace.
Use the category contracts and frontmatter allowlist as the operation source of truth.

| Category | Detail file | Operation namespace | Use for |
| --- | --- | --- | --- |
| Configuration | [api/config.md](api/config.md) | `config.*` | identifiers, public/user settings, system setting discovery and updates |
| Dashboard | [api/dashboard.md](api/dashboard.md) | `dashboard.*` | media, storage, process, system, downloader, CPU, memory, network, and transfer summaries |
| Database | [api/database.md](api/database.md) | `database.backups.*` | administrator backup lifecycle |
| Download | [api/download.md](api/download.md) | `download.*` | download submission, clients, paths, active tasks, and history |
| Filter | [api/filter.md](api/filter.md) | `filter.*` | built-in/custom rules, groups, and testing |
| Library | [api/library.md](api/library.md) | `library.*` | existence and latest-media checks |
| Media | [api/media.md](api/media.md) | `media.*` | media search/detail, recognition, scraping, schedules, sources, people, seasons, and classification |
| Plugin | [api/plugin.md](api/plugin.md) | `plugin.*` | installed plugins, configuration, enabling, runtime, data, and log levels |
| Scheduler | [api/scheduler.md](api/scheduler.md) | `scheduler.*` | scheduler listing, progress, and execution |
| Search | [api/search.md](api/search.md) | `search.*` | title, torrent, result, and recommendation search |
| Site | [api/site.md](api/site.md) | `site.*` | site discovery, authentication, cookies, user data, resources, RSS, priorities, and statistics |
| Slash | [api/slash.md](api/slash.md) | `slash.*` | slash-command discovery and execution |
| Storage | [api/storage.md](api/storage.md) | `storage.*` | storage settings, browsing, directories, rename, and delete |
| Subscription | [api/subscription.md](api/subscription.md) | `subscription.*` | subscription CRUD, search/refresh, history, files, sharing, following, and status |
| System | [api/system.md](api/system.md) | `system.*` | update, restart, modules, and network |
| Torrent cache | [api/torrent.md](api/torrent.md) | `torrent.cache.*` | torrent-cache inspection, refresh, re-identification, and deletion |
| Transfer | [api/transfer.md](api/transfer.md) | `transfer.*` | transfer queue/history, file, naming, manual review, retry, and target path |

Each category file is a standalone contract: it contains the operation details
and the shared request/response body Models needed by that category. If an
operation is added or moved, update its category file, this index, the
frontmatter allowlist, and the matching gateway contract together.

## API Surface Scope

Operations declare an identity scope: `public` reads external public metadata without account binding or approval; `bound_user` uses the host-verified channel authorization (Web uses its authenticated user ID); `admin` requires current administrator authority. Channel members do not need web-login accounts. Read-only does not mean public. Nicknames never establish identity. Personal subscriptions and downloads retain owner checks. See `moviepilot://docs/channel-authorization.md` for approval, migration, and account linking.

When identity resolution fails, relay the actual gateway remediation. Channel users send `/apply` and a MoviePilot web administrator approves through the authorization dialog opened from User Management. Existing web accounts may generate a one-time binding code in their profile and complete linking in their own bot private chat. Never substitute nicknames, group IDs, bot IDs, or an administrator account; do not diagnose authorization failure as a network error. Web users need no channel binding. Public operations remain available without approval.

This Skill is the complete callable MoviePilot business API surface for the
Agent. Every operation in `allowed-api-operations` has one exact parameter
contract in a category file and one matching MCP `tools/list` branch in the
default `full` schema mode. Clients explicitly sending
`X-MCP-Schema-Mode: compact` receive a best-effort projection for oversized
schemas; exact operation contracts remain available here and through
`GET /api/v1/mcp/tools/<tier tool>/schema`. There is
no hidden fallback to an arbitrary REST route.

MoviePilot's underlying OpenAPI document is larger because it also serves the
web UI, authentication, account lifecycle, binary and streaming responses,
callbacks, and compatibility endpoints.
Those routes are deliberately not copied into this Skill. A non-listed route
must be one of the following before the Agent may use its capability:

- represented by one stable aggregate operation in this Skill;
- owned by `downloader-operation`, `mediaserver-operation`, or another domain
  Skill with its own exact action contract;
- reserved for host transport, identity, UI, streaming, binary, or diagnostic
  behavior and therefore unavailable as an Agent business action; or
- explicitly unapproved until a role, effect, confirmation, recovery, result,
  and English parameter contract is added.

The Web image proxy's `maxWidth` and `quality` parameters remain within this
binary UI transport boundary and add no Agent business operation. See the
[image proxy contract](moviepilot://docs/mcp-api.md) for URL validation and caching rules.

The management recovery route `POST /api/v1/history/transfer/{history_id}/discard-corrupt`
is reserved for direct authenticated management clients and is not a callable
Agent operation. It clears corrupt task state while retaining the history record.

## Calling Contract

For failed histories with neither a destination path nor a destination snapshot,
`transfer.history.delete` reports requested destination cleanup as `already_missing`
and continues deleting the history. Source files are processed only with `deletesrc=true`.
Durable failures still require terminal-state and settlement-revision checks; never
delete task rows or settlement receipts directly.

MCP operation and field descriptions are written in Chinese; operation IDs, field names,
enum values, and request shapes retain their exact documented spelling. The compact schema
rewrites descriptions that refer to omitted branches; use the full schema for precise inputs.

Setting a subscription to state `S` stops queued and running automatic searches at safe
boundaries, including new-subscription and site-retry tasks. An explicit subscription search
can still search and download once while paused; cancel its execution batch to stop that run.
Pausing or cancelling does not remove tasks already submitted to the downloader.

Call the gateway with this shape:

```json
{
  "operation_id": "media.search",
  "path_params": {},
  "query": {"title": "The Wandering Earth", "type": "media"},
  "body": {}
}
```

### Common read and download contracts

`search.recommend` with `check_only=true` reads current status without loading search results.
Disabled recommendations return `disabled` immediately. `force=true` takes precedence over
the read-only flag and loads candidates to start a new task.
The browser endpoint `/media/status` is outside the Agent operation catalog; do not
invent gateway calls for it.

Select the operation for the task first, then send only fields declared by that operation. Common verification contracts are:

| operation_id | `path_params` | `query` |
| --- | --- | --- |
| `subscription.find` | `media_id` | `media_source`; optional `season` |
| `subscription.list` | none | optional `page`, `count` |
| `download.tasks.active` | none | optional `page`, `count`, `name` |
| `site.list` | none | optional `page`, `count`, `name`, `status=all\|active\|inactive` |

`site.category` returns category entries without search settings. Category `id`
values may be integers or text; numeric strings retain the integer response.
Join selected IDs with commas for `site.resource`'s `query.cat`, preserving text IDs.

Subscription execution logs are browser resource endpoints:
`GET /api/v1/subscribe/{subscription_id}/logs` (SSE, or text with `length=-1`)
and `/logs/download` (ZIP). They require the existing resource Cookie and enforce
subscription ownership; they are not JSON gateway or MCP tools. Do not pass a
logfile path or try to call them through the gateway. Read subscription status
through the supported subscription operations; completion of a search task does
not prove completion of the subscription.

The `download.add` body must contain `torrent_in` (at least `title` and `enclosure`) plus sibling `media_source` and `media_id`; do not put a magnet URI in `url`, or move media identity and filters into `query`. When a write returns `unknown`, never retry it; verify the actual state with a supported read operation first.

Preserve the candidate's `site` ID and download URL. For direct HTTP(S) torrents,
`site_cookie` may be omitted: the backend fills a missing Cookie and User-Agent
from the configured site only when the download URL matches its scheme, host,
and port. Without a site ID, this requires exactly one matching configured site.
Explicit credentials and proxy selection are preserved. Magnet and two-step
token exchange downloads retain their existing credential rules.

- Put route placeholders such as `subscribe_id`, `hashString`, `plugin_id`,
  `media_id`, `storage`, `rule_id`, and `name` in `path_params`.
- Put GET filters and control values in `query`. The gateway also accepts GET
  values in `body`, but use `query` consistently except for the protected secret
  flow below.
- Put POST, PUT, and PATCH request models in `body`.
- Preserve the exact source-native `media_source` + `media_id` returned by a
  search or detail response.
- Treat `success=false`, HTTP error data, empty results, and validation errors as
  real outcomes. Do not claim success without checking the response.
- `media.scrape` reports rejected media and failed NFO writes as business failures,
  including failures within a directory. For concurrent custom-filter changes, re-read
  the rules and confirm the intended change before retrying a conflict.
- Respect an explicit `execution_outcome`: `pending` is accepted but unfinished,
  `unknown` means a write may have happened, and `replayed` means this call did
  not execute; `previous_status` describes the earlier receipt. Do not repeat an
  unknown write or change defaults merely to evade duplicate protection.

## Conversation State

- Traditional message sessions are scoped by channel, configured source, and user ID. A stop, clear, status query, or confirmation targets the current source's session.

## Subscription Identity

- Preserve media type, source, media ID, season, and episode group when finding or creating a subscription. Movies and TV series with the same numeric ID are distinct targets. Keep the episode group in source-based lookup.
- Concurrent creation for the same user and identity returns the existing subscription ID. An update to an existing target identity cancels that update; reread both subscriptions before deciding the next step.
- Changing the work, season, or episode group resets the previous target's download and upgrade progress. Missing episodes restart from the new total; clearing the episode group also changes the target.
- If a cancelled search loses its executor, lease expiry settles the cancellation and permits a new search.

## Collection Counts And Pagination

- Search SSE `manual_paging=true` is a Web-only page-by-page mode and adds no Agent
  operations; keep using the documented `search.*` operations. Web streams search
  sites concurrently and emit `append` previews before the final filtered page;
  only the completed result carries source state for advancing page numbers.
- Recent `search.results` snapshots belong to the authenticated user; search again after
  upgrading to populate them. Optional Web `done.diagnostics` uses `scope=page` for the current
  page. Skipped rule groups do not increase the resource rejection count.
- Page diagnostics `rule_id_invalid`, `rule_id_missing`, and `rule_syntax_invalid`
  describe configuration errors in selected applicable rule groups, not ordinary
  resource mismatches. Optional `warnings.rule_ids` preserves complete IDs and
  surrounding whitespace. Use rule APIs to rename IDs and references together;
  do not edit the database. Upgrade migration handles unambiguous legacy IDs;
  confirm ambiguous references manually instead of relaxing parsing or skipping rules.
- For list inspection, explicitly send the operation's documented pagination
  fields instead of requesting an unbounded legacy result. For optional legacy
  pagination, start with `query={"page":1,"count":20}`.
- For a count or summary request when the operation documents an exact total,
  send `query={"page":1,"count":1}` and read `collection.total_count`. This is
  the authoritative count after the endpoint's authorization scope and filters.
- A large item list or `tool_result_truncated=true` does not make the total
  unavailable. The gateway places `collection` before `data`, so its exact
  metadata remains visible in the bounded preview. Never query the MoviePilot
  database merely to recover a total already declared by the API contract.
- Use `database-operation` only for administrator diagnostics or aggregations
  that the business API cannot express. Do not use it as a fallback for an API
  list count. If an operation explicitly omits `collection.total_count`, do not
  infer a total from one page; continue its native pagination or state that the
  upstream total is unavailable.

## Cross-Skill Routing

For library browsing and season lists, `unplayed_count` only counts episodes already
in the library and unwatched by the queried user within that series or season.
Missing or unsupported counts remain unknown; never substitute `child_count`,
library membership, or playback progress, or infer that the user has watched everything.

Use `downloader-operation` for downloader instances, task inspection, and native
task control. Use `mediaserver-operation` for libraries, items, playback
sessions, scans, refreshes, and other native media-server capabilities.
Never bypass the gateway with an arbitrary URL.

### Download submission provenance

New records returned by `download.history.list` may include `note.subscription_download`:
`submission_type` (`initial` or `upgrade`), `best_version_full`, and the initial and upgraded episode lists.
Filling missing episodes remains an initial download even when quality upgrades are enabled.
A pack containing both missing and previously downloaded episodes counts as an upgrade and retains both lists.
Do not infer provenance from current subscription settings when an older history record has no marker.
