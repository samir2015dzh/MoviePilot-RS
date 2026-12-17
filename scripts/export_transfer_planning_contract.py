#!/usr/bin/env python3
"""
从 Python 版导出整理准入与规划契约（工单 #46）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_planning_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer \\
        --pg-url postgresql://postgres@127.0.0.1:5432/postgres

输出：

- ``models.json``：``TransferPlanningInput``、``TransferPlanItem``、``TransferProviderReference``、
  ``TransferProviderInvocationSnapshot``、``TransferPlanCheckpoint`` 的 ``from_payload`` 校验（错误类型与文案）、
  ``to_payload`` 投影、规范 JSON 与指纹；检查点分类快照（v1 兼容、v2/v3 严格）与 ``effective_classification_snapshot``。
- ``admission.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上用真实
  ``TransactionalTransferAdmissionRepository`` 执行操作序列（准入、幂等、冲突、旧类型别名、显式重做替换、
  认领、续租、释放、检查点推进、规划失败、注销、批量恢复与投影损坏记录），记录每步结果、中间快照与最终表行。
- ``recovery.json``：在一次性库上用真实 ``TransactionalTransferExecutionRepository`` 执行失败任务恢复相关的
  操作序列（执行快照投影、``ai_takeover_rejection``、人工身份授权的登记与拒绝、未记账异常隔离与复核凭据），
  记录每步结果、中间快照与最终表行（含步骤表）。
- ``planning.json``：在临时目录树上运行真实的 ``TransferChain`` 规划输入冻结、``FileManagerModule.plan_transfer``
  与 ``TransHandler.plan_transfer``（目录解析、显式目标路径、业务拒绝、特典跳过、目录叶子枚举、预览），记录规划
  输入、检查点投影与指纹（路径中的临时根目录写成 ``<root>``，指纹按规范化后的载荷计算）。
- ``replay.json``：在一次性库与临时目录树上运行真实的 ``TransferChain`` 启动回放（批量认领、执行快照、
  源文件探测与注销、planned/accepted/旧入口三种回放、入队失败释放），记录送入队列的任务、旧入口参数与表行。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项），时钟与随机标识全部注入固定值，
临时目录不写入输出。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_transfer_planning_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
SCRIPTS = Path(__file__).resolve().parent
HOSTNAME = "contract-host"
R = "<root>"

# 租约时间原点（UTC）；操作的 at 是相对原点的秒数（可带小数）。
T0 = "2026-08-27T10:00:00+00:00"


# ---------------------------------------------------------------------------
# 模型用例
# ---------------------------------------------------------------------------
SOURCE = {"storage": "local", "path": "/downloads/Movie.2024.mkv", "type": "file", "name": "Movie.2024.mkv",
          "basename": "Movie.2024", "extension": "mkv", "size": 10}
META = {"title": "Movie.2024.mkv", "type": "电影", "cn_name": None, "en_name": "Movie", "year": "2024",
        "begin_episode": None, "apply_words": []}
MEDIA = {"title": "电影", "type": "电影", "year": "2024", "tmdb_id": 7, "vote_average": 7.25,
         "seasons": {"1": [1, 2]}, "names": ["电影", "Film é"]}


def _input(**over: Any) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "schema_version": 1, "source_fileitem": dict(SOURCE), "meta": dict(META), "mediainfo": dict(MEDIA),
        "target_directory": None, "target_storage": None, "target_path": None, "requested_transfer_type": None,
        "media_source": None, "media_id": None, "media_type": None, "need_scrape": False, "need_rename": True,
        "need_notify": True, "overwrite_mode": None, "episodes_info": [], "preview": False, "options": {},
    }
    payload.update(over)
    return payload


def _item(sequence: Any, **over: Any) -> dict[str, Any]:
    payload = {"sequence": sequence, "source_fileitem": dict(SOURCE), "target_storage": "local",
               "target_path": f"/library/Movie ({sequence}).mkv", "action": "transfer"}
    payload.update(over)
    return payload


def _invocation(**over: Any) -> dict[str, Any]:
    payload = {"schema_version": 1, "fileitem": dict(SOURCE), "meta": dict(META), "meta_kind": "MetaVideo",
               "mediainfo": dict(MEDIA), "mediainfo_kind": "MediaInfo", "target_directory": None,
               "target_storage": None, "target_path": None, "transfer_type": None, "scrape": None,
               "library_type_folder": None, "library_category_folder": None, "episodes_info": [], "preview": False}
    payload.update(over)
    return payload


CLASSIFICATION = {"category_id": "cat-1", "library_category": "电影/华语", "classification_rule_id": "rule-1",
                  "classification_policy_revision": 3, "classification_source": "rule"}
EMPTY_CLASSIFICATION = {"category_id": None, "library_category": None, "classification_rule_id": None,
                        "classification_policy_revision": None, "classification_source": None}


def _checkpoint(version: int = 3, **over: Any) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "schema_version": version, "planning_input": _input(), "target_storage": "local",
        "root_target_path": "/library", "final_target_path": "/library/Movie (2024)/Movie (2024).mkv",
        "resolved_transfer_type": "copy", "items": [_item(0, target_path="/library/Movie (2024)/Movie (2024).mkv")],
        "resolved_meta": dict(META), "resolved_meta_kind": "MetaVideo", "resolved_mediainfo": dict(MEDIA),
        "resolved_mediainfo_kind": "MediaInfo", "resolved_episodes_info": [], "legacy_transfer_providers": [],
        "provider_invocation": None, "pre_execution_cleanup_completed": False, "need_scrape": False,
        "need_rename": True, "need_notify": True, "overwrite_mode": "never", "preview": False, "skip_reason": None,
        "rejection_error": None,
    }
    if version >= 2:
        payload["classification_snapshot"] = dict(CLASSIFICATION)
    payload.update(over)
    return payload


PROVIDER = {"plugin_id": "provider-a", "plugin_name": "Provider A", "method": "transfer"}


def _provider_checkpoint(**over: Any) -> dict[str, Any]:
    fields: dict[str, Any] = {"target_storage": "", "root_target_path": "", "final_target_path": "",
                              "resolved_transfer_type": "", "items": [], "legacy_transfer_providers": [dict(PROVIDER)],
                              "provider_invocation": _invocation()}
    fields.update(over)
    return _checkpoint(**fields)


def _without(payload: dict[str, Any], *keys: str) -> dict[str, Any]:
    return {key: value for key, value in payload.items() if key not in keys}


STORAGE_IDENTITY = {"version": 1, "references": {"local": "local", "nas-home": "nas-home", "smb": "nas-home"},
                    "types": {"local": "local", "nas-home": "smb", "smb": "smb"}}

MODEL_CASES: list[dict[str, Any]] = [
    # 规划输入
    {"name": "input_minimal", "kind": "planning_input",
     "payload": {"schema_version": 1, "source_fileitem": {"storage": "local", "path": "/a.mkv"}}},
    {"name": "input_full", "kind": "planning_input", "payload": _input(
        target_directory={"name": "库", "library_path": "/library"}, target_storage="local",
        target_path="/library/电影", requested_transfer_type="link", media_source="themoviedb", media_id="7",
        media_type="电影", need_scrape=True, need_rename=False, need_notify=False, overwrite_mode="size",
        episodes_info=[{"episode_number": 1, "name": "第一集"}], preview=True,
        options={"manual": True, "username": "管理员", "nested": {"b": 1, "a": [1.5, None, "\u2028"]}})},
    {"name": "input_key_order_irrelevant", "kind": "planning_input",
     "payload": dict(reversed(list(_input().items())))},
    {"name": "input_float_and_unicode", "kind": "planning_input", "payload": _input(
        meta={"vote": 1e16, "small": 1.5e-05, "neg": -0.0, "big": 12345678901234567890, "text": "😀\x00\u00e9"})},
    {"name": "input_missing_defaults", "kind": "planning_input",
     "payload": {"schema_version": 1, "source_fileitem": dict(SOURCE)}},
    {"name": "input_storage_identity", "kind": "planning_input",
     "payload": _input(options={"_storage_identity": STORAGE_IDENTITY})},
    {"name": "input_storage_identity_invalid", "kind": "planning_input",
     "payload": _input(options={"_storage_identity": {"version": 2}})},
    {"name": "input_storage_identity_bad_mapping", "kind": "planning_input",
     "payload": _input(options={"_storage_identity": {"version": 1, "references": {"a": 1}, "types": {}}})},
    {"name": "input_not_object", "kind": "planning_input", "payload": [1, 2]},
    {"name": "input_missing_source", "kind": "planning_input", "payload": {"schema_version": 1}},
    {"name": "input_source_not_object", "kind": "planning_input",
     "payload": {"schema_version": 1, "source_fileitem": "x"}},
    {"name": "input_wrong_version", "kind": "planning_input", "payload": _input(schema_version=2)},
    {"name": "input_missing_version", "kind": "planning_input",
     "payload": _without(_input(), "schema_version")},
    {"name": "input_source_without_path", "kind": "planning_input",
     "payload": _input(source_fileitem={"storage": "local", "path": ""})},
    {"name": "input_source_storage_not_string", "kind": "planning_input",
     "payload": _input(source_fileitem={"storage": 1, "path": "/a"})},
    {"name": "input_meta_not_object", "kind": "planning_input", "payload": _input(meta=[1])},
    {"name": "input_target_directory_not_object", "kind": "planning_input", "payload": _input(target_directory="d")},
    {"name": "input_episodes_not_objects", "kind": "planning_input", "payload": _input(episodes_info=[1])},
    {"name": "input_episodes_not_list", "kind": "planning_input", "payload": _input(episodes_info={"a": 1})},
    {"name": "input_options_not_object", "kind": "planning_input", "payload": _input(options=[])},
    {"name": "input_options_null", "kind": "planning_input", "payload": _input(options=None)},
    # 计划项与提供方
    {"name": "item_ok", "kind": "plan_item", "payload": _item(3, action="copy")},
    {"name": "item_default_action", "kind": "plan_item", "payload": _without(_item(0), "action")},
    {"name": "item_negative", "kind": "plan_item", "payload": _item(-1)},
    {"name": "item_missing_sequence", "kind": "plan_item", "payload": _without(_item(0), "sequence")},
    {"name": "item_missing_target", "kind": "plan_item", "payload": _item(0, target_path="")},
    {"name": "item_empty_action", "kind": "plan_item", "payload": _item(0, action="")},
    {"name": "item_missing_source", "kind": "plan_item", "payload": _without(_item(0), "source_fileitem")},
    {"name": "item_source_without_storage", "kind": "plan_item", "payload": _item(0, source_fileitem={"path": "/a"})},
    {"name": "provider_ok", "kind": "provider_reference", "payload": dict(PROVIDER)},
    {"name": "provider_default_method", "kind": "provider_reference", "payload": {"plugin_id": "p", "plugin_name": "P"}},
    {"name": "provider_blank_id", "kind": "provider_reference", "payload": {"plugin_id": " \t", "plugin_name": "P"}},
    {"name": "provider_id_not_string", "kind": "provider_reference", "payload": {"plugin_id": 5, "plugin_name": "P"}},
    {"name": "provider_blank_name", "kind": "provider_reference", "payload": {"plugin_id": "p", "plugin_name": ""}},
    {"name": "provider_wrong_method", "kind": "provider_reference",
     "payload": {"plugin_id": "p", "plugin_name": "P", "method": "copy"}},
    {"name": "provider_not_object", "kind": "provider_reference", "payload": "p"},
    {"name": "invocation_ok", "kind": "provider_invocation", "payload": _invocation(
        target_storage="local", target_path="/library", transfer_type="move", scrape=False,
        library_type_folder=True, library_category_folder=None, preview=True)},
    {"name": "invocation_wrong_version", "kind": "provider_invocation", "payload": _invocation(schema_version=0)},
    {"name": "invocation_missing_fileitem", "kind": "provider_invocation",
     "payload": _without(_invocation(), "fileitem")},
    {"name": "invocation_fileitem_without_path", "kind": "provider_invocation",
     "payload": _invocation(fileitem={"storage": "local"})},
    {"name": "invocation_empty_kind", "kind": "provider_invocation", "payload": _invocation(meta_kind="")},
    {"name": "invocation_kind_not_string", "kind": "provider_invocation", "payload": _invocation(mediainfo_kind=3)},
    {"name": "invocation_text_not_string", "kind": "provider_invocation", "payload": _invocation(target_path=5)},
    {"name": "invocation_bool_not_bool", "kind": "provider_invocation", "payload": _invocation(scrape="yes")},
    {"name": "invocation_preview_not_bool", "kind": "provider_invocation", "payload": _invocation(preview=None)},
    {"name": "invocation_not_object", "kind": "provider_invocation", "payload": None},
    # 检查点
    {"name": "checkpoint_v3_host", "kind": "checkpoint", "payload": _checkpoint()},
    {"name": "checkpoint_v2_host", "kind": "checkpoint", "payload": _checkpoint(2)},
    {"name": "checkpoint_v1_legacy_classification", "kind": "checkpoint", "payload": _checkpoint(
        1, resolved_mediainfo={**MEDIA, "classification": {"policy_revision": "4", "effective": {
            "category_id": " c ", "category_path": "动漫/日番", "rule_id": None, "source": "rule"}}})},
    {"name": "checkpoint_v1_legacy_category", "kind": "checkpoint",
     "payload": _checkpoint(1, resolved_mediainfo={**MEDIA, "category": "华语电影"})},
    {"name": "checkpoint_v1_legacy_invalid_path", "kind": "checkpoint",
     "payload": _checkpoint(1, resolved_mediainfo={**MEDIA, "library_category": "../x"})},
    {"name": "checkpoint_v1_invocation_media", "kind": "checkpoint", "payload": _checkpoint(
        1, resolved_mediainfo=None, resolved_mediainfo_kind=None, target_storage="", root_target_path="",
        final_target_path="", resolved_transfer_type="", items=[], legacy_transfer_providers=[dict(PROVIDER)],
        provider_invocation=_invocation(mediainfo={**MEDIA, "library_category": "纪录片"}))},
    {"name": "checkpoint_v1_no_media", "kind": "checkpoint",
     "payload": _checkpoint(1, resolved_mediainfo=None, resolved_mediainfo_kind=None)},
    {"name": "checkpoint_provider_pending", "kind": "checkpoint", "payload": _provider_checkpoint()},
    {"name": "checkpoint_rejection", "kind": "checkpoint", "payload": _checkpoint(
        items=[], rejection_error="未找到有效的媒体库目录", classification_snapshot=dict(EMPTY_CLASSIFICATION))},
    {"name": "checkpoint_skip", "kind": "checkpoint",
     "payload": _checkpoint(items=[], skip_reason="源目录中没有可整理文件")},
    {"name": "checkpoint_preview_empty", "kind": "checkpoint", "payload": _checkpoint(items=[], preview=True)},
    {"name": "checkpoint_multi_items", "kind": "checkpoint", "payload": _checkpoint(
        items=[_item(0), _item(1, source_fileitem={**SOURCE, "path": "/downloads/b.ass"})])},
    {"name": "checkpoint_cleanup_completed", "kind": "checkpoint",
     "payload": _checkpoint(pre_execution_cleanup_completed=True)},
    {"name": "checkpoint_classification_revision_string", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "classification_policy_revision": " 12 "})},
    {"name": "checkpoint_classification_path_list_rejected", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "library_category": ["电影"]})},
    {"name": "checkpoint_not_object", "kind": "checkpoint", "payload": "x"},
    {"name": "checkpoint_missing_input", "kind": "checkpoint", "payload": _without(_checkpoint(), "planning_input")},
    {"name": "checkpoint_input_invalid", "kind": "checkpoint",
     "payload": _checkpoint(planning_input=_input(schema_version=9))},
    {"name": "checkpoint_items_not_list", "kind": "checkpoint", "payload": _checkpoint(items={"0": {}})},
    {"name": "checkpoint_items_not_objects", "kind": "checkpoint", "payload": _checkpoint(items=[1])},
    {"name": "checkpoint_providers_not_list", "kind": "checkpoint", "payload": _checkpoint(legacy_transfer_providers={})},
    {"name": "checkpoint_providers_bad_entry", "kind": "checkpoint",
     "payload": _checkpoint(legacy_transfer_providers=["p"])},
    {"name": "checkpoint_invocation_not_object", "kind": "checkpoint", "payload": _checkpoint(provider_invocation=[])},
    {"name": "checkpoint_unknown_version", "kind": "checkpoint", "payload": _checkpoint(4)},
    {"name": "checkpoint_missing_version", "kind": "checkpoint", "payload": _without(_checkpoint(), "schema_version")},
    {"name": "checkpoint_classification_missing", "kind": "checkpoint",
     "payload": _without(_checkpoint(), "classification_snapshot")},
    {"name": "checkpoint_classification_missing_field", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot=_without(CLASSIFICATION, "classification_source"))},
    {"name": "checkpoint_classification_field_type", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "classification_rule_id": 3})},
    {"name": "checkpoint_classification_absolute_path", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "library_category": "/电影"})},
    {"name": "checkpoint_classification_backslash", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "library_category": "电影\\华语"})},
    {"name": "checkpoint_classification_traversal", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "library_category": "电影/../x"})},
    {"name": "checkpoint_classification_not_canonical", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "library_category": "电影//华语 "})},
    {"name": "checkpoint_classification_bool_revision", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "classification_policy_revision": True})},
    {"name": "checkpoint_classification_float_revision", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "classification_policy_revision": 1.5})},
    {"name": "checkpoint_classification_bad_revision_text", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot={**CLASSIFICATION, "classification_policy_revision": "x1"})},
    {"name": "checkpoint_classification_not_object", "kind": "checkpoint",
     "payload": _checkpoint(classification_snapshot="电影")},
    {"name": "checkpoint_resolved_meta_not_object", "kind": "checkpoint", "payload": _checkpoint(resolved_meta=1)},
    {"name": "checkpoint_cleanup_not_bool", "kind": "checkpoint",
     "payload": _checkpoint(pre_execution_cleanup_completed=None)},
    {"name": "checkpoint_duplicate_providers", "kind": "checkpoint", "payload": _provider_checkpoint(
        legacy_transfer_providers=[dict(PROVIDER), {**PROVIDER, "plugin_name": "B"}])},
    {"name": "checkpoint_resolved_kind_empty", "kind": "checkpoint", "payload": _checkpoint(resolved_meta_kind="")},
    {"name": "checkpoint_provider_without_providers", "kind": "checkpoint",
     "payload": _provider_checkpoint(legacy_transfer_providers=[])},
    {"name": "checkpoint_provider_cleanup_done", "kind": "checkpoint",
     "payload": _provider_checkpoint(pre_execution_cleanup_completed=True)},
    {"name": "checkpoint_provider_missing_context", "kind": "checkpoint",
     "payload": _provider_checkpoint(provider_invocation=_invocation(meta={}))},
    {"name": "checkpoint_provider_with_host_plan", "kind": "checkpoint",
     "payload": _provider_checkpoint(target_storage="local")},
    {"name": "checkpoint_provider_with_skip", "kind": "checkpoint",
     "payload": _provider_checkpoint(skip_reason="跳过")},
    {"name": "checkpoint_missing_target", "kind": "checkpoint", "payload": _checkpoint(root_target_path="")},
    {"name": "checkpoint_missing_transfer_type", "kind": "checkpoint", "payload": _checkpoint(resolved_transfer_type="")},
    {"name": "checkpoint_rejection_blank", "kind": "checkpoint",
     "payload": _checkpoint(items=[], rejection_error="\u3000 ")},
    {"name": "checkpoint_rejection_with_items", "kind": "checkpoint", "payload": _checkpoint(rejection_error="拒绝")},
    {"name": "checkpoint_sequence_gap", "kind": "checkpoint", "payload": _checkpoint(items=[_item(0), _item(2)])},
    {"name": "checkpoint_empty_without_reason", "kind": "checkpoint", "payload": _checkpoint(items=[])},
    {"name": "checkpoint_item_invalid", "kind": "checkpoint", "payload": _checkpoint(items=[_item(0, target_storage="")])},
]

# effective_classification_snapshot：MediaInfo 字段（classification 为 ClassificationResult 的 JSON 形式）。
EFFECTIVE_CASES: list[dict[str, Any]] = [
    {"name": "none", "media": None},
    {"name": "empty", "media": {}},
    {"name": "effective", "media": {"library_category": "电影/华语", "classification": {
        "effective": {"category_id": " cat ", "category_path": ["电影", " 华语 ", ""], "rule_id": "r",
                      "source": "rule"}, "policy_revision": 5, "state": "complete"}}},
    {"name": "effective_invalid_path", "media": {"classification": {
        "effective": {"category_id": "cat", "category_path": ["..", "x"], "rule_id": None, "source": None},
        "policy_revision": 0, "state": "complete"}}},
    {"name": "no_effective_uses_library", "media": {"library_category": "动漫", "category": "其他", "classification": {
        "policy_revision": 2, "state": "not_evaluated"}}},
    {"name": "legacy_category", "media": {"category": "纪录片/自然"}},
    {"name": "legacy_invalid", "media": {"library_category": "a\\b"}},
]


# ---------------------------------------------------------------------------
# 准入仓储操作序列
# ---------------------------------------------------------------------------
def _src(path: str, storage: str = "local") -> dict[str, Any]:
    name = path.rsplit("/", 1)[-1]
    return {"storage": storage, "path": path, "type": "file", "name": name, "basename": name.rsplit(".", 1)[0],
            "extension": name.rsplit(".", 1)[-1]}


def _adm_input(path: str, storage: str = "local", title: str = "Movie") -> dict[str, Any]:
    return {"schema_version": 1, "source_fileitem": _src(path, storage), "meta": {"name": title},
            "mediainfo": {"title": title}, "options": {"manual": False}}


def _adm_skip(input_payload: dict[str, Any]) -> dict[str, Any]:
    return {"schema_version": 3, "planning_input": input_payload, "target_storage": "local",
            "root_target_path": "/library", "final_target_path": "/library", "resolved_transfer_type": "copy",
            "items": [], "skip_reason": "测试跳过计划", "classification_snapshot": dict(EMPTY_CLASSIFICATION)}


def _adm_provider(input_payload: dict[str, Any]) -> dict[str, Any]:
    invocation = {"schema_version": 1, "fileitem": input_payload["source_fileitem"], "meta": input_payload["meta"],
                  "meta_kind": "MetaVideo", "mediainfo": input_payload["mediainfo"], "mediainfo_kind": "MediaInfo"}
    return {"schema_version": 3, "planning_input": input_payload, "target_storage": "", "root_target_path": "",
            "final_target_path": "", "resolved_transfer_type": "", "items": [],
            "resolved_meta": input_payload["meta"], "resolved_meta_kind": "MetaVideo",
            "resolved_mediainfo": input_payload["mediainfo"], "resolved_mediainfo_kind": "MediaInfo",
            "legacy_transfer_providers": [dict(PROVIDER)], "provider_invocation": invocation,
            "classification_snapshot": dict(EMPTY_CLASSIFICATION)}


def _adm_host(input_payload: dict[str, Any]) -> dict[str, Any]:
    source = input_payload["source_fileitem"]
    return {"schema_version": 3, "planning_input": input_payload, "target_storage": "local",
            "root_target_path": "/library", "final_target_path": "/library/Movie/Movie.mkv",
            "resolved_transfer_type": "move",
            "items": [{"sequence": 0, "source_fileitem": source, "target_storage": "local",
                       "target_path": "/library/Movie/Movie.mkv"}],
            "resolved_meta": input_payload["meta"], "resolved_meta_kind": "MetaVideo",
            "resolved_mediainfo": input_payload["mediainfo"], "resolved_mediainfo_kind": "MediaInfo",
            "need_rename": True, "overwrite_mode": "never", "classification_snapshot": dict(CLASSIFICATION)}


A = _adm_input("/downloads/A.mkv")
A_OTHER = _adm_input("/downloads/A.mkv", title="Other")
B = _adm_input("/downloads/B.mkv")
C = _adm_input("/downloads/C.mkv")
D = _adm_input("/downloads/D.mkv")
E = _adm_input("/downloads/E.mkv")
F = _adm_input("/downloads/F.mkv")
G = _adm_input("/downloads/G.mkv")
H = _adm_input("/downloads/H.mkv")
SMB = _adm_input("/share/S.mkv", storage="smb")
NAS = _adm_input("/share/S.mkv", storage="nas-home")

# 操作：admit/claim_task/claim_recoverable/heartbeat/release_claim/record_enqueue_failure/checkpoint_plan/
# record_planning_failure/abandon_unstarted/get_task_id/sql/snapshot。ref 引用此前 claim 得到的租约（按名字），
# task 引用此前准入得到的任务（按名字）；at 是相对 T0 的秒数，同一步内时钟不走动。
ADMISSION_OPS: list[dict[str, Any]] = [
    {"op": "admit", "at": 0, "as": "A", "storage": "local", "src_path": "/downloads/A.mkv", "input": A},
    {"op": "admit", "at": 1, "storage": "local", "src_path": "/downloads/A.mkv", "input": A},
    {"op": "admit", "at": 1, "storage": "local", "src_path": "/downloads/A.mkv", "input": A_OTHER},
    {"op": "admit", "at": 1, "storage": "local", "src_path": "/downloads/other.mkv", "input": A},
    {"op": "admit", "at": 1, "storage": "", "src_path": "/downloads/A.mkv", "input": A},
    {"op": "get_task_id", "storage": "local", "src_path": "/downloads/A.mkv"},
    {"op": "get_task_id", "storage": "local", "src_path": "/downloads/missing.mkv"},
    {"op": "claim_task", "at": 2, "task": "A", "owner": "worker-1", "lease_seconds": 120, "as": "A1"},
    {"op": "claim_task", "at": 3, "task": "A", "owner": "worker-2", "lease_seconds": 120},
    {"op": "claim_task", "at": 3, "task": "A", "owner": "", "lease_seconds": 120},
    {"op": "claim_task", "at": 3, "task": "A", "owner": "worker-2", "lease_seconds": 0},
    {"op": "claim_task", "at": 3, "task_id": "", "owner": "worker-2", "lease_seconds": 10},
    {"op": "claim_task", "at": 3, "task_id": "no-such-task", "owner": "worker-2", "lease_seconds": 10},
    {"op": "heartbeat", "at": 4, "task": "A", "token": "stale-token", "lease_seconds": 120},
    {"op": "heartbeat", "at": 30.5, "ref": "A1", "lease_seconds": 120},
    {"op": "heartbeat", "at": 31, "ref": "A1", "lease_seconds": 0},
    {"op": "heartbeat", "at": 31, "task_id": "", "token": "x", "lease_seconds": 1},
    {"op": "checkpoint_plan", "at": 40, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_provider(A)},
    {"op": "snapshot"},
    {"op": "checkpoint_plan", "at": 41, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_provider(A)},
    {"op": "checkpoint_plan", "at": 42, "ref": "A1", "fingerprint_of": B, "checkpoint": _adm_provider(A)},
    {"op": "checkpoint_plan", "at": 42, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_provider(B)},
    {"op": "record_planning_failure", "at": 43, "ref": "A1", "error": "provider 暂时不可用"},
    {"op": "checkpoint_plan", "at": 44, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_host(A)},
    {"op": "checkpoint_plan", "at": 45, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_host(A)},
    {"op": "checkpoint_plan", "at": 45, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_provider(A)},
    {"op": "checkpoint_plan", "at": 45, "ref": "A1", "fingerprint_of": A, "checkpoint": _adm_skip(A)},
    {"op": "record_planning_failure", "at": 46, "ref": "A1", "error": "planned 后不再记录"},
    {"op": "record_enqueue_failure", "at": 47, "task": "A", "error": "持有租约时不记录"},
    {"op": "release_claim", "at": 50, "ref": "A1", "error": "整理宿主关闭"},
    {"op": "release_claim", "at": 51, "ref": "A1", "error": None},
    {"op": "release_claim", "at": 51, "task_id": "", "token": "x"},
    {"op": "record_enqueue_failure", "at": 52, "task": "A", "error": "入队失败"},
    {"op": "record_enqueue_failure", "at": 52, "task_id": "", "error": "x"},
    {"op": "snapshot"},
    # 租约过期：检查点与心跳被 fencing，另一 worker 接管
    {"op": "admit", "at": 60, "as": "B", "storage": "local", "src_path": "/downloads/B.mkv", "input": B},
    {"op": "claim_task", "at": 61, "task": "B", "owner": "worker-1", "lease_seconds": 30, "as": "B1"},
    {"op": "checkpoint_plan", "at": 91, "ref": "B1", "fingerprint_of": B, "checkpoint": _adm_skip(B)},
    {"op": "heartbeat", "at": 91, "ref": "B1", "lease_seconds": 30},
    {"op": "record_planning_failure", "at": 91, "ref": "B1", "error": "过期"},
    {"op": "release_claim", "at": 91, "ref": "B1", "error": "过期释放"},
    {"op": "claim_task", "at": 92, "task": "B", "owner": "worker-2", "lease_seconds": 60, "as": "B2"},
    {"op": "record_planning_failure", "at": 93, "ref": "B2", "error": "识别失败"},
    {"op": "abandon_unstarted", "at": 94, "ref": "B1"},
    {"op": "abandon_unstarted", "at": 94, "task_id": "", "token": "x"},
    {"op": "snapshot"},
    {"op": "abandon_unstarted", "at": 94, "ref": "B2"},
    # planned 任务不可注销；带执行步骤的任务不可注销
    {"op": "claim_task", "at": 100, "task": "A", "owner": "worker-3", "lease_seconds": 60, "as": "A3"},
    {"op": "abandon_unstarted", "at": 101, "ref": "A3"},
    {"op": "admit", "at": 102, "as": "C", "storage": "local", "src_path": "/downloads/C.mkv", "input": C},
    {"op": "claim_task", "at": 103, "task": "C", "owner": "worker-3", "lease_seconds": 60, "as": "C3"},
    {"op": "sql", "sql": "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, ordinal, "
                         "phase, kind, state, attempt_count, intent_version, intent_payload, prepared_at, updated_at) "
                         "VALUES ('{task:C}', 'op-c', 'fp', 0, 'planning', 'reject', 'prepared', 0, 1, '{{}}', "
                         "'2026-08-27 10:01:43.000000', '2026-08-27 18:01:43')"},
    {"op": "abandon_unstarted", "at": 104, "ref": "C3"},
    {"op": "release_claim", "at": 105, "ref": "C3", "error": None},
    {"op": "release_claim", "at": 105, "ref": "A3", "error": None},
    # 批量恢复：登记顺序、投影损坏留存诊断、限额与游标
    {"op": "admit", "at": 110, "as": "D", "storage": "local", "src_path": "/downloads/D.mkv", "input": D},
    {"op": "admit", "at": 111, "as": "E", "storage": "local", "src_path": "/downloads/E.mkv", "input": E},
    {"op": "admit", "at": 112, "as": "F", "storage": "local", "src_path": "/downloads/F.mkv", "input": F},
    {"op": "sql", "sql": "UPDATE transferpending SET input_fingerprint = 'bad' WHERE task_id = '{task:D}'"},
    {"op": "sql", "sql": "UPDATE transferpending SET input_version = 2 WHERE task_id = '{task:E}'"},
    {"op": "claim_recoverable", "at": 113, "owner": "worker-r", "limit": 2, "lease_seconds": 60, "as": "R1"},
    {"op": "snapshot"},
    {"op": "claim_recoverable", "at": 114, "owner": "worker-r", "limit": 5, "lease_seconds": 60, "as": "R2"},
    {"op": "claim_recoverable", "at": 115, "owner": "worker-r", "limit": 0, "lease_seconds": 60},
    {"op": "claim_recoverable", "at": 115, "owner": "", "limit": 1, "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET input_version = 1, input_fingerprint = "
                         "(SELECT input_fingerprint FROM transferpending WHERE task_id = '{task:F}') "
                         "WHERE task_id = '{task:E}'"},
    {"op": "claim_task", "at": 116, "task": "E", "owner": "worker-r", "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET input_fingerprint = "
                         "(SELECT input_fingerprint FROM transferpending WHERE task_id = '{task:C}') "
                         "WHERE task_id = '{task:E}'"},
    {"op": "sql", "sql": "UPDATE transferpending SET planning_input = "
                         "(SELECT planning_input FROM transferpending WHERE task_id = '{task:C}') "
                         "WHERE task_id = '{task:E}'"},
    {"op": "claim_task", "at": 117, "task": "E", "owner": "worker-r", "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'planned' WHERE task_id = '{task:F}'"},
    {"op": "claim_task", "at": 118, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "admit", "at": 118, "storage": "local", "src_path": "/downloads/F.mkv", "input": F},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'accepted', checkpoint_version = 3, "
                         "checkpoint_payload = (SELECT checkpoint_payload FROM transferpending "
                         "WHERE task_id = '{task:A}') WHERE task_id = '{task:F}'"},
    {"op": "claim_task", "at": 119, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'planned', checkpoint_version = 2 "
                         "WHERE task_id = '{task:F}'"},
    {"op": "claim_task", "at": 119, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'unknown' WHERE task_id = '{task:F}'"},
    {"op": "claim_task", "at": 120, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "sql", "sql": "UPDATE transferpending SET execution_state = 'retry_wait', retry_due_at = "
                         "'2026-08-27 10:03:00.000000', state = 'accepted', checkpoint_version = NULL, "
                         "checkpoint_payload = NULL WHERE task_id = '{task:F}'"},
    {"op": "claim_task", "at": 121, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "claim_task", "at": 180, "task": "F", "owner": "worker-r", "lease_seconds": 60},
    {"op": "snapshot"},
    # 显式重做：有效租约与历史绑定阻止替换，失效旧任务被原子替换
    {"op": "admit", "at": 200, "as": "G", "storage": "local", "src_path": "/downloads/G.mkv", "input": G},
    {"op": "claim_task", "at": 201, "task": "G", "owner": "worker-1", "lease_seconds": 60, "as": "G1"},
    {"op": "admit", "at": 202, "storage": "local", "src_path": "/downloads/G.mkv", "input": G,
     "replace_inactive": True},
    {"op": "release_claim", "at": 203, "ref": "G1", "error": None},
    {"op": "admit", "at": 204, "as": "G2", "storage": "local", "src_path": "/downloads/G.mkv", "input": G,
     "replace_inactive": True},
    {"op": "sql", "sql": "INSERT INTO transferhistory (src_storage, src, transfer_task_id, transfer_settlement_revision, "
                         "date) VALUES ('local', '/downloads/G.mkv', '{task:G2}', 1, '2026-08-27 18:03:25')"},
    {"op": "admit", "at": 205, "storage": "local", "src_path": "/downloads/G.mkv", "input": G,
     "replace_inactive": True},
    {"op": "admit", "at": 206, "as": "H", "storage": "local", "src_path": "/downloads/H.mkv", "input": H,
     "replace_inactive": True},
    # 旧类型别名：首实例查重与显式重做
    {"op": "admit", "at": 210, "as": "SMB", "storage": "smb", "src_path": "/share/S.mkv", "input": SMB},
    {"op": "admit", "at": 211, "storage": "nas-home", "src_path": "/share/S.mkv", "input": NAS,
     "legacy_storages": ["smb", "nas-home", "smb"]},
    {"op": "admit", "at": 212, "as": "NAS", "storage": "nas-home", "src_path": "/share/S.mkv", "input": NAS,
     "legacy_storages": ["smb"], "replace_inactive": True},
    {"op": "admit", "at": 213, "storage": "nas-home", "src_path": "/share/S.mkv", "input": NAS,
     "legacy_storages": ["smb"]},
    # 唯一约束冲突：生成的任务标识与既有任务相同且源身份下没有记录
    {"op": "admit", "at": 214, "storage": "local", "src_path": "/downloads/I.mkv",
     "input": _adm_input("/downloads/I.mkv"), "task_id_from": "H"},
    {"op": "snapshot"},
]


# 恢复操作：admit/claim_task/sql/snapshot 同准入；get_snapshot（执行快照 asdict）、ai_takeover
# （``ai_takeover_rejection``）、grant（``TransferExecutionCommand.grant_manual_identity_authorization``，
# pad 为真时任务标识两侧加空白）、isolate（``isolate_unhandled_failure``）。
X = _adm_input("/downloads/X.mkv")
Y = _adm_input("/downloads/Y.mkv")
Z = _adm_input("/downloads/Z.mkv")
_HISTORY_SQL = ("INSERT INTO transferhistory (id, src_storage, src, status, transfer_task_id, "
                "transfer_settlement_revision, date) VALUES ({id}, 'local', '{src}', false, '{{task:{task}}}', "
                "{revision}, '2026-08-27 18:00:05')")
_LEASE_SQL = ("UPDATE transferpending SET execution_state = '{state}', lease_owner = 'worker-x', "
              "lease_token = '{token}', lease_expires_at = '{expires}', heartbeat_at = '2026-08-27 10:00:00.000000' "
              "WHERE task_id = '{{task:{task}}}'")
RECOVERY_OPS: list[dict[str, Any]] = [
    {"op": "admit", "at": 0, "as": "X", "storage": "local", "src_path": "/downloads/X.mkv", "input": X},
    {"op": "admit", "at": 1, "as": "Y", "storage": "local", "src_path": "/downloads/Y.mkv", "input": Y},
    {"op": "admit", "at": 2, "as": "Z", "storage": "local", "src_path": "/downloads/Z.mkv", "input": Z},
    {"op": "get_snapshot", "task": "X"},
    {"op": "get_snapshot", "task_id": "missing"},
    # X：失败终态绑定历史 41（结算版本 2）
    {"op": "sql", "sql": _HISTORY_SQL.format(id=41, src="/downloads/X.mkv", task="X", revision=2)},
    {"op": "sql", "sql": "UPDATE transferpending SET execution_state = 'failed', terminal_history_id = 41, "
                         "settlement_revision = 2, last_error = '识别失败' WHERE task_id = '{task:X}'"},
    {"op": "get_snapshot", "task": "X"},
    {"op": "ai_takeover", "history_id": 41, "task": "X"},
    {"op": "ai_takeover", "history_id": 42, "task": "X"},
    {"op": "ai_takeover", "history_id": 41, "task_id": None},
    {"op": "ai_takeover", "history_id": 41, "task_id": ""},
    {"op": "ai_takeover", "history_id": 41, "task_id": "missing"},
    {"op": "grant", "at": 10, "history_id": 0, "task": "X", "settlement_revision": 2},
    {"op": "grant", "at": 10, "history_id": 41, "task_id": "  ", "settlement_revision": 2},
    {"op": "grant", "at": 10, "history_id": 41, "task": "X", "settlement_revision": 0},
    {"op": "grant", "at": 10, "history_id": 41, "task": "X", "settlement_revision": 1},
    {"op": "grant", "at": 10, "history_id": 99, "task": "X", "settlement_revision": 2},
    {"op": "grant", "at": 10, "history_id": 41, "task_id": "missing", "settlement_revision": 2},
    {"op": "grant", "at": 11.25, "history_id": 41, "task": "X", "settlement_revision": 2, "pad": True},
    {"op": "snapshot"},
    {"op": "grant", "at": 12.5, "history_id": 41, "task": "X", "settlement_revision": 2},
    # 有效租约阻止授权；到期租约被清除后授权
    {"op": "sql", "sql": _LEASE_SQL.format(state="failed", token="tok-x", expires="2026-08-27 10:01:00.000000",
                                           task="X")},
    {"op": "grant", "at": 20, "history_id": 41, "task": "X", "settlement_revision": 2},
    {"op": "snapshot"},
    {"op": "grant", "at": 60, "history_id": 41, "task": "X", "settlement_revision": 2},
    # 历史结算版本变化
    {"op": "sql", "sql": "UPDATE transferhistory SET transfer_settlement_revision = 3 WHERE id = 41"},
    {"op": "grant", "at": 61, "history_id": 41, "task": "X", "settlement_revision": 2},
    {"op": "sql", "sql": "UPDATE transferhistory SET transfer_settlement_revision = 2 WHERE id = 41"},
    # 非失败终态
    {"op": "sql", "sql": "UPDATE transferpending SET execution_state = 'manual_review' WHERE task_id = '{task:X}'"},
    {"op": "grant", "at": 62, "history_id": 41, "task": "X", "settlement_revision": 2},
    {"op": "ai_takeover", "history_id": 41, "task": "X"},
    {"op": "sql", "sql": "UPDATE transferpending SET execution_state = 'failed' WHERE task_id = '{task:X}'"},
    # Y：未记账异常隔离（复核凭据创建、复用）
    {"op": "claim_task", "at": 70, "task": "Y", "owner": "worker-1", "lease_seconds": 60, "as": "Y1"},
    {"op": "isolate", "at": 71, "task": "Y", "token": "stale", "error": "x"},
    {"op": "isolate", "at": 71, "ref": "Y1", "error": "未记账异常：boom"},
    {"op": "isolate", "at": 72, "ref": "Y1", "error": "租约已释放"},
    {"op": "get_snapshot", "task": "Y"},
    {"op": "snapshot"},
    {"op": "sql", "sql": _LEASE_SQL.format(state="running", token="tok-y", expires="2026-08-27 10:03:00.000000",
                                           task="Y")},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'planned' WHERE task_id = '{task:Y}'"},
    {"op": "isolate", "at": 80, "task": "Y", "token": "tok-y", "error": "第二次异常"},
    {"op": "sql", "sql": _LEASE_SQL.format(state="retry_wait", token="tok-y2", expires="2026-08-27 10:01:30.000000",
                                           task="Y")},
    {"op": "isolate", "at": 90, "task": "Y", "token": "tok-y2", "error": "租约到期"},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'unknown', lease_expires_at = "
                         "'2026-08-27 10:05:00.000000' WHERE task_id = '{task:Y}'"},
    {"op": "isolate", "at": 91, "task": "Y", "token": "tok-y2", "error": "规划状态无效"},
    {"op": "sql", "sql": "UPDATE transferpending SET state = 'accepted', execution_state = 'failed' "
                         "WHERE task_id = '{task:Y}'"},
    {"op": "isolate", "at": 92, "task": "Y", "token": "tok-y2", "error": "已终态"},
    {"op": "sql", "sql": _HISTORY_SQL.format(id=43, src="/downloads/Y.mkv", task="Y", revision=1)},
    {"op": "sql", "sql": "UPDATE transferpending SET execution_state = 'manual_review', terminal_history_id = 43, "
                         "lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL "
                         "WHERE task_id = '{task:Y}'"},
    {"op": "ai_takeover", "history_id": 43, "task": "Y"},
    {"op": "get_snapshot", "task": "Y"},
    # Z：执行中、已有执行检查点、损坏检查点与未知步骤状态
    {"op": "sql", "sql": _LEASE_SQL.format(state="running", token="tok-z", expires="2026-08-27 10:05:00.000000",
                                           task="Z")},
    {"op": "sql", "sql": "UPDATE transferpending SET terminal_history_id = 44 WHERE task_id = '{task:Z}'"},
    {"op": "ai_takeover", "history_id": 44, "task": "Z"},
    {"op": "sql", "sql": "UPDATE transferpending SET execution_version = 1, execution_payload = "
                         "'{\"schema_version\": 1}', execution_fingerprint = 'bad' WHERE task_id = '{task:Z}'"},
    {"op": "isolate", "at": 100, "task": "Z", "token": "tok-z", "error": "执行检查点已存在"},
    {"op": "get_snapshot", "task": "Z"},
    {"op": "ai_takeover", "history_id": 44, "task": "Z"},
    {"op": "sql", "sql": "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, ordinal, "
                         "phase, kind, state, attempt_count, intent_version, intent_payload, prepared_at, updated_at) "
                         "VALUES ('{task:X}', 'op-x', 'fp', 0, 'planning', 'reject', 'bogus', 0, 1, '{{}}', "
                         "'2026-08-27 18:01:40', '2026-08-27 18:01:40')"},
    {"op": "get_snapshot", "task": "X"},
    {"op": "ai_takeover", "history_id": 41, "task": "X"},
    {"op": "snapshot"},
]


# ---------------------------------------------------------------------------
# 规划场景
# ---------------------------------------------------------------------------
TREE_MTIME = 1700000000.0
# 只有本地存储：存储身份快照没有远端实例，规划输入不写 ``_storage_identity``。
STORAGES: list[dict[str, Any]] = [{"id": "local", "type": "local", "name": "本地", "config": {}}]

# 目录树：路径相对临时根目录，dir 结尾为 "/"。
PLAN_TREE: list[str] = [
    "downloads/Movie.2024.1080p.WEB-DL.mkv",
    "downloads/Show.S01E02.1080p.mkv",
    "downloads/Show.S01E02.chs.srt",
    "downloads/Show.S01E01-E03.mkv",
    "downloads/Show.NCOP1.mkv",
    "downloads/Show.Extra.mkv",
    "downloads/poster.jpg",
    "downloads/Pack/",
    "downloads/Pack/Movie.2024.mkv",
    "downloads/Pack/Sub/",
    "downloads/Pack/Sub/Movie.2024.chs.srt",
    "downloads/Empty/",
    "downloads/Show.S02.Disc1/",
    "downloads/Show.S02.Disc1/BDMV/",
    "downloads/Show.S02.Disc1/BDMV/index.bdmv",
    "library/occupied",
]

MOVIE = {"type": "电影", "title": "测试电影", "year": "2024", "tmdb_id": 7, "media_source": "themoviedb",
         "media_id": "7", "category": "华语电影", "library_category": "华语电影"}
TV = {"type": "电视剧", "title": "测试剧", "year": "2026", "tmdb_id": 9, "media_source": "themoviedb",
      "media_id": "9", "season": 1}
EPISODES = [{"episode_number": 2, "name": "第二集", "air_date": "2026-01-08", "season_number": 1}]
LIB_DIR = {"name": "媒体库", "storage": "local", "download_path": f"{R}/downloads", "library_path": f"{R}/library",
           "library_storage": "local", "transfer_type": "copy", "overwrite_mode": "never", "renaming": True,
           "scraping": True, "notify": True, "library_type_folder": True, "library_category_folder": True}

PLAN_CASES: list[dict[str, Any]] = [
    {"name": "movie_directory", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE, "task": {"target_directory": LIB_DIR}},
    {"name": "movie_directory_overrides", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_directory": {**LIB_DIR, "transfer_type": None}, "transfer_type": "link", "scrape": None,
              "library_type_folder": False, "library_category_folder": None, "manual": True,
              "username": "admin", "downloader": "qb", "download_hash": "abc"}},
    {"name": "movie_directory_without_type", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_directory": {**LIB_DIR, "transfer_type": None}}},
    {"name": "movie_directory_without_library", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_directory": {**LIB_DIR, "library_path": None}}},
    {"name": "movie_no_rename", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_directory": {**LIB_DIR, "renaming": False, "library_type_folder": False,
                                   "library_category_folder": False}, "scrape": True}},
    {"name": "movie_explicit_target", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_path": f"{R}/custom", "transfer_type": "move", "library_type_folder": True,
              "library_category_folder": True, "scrape": None}},
    {"name": "movie_explicit_target_storage", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_path": f"{R}/custom", "target_storage": "local", "transfer_type": "copy"}},
    {"name": "movie_explicit_target_without_type", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE, "task": {"target_path": f"{R}/custom"}},
    {"name": "movie_target_is_file", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_path": f"{R}/library/occupied", "transfer_type": "copy"}},
    {"name": "movie_no_directory_rejected", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE, "task": {"transfer_type": "copy"}},
    {"name": "source_missing", "path": "downloads/missing.mkv", "missing": True,
     "meta": {"title": "missing.mkv"}, "media": MOVIE, "task": {"target_directory": LIB_DIR}},
    {"name": "tv_episode", "path": "downloads/Show.S01E02.1080p.mkv", "meta": {"title": "Show.S01E02.1080p.mkv"},
     "media": TV, "episodes": EPISODES, "task": {"target_directory": LIB_DIR}},
    {"name": "tv_subtitle", "path": "downloads/Show.S01E02.chs.srt", "meta": {"title": "Show.S01E02.chs.srt"},
     "media": TV, "task": {"target_directory": LIB_DIR}},
    {"name": "tv_multi_episode", "path": "downloads/Show.S01E01-E03.mkv", "meta": {"title": "Show.S01E01-E03.mkv"},
     "media": TV, "task": {"target_directory": LIB_DIR}},
    {"name": "tv_special_extra", "path": "downloads/Show.NCOP1.mkv",
     "meta": {"title": "Show.NCOP1.mkv", "set": {"type": "电视剧", "begin_episode": None, "end_episode": None}},
     "media": TV, "task": {"target_directory": LIB_DIR}},
    {"name": "tv_missing_episode_rejected", "path": "downloads/Show.Extra.mkv",
     "meta": {"title": "Show.Extra.mkv", "set": {"type": "电视剧"}}, "media": TV,
     "task": {"target_directory": LIB_DIR}},
    {"name": "image_keeps_name", "path": "downloads/poster.jpg", "meta": {"title": "poster.jpg"}, "media": MOVIE,
     "task": {"target_directory": LIB_DIR}},
    {"name": "directory_items", "path": "downloads/Pack/", "meta": {"title": "Pack"}, "media": MOVIE,
     "task": {"target_directory": LIB_DIR}},
    {"name": "directory_items_no_rename", "path": "downloads/Pack/", "meta": {"title": "Pack"}, "media": MOVIE,
     "task": {"target_directory": {**LIB_DIR, "renaming": False}}},
    {"name": "directory_empty_skip", "path": "downloads/Empty/", "meta": {"title": "Empty"}, "media": MOVIE,
     "task": {"target_directory": LIB_DIR}},
    {"name": "directory_preview", "path": "downloads/Pack/", "meta": {"title": "Pack"}, "media": MOVIE,
     "task": {"target_directory": LIB_DIR, "preview": True}},
    {"name": "tv_bluray_directory", "path": "downloads/Show.S02.Disc1/",
     "meta": {"title": "Show.S02.Disc1", "set": {"type": "电视剧", "begin_season": 2, "begin_episode": None,
                                                 "part": "Disc1"}}, "media": TV,
     "task": {"target_directory": LIB_DIR}},
    {"name": "file_preview", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"}, "media": MOVIE,
     "task": {"target_directory": LIB_DIR, "preview": True}},
    {"name": "classification_effective", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv",
     "meta": {"title": "Movie.2024.1080p.WEB-DL.mkv"},
     "media": {**MOVIE, "category": "", "library_category": "电影/华语", "classification": {
         "recommended": None,
         "effective": {"category_id": "cat-zh", "category_path": ["电影", "华语"], "rule_id": "r1", "source": "rule"},
         "labels": [], "policy_revision": 4, "state": "complete"}},
     "task": {"target_directory": {**LIB_DIR, "library_type_folder": False}}},
    {"name": "meta_missing_rejection", "path": "downloads/Movie.2024.1080p.WEB-DL.mkv", "meta": None,
     "media": None, "task": {"target_directory": LIB_DIR, "transfer_type": "move"}, "rejection":
         "整理规划输入缺少文件名元数据，请重新预览并确认季集信息后重新整理"},
]


# ---------------------------------------------------------------------------
# 回放场景
# ---------------------------------------------------------------------------
REPLAY_TREE: list[str] = [
    "downloads/Planned.mkv",
    "downloads/Accepted.S01E02.mkv",
    "downloads/Legacy.2024.mkv",
    "downloads/NoQueue.mkv",
    "downloads/Bluray/",
    "downloads/Bluray/BDMV/",
    "downloads/Bluray/BDMV/index.bdmv",
]

# 每项：准入（文件名、规划输入的额外字段）、可选认领与检查点、可选 SQL；回放时 put_to_queue/旧入口的应答。
REPLAY_ROWS: list[dict[str, Any]] = [
    {"name": "planned", "path": "downloads/Planned.mkv", "checkpoint": "host",
     "input": {"options": {"scrape": True, "library_type_folder": True, "library_category_folder": False,
                           "manual": True, "username": "admin", "downloader": "qb", "download_hash": "h1",
                           "_meta_kind": "MetaVideo", "_mediainfo_kind": "MediaInfo"}}},
    {"name": "provider_pending", "path": "downloads/Planned.mkv", "storage": "nas", "checkpoint": "provider",
     "input": {"options": {"manual": False}}},
    {"name": "accepted_with_context", "path": "downloads/Accepted.S01E02.mkv",
     "input": {"meta": "tv", "mediainfo": "tv", "episodes_info": EPISODES, "media_source": "themoviedb",
               "media_id": "9", "media_type": "电视剧", "target_directory": LIB_DIR, "target_path": f"{R}/custom",
               "requested_transfer_type": "move",
               "options": {"scrape": None, "library_type_folder": None, "library_category_folder": True,
                           "manual": False, "username": "u", "_meta_kind": "MetaVideo",
                           "_mediainfo_kind": "MediaInfo",
                           "cleanup_dest_fileitem": {"storage": "local", "path": "/old/target.mkv"}}}},
    {"name": "accepted_legacy", "path": "downloads/Legacy.2024.mkv",
     "input": {"meta": None, "mediainfo": None, "media_source": "bogus", "media_type": "动画",
               "options": {"manual": True, "downloader": "tr", "download_hash": "h2"}}},
    {"name": "accepted_legacy_not_queued", "path": "downloads/NoQueue.mkv", "legacy_enqueue": False,
     "input": {"meta": None, "mediainfo": None}},
    {"name": "accepted_queue_refused", "path": "downloads/Accepted.S01E02.mkv", "storage": "local2",
     "queue": False, "input": {"meta": "tv", "mediainfo": "tv"}},
    {"name": "source_vanished", "path": "downloads/Vanished.mkv", "missing": True, "input": {}},
    {"name": "source_vanished_with_step", "path": "downloads/Vanished2.mkv", "missing": True, "step": True,
     "input": {}},
    {"name": "bluray_directory", "path": "downloads/Bluray/", "dir": True, "input": {"meta": None}},
    {"name": "remote_storage", "path": "remote/Remote.mkv", "storage": "alist", "missing": True, "input": {}},
    {"name": "corrupt_projection", "path": "downloads/Corrupt.mkv", "missing": True, "corrupt": True, "input": {}},
    {"name": "leased_elsewhere", "path": "downloads/Leased.mkv", "missing": True, "leased": True, "input": {}},
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str) -> dict[str, Any]:
    """导入 Python 版运行时：站点资源占位、运行期设置（文件系统代理关闭）、固定主机名、磁盘拓扑与识别装配（同命名契约）。"""
    import socket  # noqa: PLC0415

    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.application.directory import configure_disk_topology  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    # 文件系统代理关闭（直连模式），与 Rust 契约测试使用的 ``FsProxy`` 一致。
    values: dict[str, Any] = {"FS_PROXY_ENABLED": False}
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    socket.gethostname = lambda: HOSTNAME  # type: ignore[assignment]

    class FirstSegmentTopology:
        """首段路径相同即视为同盘。"""

        @staticmethod
        def is_same_disk(src: Path, dest: Path) -> bool:
            def head(path: Path) -> str:
                parts = [part for part in path.as_posix().split("/") if part]
                return parts[0] if parts else ""

            return head(src) == head(dest)

    configure_disk_topology(FirstSegmentTopology())
    from app.adapters.system import rust as rust_accelerator  # noqa: PLC0415
    from app.domain.meta.customization import configure_customization_provider  # noqa: PLC0415
    from app.domain.meta.releasegroup import configure_release_groups_provider  # noqa: PLC0415
    from app.domain.meta.runtime import configure_recognition_runtime  # noqa: PLC0415
    from app.domain.meta.variant import configure_content_variant_provider  # noqa: PLC0415
    from app.domain.meta.words import configure_custom_words_provider  # noqa: PLC0415
    from app.domain.metainfo import clear_rust_parse_options_cache  # noqa: PLC0415

    configure_customization_provider(lambda: [])
    configure_content_variant_provider(lambda: [])
    configure_release_groups_provider(lambda: [])
    configure_custom_words_provider(lambda: [])
    configure_recognition_runtime(
        media_extensions_provider=lambda: (*settings.RMT_MEDIAEXT, *settings.RMT_SUBEXT, *settings.RMT_AUDIOEXT),
        accelerator=rust_accelerator,
    )
    clear_rust_parse_options_cache()
    _configure_system_config({"Storages": STORAGES})
    return values


class MemoryRepository:
    """系统配置的内存实现（等同 SystemConfigOper 的读写语义）。"""

    def __init__(self, values: dict[str, Any]) -> None:
        import copy  # noqa: PLC0415

        self.copy = copy
        self.values = values

    @staticmethod
    def _key(key: Any) -> str:
        return getattr(key, "value", key)

    def get(self, key: Any = None) -> Any:
        return self.copy.deepcopy(self.values.get(self._key(key)))

    def set(self, key: Any, value: Any) -> Any:
        key = self._key(key)
        if key in self.values and self.values[key] == value:
            return None
        self.values[key] = self.copy.deepcopy(value)
        return True

    def update_atomically(self, key: Any, mutation: Any) -> Any:
        key = self._key(key)
        result, value = mutation(None, self.copy.deepcopy(self.values.get(key)))
        self.values[key] = self.copy.deepcopy(value)
        return result

    def delete(self, key: Any) -> bool:
        self.values.pop(self._key(key), None)
        return True


class SyncExecutor:
    async def run(self, func: Any) -> Any:
        return func()


def _configure_system_config(values: dict[str, Any]) -> None:
    from app.application import configuration  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415

    configuration.configure_system_config(StorageAwareSystemConfigService(
        repository=MemoryRepository(values), async_executor=SyncExecutor()))


def _error(err: BaseException) -> dict[str, Any]:
    return {"error": type(err).__name__, "message": str(err)}


def _plain(value: Any) -> Any:
    from enum import Enum  # noqa: PLC0415

    if isinstance(value, Enum):
        return value.value
    if isinstance(value, (list, tuple)):
        return [_plain(item) for item in value]
    return value


META_FIELDS = (
    "isfile", "title", "org_string", "subtitle", "cn_name", "en_name", "original_name", "year", "total_season",
    "begin_season", "end_season", "total_episode", "begin_episode", "end_episode", "part", "resource_type",
    "resource_effect", "resource_pix", "resource_team", "customization", "content_variant", "web_source",
    "video_encode", "video_bit", "audio_encode", "apply_words", "media_id", "episode_group", "fps",
)


def _meta(spec: dict[str, Any] | None) -> Any:
    if spec is None:
        return None
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    meta = MetaInfo(spec["title"], spec.get("subtitle"))
    for key, value in (spec.get("set") or {}).items():
        if key == "type":
            value = MediaType(value)
        setattr(meta, key, value)
    return meta


def _meta_snapshot(meta: Any) -> dict[str, Any] | None:
    """元数据字段快照（键名与 mp-meta ``MetaInfo`` 的序列化一致），另附 ``episode_list`` 与离散集号。"""
    if meta is None:
        return None
    from app.domain.meta.metaanime import MetaAnime  # noqa: PLC0415

    out: dict[str, Any] = {"kind": "anime" if isinstance(meta, MetaAnime) else "video"}
    for field in META_FIELDS:
        out[field] = _plain(getattr(meta, field, None))
    out["type"] = _plain(meta.type)
    out["media_source"] = _plain(getattr(meta, "media_source", None))
    out["episode_list"] = list(meta.episode_list)
    out["explicit_episodes"] = getattr(meta, "_explicit_episodes", None)
    return out


def _media(spec: dict[str, Any] | None) -> Any:
    if spec is None:
        return None
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.category import ClassificationResult  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    kwargs = dict(spec)
    if kwargs.get("type"):
        kwargs["type"] = MediaType(kwargs["type"])
    if kwargs.get("media_source"):
        kwargs["media_source"] = MediaSource(kwargs["media_source"])
    if isinstance(kwargs.get("classification"), dict):
        kwargs["classification"] = ClassificationResult.model_validate(kwargs["classification"])
    return MediaInfo(**kwargs)


def _canonical_sha(payload: Any) -> str:
    from app.application.transfer import checkpoint as codec  # noqa: PLC0415

    return hashlib.sha256(codec.canonical_json(payload).encode("utf-8")).hexdigest()


# 随宿主文件系统变化、无法在临时树上固定的文件项字段（ctime、设备与 inode、目录的 st_size）。
MASKED_CTIME = "<change_time_ns>"
MASKED_FILEID = "<fileid>"
MASKED_DIR_SIZE = "<dir_size>"


def _normalize(value: Any, root: str) -> Any:
    """临时根目录写成 ``<root>``，并遮盖文件项中随文件系统变化的字段。"""
    if isinstance(value, dict):
        out = {key: _normalize(item, root) for key, item in value.items()}
        if out.get("change_time_ns") is not None:
            out["change_time_ns"] = MASKED_CTIME
        if "storage" in out and "path" in out and out.get("fileid") is not None:
            out["fileid"] = MASKED_FILEID
        if out.get("type") == "dir" and "path" in out and isinstance(out.get("size"), int):
            out["size"] = MASKED_DIR_SIZE
        return out
    if isinstance(value, list):
        return [_normalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(root, R)
    return value


def _normalized_rows(engine: Any, root: str) -> list[dict[str, Any]]:
    """表行规范化：JSON 文本中的临时根目录写成 ``<root>``，与载荷一致的输入指纹换成规范化载荷的指纹。"""
    rows = []
    for row in _rows(engine):
        payload = json.loads(row["planning_input"])
        if row["input_fingerprint"] == _canonical_sha(payload):
            row["input_fingerprint"] = _canonical_sha(_normalize(payload, root))
        for key in ("planning_input", "checkpoint_payload"):
            if row[key] is not None:
                row[key] = row[key].replace(root, R)
        rows.append(_normalize(row, root))
    return rows


def _denormalize(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        return {key: _denormalize(item, root) for key, item in value.items()}
    if isinstance(value, list):
        return [_denormalize(item, root) for item in value]
    if isinstance(value, str):
        return value.replace(R, root)
    return value


def _build_tree(root: Path, entries: list[str]) -> None:
    for entry in entries:
        path = root / entry
        if entry.endswith("/"):
            path.mkdir(parents=True, exist_ok=True)
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(entry.encode("utf-8"))
            os.utime(path, (TREE_MTIME, TREE_MTIME))
    for entry in sorted(entries, key=len, reverse=True):
        if entry.endswith("/"):
            os.utime(root / entry, (TREE_MTIME, TREE_MTIME))


# ---------------------------------------------------------------------------
# 子进程：模型
# ---------------------------------------------------------------------------
def child_models(_payload: dict[str, Any]) -> dict[str, Any]:
    _bootstrap(_payload["python_repo"])
    from app.application.classification.reference import effective_classification_snapshot  # noqa: PLC0415
    from app.application.transfer import checkpoint as codec  # noqa: PLC0415
    from app.application.transfer.workflow import (  # noqa: PLC0415
        TransferPlanCheckpoint,
        TransferPlanItem,
        TransferPlanningInput,
        TransferProviderInvocationSnapshot,
        TransferProviderReference,
    )

    loaders = {
        "planning_input": TransferPlanningInput.from_payload,
        "plan_item": TransferPlanItem.from_payload,
        "provider_reference": TransferProviderReference.from_payload,
        "provider_invocation": TransferProviderInvocationSnapshot.from_payload,
        "checkpoint": TransferPlanCheckpoint.from_payload,
    }
    cases = []
    for case in MODEL_CASES:
        out = dict(case)
        try:
            value = loaders[case["kind"]](case["payload"])
        except Exception as err:  # noqa: BLE001
            out["result"] = _error(err)
        else:
            projected = value.to_payload()
            result: dict[str, Any] = {"payload": projected, "canonical": codec.canonical_json(projected)}
            if hasattr(value, "fingerprint"):
                result["fingerprint"] = value.fingerprint
            if case["kind"] == "checkpoint":
                result["is_provider_pending"] = value.is_provider_pending
                result["classification"] = codec.classification_snapshot_payload(value.classification_snapshot)
            out["result"] = result
        cases.append(out)
    effective = []
    for case in EFFECTIVE_CASES:
        media = _media(case["media"]) if case["media"] is not None else None
        snapshot = effective_classification_snapshot(media)
        effective.append({**case, "result": codec.classification_snapshot_payload(snapshot)})
    return {"cases": cases, "effective": effective}


# ---------------------------------------------------------------------------
# 子进程：准入仓储
# ---------------------------------------------------------------------------
PENDING_COLUMNS = (
    "id, task_id, storage, src_path, created_at, state, updated_at, last_error, input_version, "
    "planning_input::text AS planning_input, input_fingerprint, checkpoint_version, "
    "checkpoint_payload::text AS checkpoint_payload, planned_at, lease_owner, lease_token, lease_expires_at, "
    "heartbeat_at, attempt_count, execution_state, retry_generation, retry_count, retry_due_at"
)


def _rows(engine: Any) -> list[dict[str, Any]]:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.connect() as conn:
        result = conn.execute(text(f"SELECT {PENDING_COLUMNS} FROM transferpending ORDER BY id"))
        return [dict(row._mapping) for row in result]


def _admission_dict(admission: Any) -> Any:
    if admission is None:
        return None
    return {
        "task_id": admission.task_id, "storage": admission.storage, "src_path": admission.src_path,
        "state": admission.state, "created_at": admission.created_at, "updated_at": admission.updated_at,
        "last_error": admission.last_error, "input_fingerprint": admission.input_fingerprint,
        "planning_input": admission.planning_input.to_payload(),
        "checkpoint": admission.checkpoint.to_payload() if admission.checkpoint else None,
        "lease_owner": admission.lease_owner, "lease_token": admission.lease_token,
        "lease_expires_at": admission.lease_expires_at, "heartbeat_at": admission.heartbeat_at,
        "attempt_count": admission.attempt_count,
    }


def _install_clock(module: Any, state: dict[str, Any]) -> None:
    import datetime as dt  # noqa: PLC0415

    class _FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: D102
            if tz is None:
                return state["now"].astimezone().replace(tzinfo=None)
            return state["now"].astimezone(tz)

    module.datetime = _FixedDatetime


class _Tokens:
    """按序生成 ``uuid4()``：第 n 次为 ``n`` 的 32 位十六进制；可插入指定值。"""

    def __init__(self) -> None:
        self.count = 0
        self.queue: list[str] = []

    def __call__(self) -> Any:
        import uuid  # noqa: PLC0415

        if self.queue:
            return uuid.UUID(hex=self.queue.pop(0))
        self.count += 1
        return uuid.UUID(int=self.count)


def _prepare_schema(db_url: str) -> None:
    import psycopg  # noqa: PLC0415

    baseline = (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8")
    with psycopg.connect(db_url.replace("postgresql+psycopg://", "postgresql://"), autocommit=True) as conn:
        conn.execute(baseline)


def child_admission(payload: dict[str, Any]) -> dict[str, Any]:
    import datetime as dt  # noqa: PLC0415

    sys.path.insert(0, payload["python_repo"])
    from sqlalchemy import create_engine, text  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app.application.transfer.workflow import TransferPlanCheckpoint, TransferPlanningInput  # noqa: PLC0415
    from app.db.adapters.transfer import admission as admission_module  # noqa: PLC0415

    _prepare_schema(payload["db_url"])
    engine = create_engine(payload["db_url"], poolclass=None)
    try:
        factory = sessionmaker(bind=engine)
        t0 = dt.datetime.fromisoformat(T0)
        state: dict[str, Any] = {"now": t0}
        _install_clock(admission_module, state)
        tokens = _Tokens()
        admission_module.uuid4 = tokens
        repo = admission_module.TransactionalTransferAdmissionRepository(factory)
        tasks: dict[str, str] = {}
        leases: dict[str, Any] = {}
        results: list[Any] = []

        def fill(sql: str) -> str:
            for name, task_id in tasks.items():
                sql = sql.replace("{task:" + name + "}", task_id)
            return sql.replace("{{}}", "{}")

        for op in ADMISSION_OPS:
            if "at" in op:
                state["now"] = t0 + dt.timedelta(seconds=op["at"])
            kind = op["op"]
            task_id = op["task_id"] if "task_id" in op else tasks.get(op.get("task", ""))
            lease = leases.get(op.get("ref", ""))
            if lease is not None:
                task_id = lease.task_id
            token = op.get("token") or (lease.lease_token if lease is not None else None)
            result: Any = None
            try:
                if kind == "admit":
                    if "task_id_from" in op:
                        tokens.queue.append(tasks[op["task_id_from"]])
                    admission = repo.admit(
                        storage=op["storage"], src_path=op["src_path"],
                        planning_input=TransferPlanningInput.from_payload(op["input"]),
                        replace_inactive=op.get("replace_inactive", False),
                        legacy_storages=tuple(op.get("legacy_storages", ())),
                    )
                    if op.get("as"):
                        tasks[op["as"]] = admission.task_id
                    result = _admission_dict(admission)
                elif kind == "get_task_id":
                    result = repo.get_task_id_by_identity(storage=op["storage"], src_path=op["src_path"])
                elif kind == "claim_task":
                    admission = repo.claim_task(task_id=task_id, owner_id=op["owner"],
                                                lease_seconds=op["lease_seconds"])
                    if op.get("as") and admission is not None:
                        leases[op["as"]] = admission
                    result = _admission_dict(admission)
                elif kind == "claim_recoverable":
                    claimed = repo.claim_recoverable(owner_id=op["owner"], limit=op["limit"],
                                                     lease_seconds=op["lease_seconds"])
                    for index, admission in enumerate(claimed):
                        leases[f"{op.get('as', '')}.{index}"] = admission
                    result = [_admission_dict(admission) for admission in claimed]
                elif kind == "heartbeat":
                    result = _admission_dict(repo.heartbeat(task_id=task_id, lease_token=token,
                                                            lease_seconds=op["lease_seconds"]))
                elif kind == "release_claim":
                    result = repo.release_claim(task_id=task_id, lease_token=token, error=op.get("error"))
                elif kind == "record_enqueue_failure":
                    repo.record_enqueue_failure(task_id=task_id, error=op["error"])
                    result = None
                elif kind == "checkpoint_plan":
                    checkpoint = TransferPlanCheckpoint.from_payload(op["checkpoint"])
                    fingerprint = TransferPlanningInput.from_payload(op["fingerprint_of"]).fingerprint
                    result = _admission_dict(repo.checkpoint_plan(task_id=task_id, lease_token=token,
                                                                  input_fingerprint=fingerprint,
                                                                  checkpoint=checkpoint))
                elif kind == "record_planning_failure":
                    repo.record_planning_failure(task_id=task_id, lease_token=token, error=op["error"])
                    result = None
                elif kind == "abandon_unstarted":
                    result = repo.abandon_unstarted(task_id=task_id, lease_token=token)
                elif kind == "sql":
                    with engine.begin() as conn:
                        result = conn.execute(text(fill(op["sql"]))).rowcount
                elif kind == "snapshot":
                    result = _rows(engine)
                else:
                    raise SystemExit(f"未知操作 {kind}")
            except Exception as err:  # noqa: BLE001
                result = _error(err)
            results.append(result)
        return {"results": results, "rows": _rows(engine), "tokens_used": tokens.count}
    finally:
        engine.dispose()


RECOVERY_PENDING_COLUMNS = (
    f"{PENDING_COLUMNS}, execution_version, execution_payload::text AS execution_payload, execution_fingerprint, "
    "manual_identity_authorization::text AS manual_identity_authorization, settlement_revision, "
    "terminal_history_id, manual_review_revision"
)
STEP_COLUMNS = (
    "id, task_id, operation_id, checkpoint_fingerprint, ordinal, phase, kind, state, attempt_token, attempt_count, "
    "intent_version, intent_payload::text AS intent_payload, result_version, result_payload::text AS result_payload, "
    "last_error, prepared_at, started_at, completed_at, updated_at"
)


def _recovery_rows(engine: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.connect() as conn:
        pending = conn.execute(text(f"SELECT {RECOVERY_PENDING_COLUMNS} FROM transferpending ORDER BY id"))
        steps = conn.execute(text(f"SELECT {STEP_COLUMNS} FROM transferexecutionstep ORDER BY id"))
        return {"pending": [dict(row._mapping) for row in pending], "steps": [dict(row._mapping) for row in steps]}


def child_recovery(payload: dict[str, Any]) -> dict[str, Any]:
    import dataclasses  # noqa: PLC0415
    import datetime as dt  # noqa: PLC0415

    sys.path.insert(0, payload["python_repo"])
    from sqlalchemy import create_engine, text  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app.application.transfer.execution import TransferExecutionCommand  # noqa: PLC0415
    from app.application.transfer.recovery import ai_takeover_rejection  # noqa: PLC0415
    from app.application.transfer.workflow import TransferPlanningInput  # noqa: PLC0415
    from app.db.adapters.transfer import admission as admission_module  # noqa: PLC0415
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415

    _prepare_schema(payload["db_url"])
    engine = create_engine(payload["db_url"], poolclass=None)
    try:
        factory = sessionmaker(bind=engine)
        t0 = dt.datetime.fromisoformat(T0)
        state: dict[str, Any] = {"now": t0}
        _install_clock(admission_module, state)
        tokens = _Tokens()
        admission_module.uuid4 = tokens
        admissions = admission_module.TransactionalTransferAdmissionRepository(factory)
        repo = TransactionalTransferExecutionRepository(
            factory,
            local_clock=lambda: state["now"].astimezone().replace(tzinfo=None),
            lease_clock=lambda: state["now"].astimezone(dt.timezone.utc),
        )
        command = TransferExecutionCommand(repo)
        tasks: dict[str, str] = {}
        leases: dict[str, Any] = {}
        results: list[Any] = []

        def fill(sql: str) -> str:
            for name, task_id in tasks.items():
                sql = sql.replace("{task:" + name + "}", task_id)
            return sql.replace("{{}}", "{}")

        for op in RECOVERY_OPS:
            if "at" in op:
                state["now"] = t0 + dt.timedelta(seconds=op["at"])
            kind = op["op"]
            task_id = op["task_id"] if "task_id" in op else tasks.get(op.get("task", ""))
            lease = leases.get(op.get("ref", ""))
            if lease is not None:
                task_id = lease.task_id
            token = op.get("token") or (lease.lease_token if lease is not None else None)
            result: Any = None
            try:
                if kind == "admit":
                    admission = admissions.admit(
                        storage=op["storage"], src_path=op["src_path"],
                        planning_input=TransferPlanningInput.from_payload(op["input"]),
                    )
                    tasks[op["as"]] = admission.task_id
                    result = _admission_dict(admission)
                elif kind == "claim_task":
                    admission = admissions.claim_task(task_id=task_id, owner_id=op["owner"],
                                                      lease_seconds=op["lease_seconds"])
                    if admission is not None:
                        leases[op["as"]] = admission
                    result = _admission_dict(admission)
                elif kind == "get_snapshot":
                    snapshot = repo.get_snapshot(task_id=task_id)
                    result = None if snapshot is None else json.loads(json.dumps(
                        dataclasses.asdict(snapshot), default=lambda value: value.value))
                elif kind == "ai_takeover":
                    result = ai_takeover_rejection(history_id=op["history_id"], task_id=task_id, repository=repo)
                elif kind == "grant":
                    target = f"  {task_id}\t" if op.get("pad") else task_id
                    result = command.grant_manual_identity_authorization(
                        history_id=op["history_id"], task_id=target,
                        settlement_revision=op["settlement_revision"])
                elif kind == "isolate":
                    result = repo.isolate_unhandled_failure(task_id=task_id, lease_token=token, error=op["error"])
                elif kind == "sql":
                    with engine.begin() as conn:
                        result = conn.execute(text(fill(op["sql"]))).rowcount
                elif kind == "snapshot":
                    result = _recovery_rows(engine)
                else:
                    raise SystemExit(f"未知操作 {kind}")
            except Exception as err:  # noqa: BLE001
                result = _error(err)
            results.append(result)
        return {"results": results, "rows": _recovery_rows(engine), "tokens_used": tokens.count}
    finally:
        engine.dispose()


# ---------------------------------------------------------------------------
# 子进程：规划
# ---------------------------------------------------------------------------
def _local_fileitem(path: Path) -> Any:
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415

    return LocalStorage().get_item(path)


def _source_oper(fileitem: Any) -> Any:
    """本地源存储直接用 ``LocalStorage``（Python 经系统配置选择存储模块，结果相同）；其他存储不提供。"""
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415

    return LocalStorage() if fileitem.storage == "local" else None


def _chain_skeleton() -> Any:
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415

    return object.__new__(TransferChain)


def _task(case: dict[str, Any], root: str, fileitem: Any) -> Any:
    from app.application.transfer.workflow import TransferTask  # noqa: PLC0415
    from app.schemas.system import TransferDirectoryConf  # noqa: PLC0415
    from app.schemas.tmdb import TmdbEpisode  # noqa: PLC0415

    spec = _denormalize(case.get("task") or {}, root)
    kwargs: dict[str, Any] = {"fileitem": fileitem, "meta": _meta(case.get("meta")),
                              "mediainfo": _media(case.get("media"))}
    if spec.get("target_directory") is not None:
        kwargs["target_directory"] = TransferDirectoryConf(**spec["target_directory"])
    if spec.get("target_path"):
        kwargs["target_path"] = Path(spec["target_path"])
    for key in ("target_storage", "transfer_type", "scrape", "library_type_folder", "library_category_folder",
                "manual", "username", "downloader", "download_hash", "preview"):
        if key in spec:
            kwargs[key] = spec[key]
    if case.get("episodes") is not None:
        kwargs["episodes_info"] = [TmdbEpisode(**episode) for episode in case["episodes"]]
    return TransferTask(**kwargs)


def child_planning(payload: dict[str, Any]) -> dict[str, Any]:
    _bootstrap(payload["python_repo"])
    from dataclasses import replace  # noqa: PLC0415

    from app.application.classification.reference import effective_classification_snapshot  # noqa: PLC0415
    from app.application.transfer.execution import TransferPlanningRejectedError  # noqa: PLC0415
    from app.chain.transfer.checkpoint import build_planning_rejection_checkpoint  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    root = tempfile.mkdtemp(prefix="mptp-")
    try:
        _build_tree(Path(root), PLAN_TREE)
        chain = _chain_skeleton()
        cases = []
        for case in PLAN_CASES:
            source_path = Path(root) / case["path"]
            if case.get("missing"):
                fileitem = FileItem(storage="local", type="file", path=source_path.as_posix(),
                                    name=source_path.name, basename=source_path.stem,
                                    extension=source_path.suffix[1:])
            else:
                fileitem = _local_fileitem(source_path)
            task = _task(case, root, fileitem)
            meta = task.meta
            out: dict[str, Any] = {**case, "meta_snapshot": _meta_snapshot(meta),
                                   "fileitem": _normalize(fileitem.model_dump(mode="json"), root)}
            planning_input = chain._TransferChain__build_planning_input(task)
            normalized_input = _normalize(planning_input.to_payload(), root)
            out["planning_input"] = normalized_input
            out["planning_input_fingerprint"] = _canonical_sha(normalized_input)
            classification = effective_classification_snapshot(task.mediainfo)
            try:
                if case.get("rejection"):
                    checkpoint = build_planning_rejection_checkpoint(
                        task, error=case["rejection"], planning_input=planning_input,
                        classification_snapshot=classification)
                else:
                    try:
                        checkpoint = FileManagerModule().plan_transfer(
                            fileitem=task.fileitem, meta=task.meta, mediainfo=task.mediainfo,
                            target_directory=task.target_directory, target_storage=task.target_storage,
                            target_path=task.target_path, transfer_type=task.transfer_type,
                            episodes_info=task.episodes_info, scrape=task.scrape,
                            library_type_folder=task.library_type_folder,
                            library_category_folder=task.library_category_folder,
                            source_oper=_source_oper(fileitem), preview=bool(task.preview),
                            planning_input=planning_input)
                        checkpoint = replace(checkpoint, classification_snapshot=classification)
                    except TransferPlanningRejectedError as rejected:
                        out["rejected"] = str(rejected)
                        checkpoint = build_planning_rejection_checkpoint(
                            task, error=str(rejected), planning_input=planning_input,
                            classification_snapshot=classification)
            except Exception as err:  # noqa: BLE001
                out["result"] = _normalize(_error(err), root)
            else:
                normalized = _normalize(checkpoint.to_payload(), root)
                out["result"] = {"checkpoint": normalized, "fingerprint": _canonical_sha(normalized)}
            cases.append(out)
        defaults = {key: getattr(settings, key) for key in ("MOVIE_RENAME_FORMAT", "TV_RENAME_FORMAT", "DEFAULT_SUB")}
        return {"cases": cases, "tree": PLAN_TREE, "tree_mtime": TREE_MTIME, "defaults": defaults,
                "media_extensions": list(settings.RMT_MEDIAEXT), "subtitle_extensions": list(settings.RMT_SUBEXT),
                "audio_extensions": list(settings.RMT_AUDIOEXT)}
    finally:
        shutil.rmtree(root)


# ---------------------------------------------------------------------------
# 子进程：启动回放
# ---------------------------------------------------------------------------
def _task_dict(task: Any, root: str) -> dict[str, Any]:
    out = {
        "fileitem": task.fileitem.model_dump(mode="json"),
        "meta": task.meta.to_dict() if task.meta else None,
        "meta_kind": type(task.meta).__name__ if task.meta else None,
        "mediainfo": task.mediainfo.to_dict() if task.mediainfo else None,
        "mtype": task.mtype.value if task.mtype else None,
        "media_source": task.media_source.value if task.media_source else None,
        "media_id": task.media_id,
        "target_directory": task.target_directory.model_dump(mode="json") if task.target_directory else None,
        "target_storage": task.target_storage,
        "target_path": task.target_path.as_posix() if task.target_path else None,
        "transfer_type": task.transfer_type, "scrape": task.scrape,
        "library_type_folder": task.library_type_folder, "library_category_folder": task.library_category_folder,
        "episodes_info": [episode.model_dump(mode="json") for episode in task.episodes_info or []],
        "username": task.username, "downloader": task.downloader, "download_hash": task.download_hash,
        "manual": task.manual, "background": task.background, "preview": task.preview,
        "admission_task_id": task.admission_task_id, "lease_owner": task.lease_owner,
        "lease_token": task.lease_token,
        "planning_input": task.planning_input.to_payload() if task.planning_input else None,
        "plan_checkpoint": task.plan_checkpoint.to_payload() if task.plan_checkpoint else None,
        "planning_context_restored": task.planning_context_restored,
    }
    return _normalize(out, root)


def child_replay(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    import datetime as dt  # noqa: PLC0415
    import threading  # noqa: PLC0415
    import time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    _bootstrap(payload["python_repo"])
    from sqlalchemy import create_engine, text  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

    from app.application.transfer.workflow import TransferPlanCheckpoint, TransferPlanningInput  # noqa: PLC0415
    from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
    from app.db.adapters.transfer import admission as admission_module  # noqa: PLC0415
    from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415

    _prepare_schema(payload["db_url"])
    root = tempfile.mkdtemp(prefix="mptr-")
    engine = create_engine(payload["db_url"], poolclass=None)
    try:
        _build_tree(Path(root), REPLAY_TREE)
        factory = sessionmaker(bind=engine)
        t0 = dt.datetime.fromisoformat(T0)
        state: dict[str, Any] = {"now": t0}
        _install_clock(admission_module, state)
        tokens = _Tokens()
        admission_module.uuid4 = tokens
        repo = admission_module.TransactionalTransferAdmissionRepository(factory)
        planning = child_planning_inputs(root)
        setup = []
        for index, row in enumerate(REPLAY_ROWS):
            state["now"] = t0 + dt.timedelta(seconds=index)
            storage = row.get("storage", "local")
            src_path = (Path(root) / row["path"]).as_posix() + ("/" if row.get("dir") else "")
            source = {"storage": storage, "path": src_path, "type": "dir" if row.get("dir") else "file",
                      "name": Path(src_path).name, "basename": Path(src_path).stem,
                      "extension": None if row.get("dir") else Path(src_path).suffix[1:], "size": 1,
                      "modify_time": 1.0}
            extra = _denormalize(dict(row["input"]), root)
            for key in ("meta", "mediainfo"):
                if extra.get(key) == "tv":
                    extra[key] = planning[key]
            input_payload = {"schema_version": 1, "source_fileitem": source, "meta": planning["meta_movie"],
                             "mediainfo": planning["media_movie"], **extra}
            planning_input = TransferPlanningInput.from_payload(input_payload)
            admission = repo.admit(storage=storage, src_path=src_path, planning_input=planning_input)
            entry: dict[str, Any] = {"name": row["name"], "task_id": admission.task_id, "storage": storage,
                                     "src_path": _normalize(src_path, root),
                                     "planning_input": _normalize(planning_input.to_payload(), root),
                                     "checkpoint": None}
            if row.get("checkpoint"):
                claimed = repo.claim_task(task_id=admission.task_id, owner_id="planner", lease_seconds=60)
                if row["checkpoint"] == "host":
                    checkpoint_payload = _adm_host(planning_input.to_payload())
                else:
                    checkpoint_payload = _adm_provider(planning_input.to_payload())
                entry["checkpoint"] = _normalize(checkpoint_payload, root)
                repo.checkpoint_plan(task_id=admission.task_id, lease_token=claimed.lease_token,
                                     input_fingerprint=planning_input.fingerprint,
                                     checkpoint=TransferPlanCheckpoint.from_payload(checkpoint_payload))
                repo.release_claim(task_id=admission.task_id, lease_token=claimed.lease_token)
            with engine.begin() as conn:
                if row.get("step"):
                    conn.execute(text(
                        "INSERT INTO transferexecutionstep (task_id, operation_id, checkpoint_fingerprint, ordinal, "
                        "phase, kind, state, attempt_count, intent_version, intent_payload, prepared_at, updated_at) "
                        "VALUES (:task, 'op-1', 'fp', 0, 'planning', 'reject', 'prepared', 0, 1, '{}', "
                        "'2026-08-27 10:00:00.000000', '2026-08-27 18:00:00')"), {"task": admission.task_id})
                if row.get("corrupt"):
                    conn.execute(text("UPDATE transferpending SET input_fingerprint = 'bad' WHERE task_id = :task"),
                                 {"task": admission.task_id})
                if row.get("leased"):
                    conn.execute(text(
                        "UPDATE transferpending SET lease_owner = 'other', lease_token = 'other-token', "
                        "lease_expires_at = '2026-08-27 11:00:00.000000' WHERE task_id = :task"),
                        {"task": admission.task_id})
            setup.append(entry)

        state["now"] = t0 + dt.timedelta(seconds=100)
        chain = object.__new__(TransferChain)
        chain._transfer_admissions = repo
        chain._transfer_executions = TransactionalTransferExecutionRepository(factory)
        chain.runtime_config = SimpleNamespace(transfer_threads=len(REPLAY_ROWS) - 1)
        chain._worker_owner_id = "replay-owner"
        chain._owned_leases = {}
        chain._queued_lease_tokens = set()
        chain._resident_tasks = {}
        chain._worker_state_lock = threading.RLock()
        chain._worker_lifecycle_lock = threading.RLock()
        chain._closing = False
        chain._recovery_wakeup_event = threading.Event()
        chain._replay_stop_event = threading.Event()
        chain._lease_heartbeat_stop_event = threading.Event()
        chain._lease_heartbeat_thread = None
        chain._TransferChain__ensure_lease_heartbeat_owner = lambda: None
        chain._TransferChain__ensure_recovery_scheduler = lambda **_kw: None
        by_task = {entry["task_id"]: REPLAY_ROWS[index] for index, entry in enumerate(setup)}
        events: list[dict[str, Any]] = []

        def put_to_queue(task: Any) -> bool:
            row = by_task[task.admission_task_id]
            accepted = row.get("queue", True)
            events.append({"kind": "queue", "task": _task_dict(task, root), "accepted": accepted})
            return accepted

        def execute_transfer(**kwargs: Any) -> None:
            admission = kwargs["recovery_admission"]
            row = by_task[admission.task_id]
            recorded = {}
            for key, value in kwargs.items():
                if key == "recovery_admission":
                    recorded[key] = admission.task_id
                elif hasattr(value, "model_dump"):
                    recorded[key] = value.model_dump(mode="json")
                elif hasattr(value, "value"):
                    recorded[key] = value.value
                elif isinstance(value, Path):
                    recorded[key] = value.as_posix()
                else:
                    recorded[key] = value
            events.append({"kind": "legacy", "kwargs": _normalize(recorded, root)})
            if row.get("legacy_enqueue", True):
                chain._queued_lease_tokens.add((admission.task_id, admission.lease_token))

        chain.put_to_queue = put_to_queue
        chain._execute_transfer = execute_transfer
        monotonic = time.monotonic
        chain._TransferChain__replay_pending()
        owned = sorted(chain._owned_leases)
        del monotonic
        return {"setup": setup, "events": events, "owned_leases": owned, "rows": _normalized_rows(engine, root),
                "tree": REPLAY_TREE, "tokens_used": tokens.count}
    finally:
        engine.dispose()
        shutil.rmtree(root)


def child_planning_inputs(root: str) -> dict[str, Any]:
    """回放场景使用的元数据与媒体快照（与 ``TransferChain`` 冻结规划输入相同的投影）。"""
    from pydantic_core import to_jsonable_python  # noqa: PLC0415

    tv_meta = _meta({"title": "Accepted.S01E02.mkv"})
    movie_meta = _meta({"title": "Planned.mkv"})
    return {
        "meta": to_jsonable_python(tv_meta, serialize_unknown=True),
        "mediainfo": to_jsonable_python(_media(TV), serialize_unknown=True),
        "meta_movie": to_jsonable_python(movie_meta, serialize_unknown=True),
        "media_movie": to_jsonable_python(_media(MOVIE), serialize_unknown=True),
        "meta_snapshots": {"tv": _meta_snapshot(tv_meta), "movie": _meta_snapshot(movie_meta)},
    }


CHILDREN = {
    "models": child_models,
    "admission": child_admission,
    "recovery": child_recovery,
    "planning": child_planning,
    "replay": child_replay,
}


def _run_child(mode: str, python_repo: str, payload: dict[str, Any]) -> Any:
    tmp = tempfile.mkdtemp(prefix="mptc-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo, **payload}), env=env, cwd=tmp, capture_output=True,
            text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-8000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    import psycopg  # noqa: PLC0415
    from sqlalchemy.engine import make_url  # noqa: PLC0415

    name = f"{prefix}_export_{secrets.token_hex(4)}"
    with psycopg.connect(pg_url, autocommit=True) as admin:
        admin.execute(f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        url = make_url(pg_url).set(drivername="postgresql+psycopg", database=name)
        return func(url.render_as_string(hide_password=False))
    finally:
        with psycopg.connect(pg_url, autocommit=True) as admin:
            admin.execute(f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


# ---------------------------------------------------------------------------
# 元数据与入口
# ---------------------------------------------------------------------------
def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta_block(python_repo: str, packages: tuple[str, ...], extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {"sha": _git(python_repo, "rev-parse", "HEAD"),
                "dirty": bool(_git(python_repo, "status", "--porcelain"))},
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in packages},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url", help="可建库的 PostgreSQL 管理连接，只用来建删一次性库")
    parser.add_argument("--pg-prefix", default="mp_transfer")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, default=str))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)

    models = _run_child("models", python_repo, {})
    admission = _with_database(args.pg_url, args.pg_prefix,
                               lambda url: _run_child("admission", python_repo, {"db_url": url}))
    recovery = _with_database(args.pg_url, args.pg_prefix,
                              lambda url: _run_child("recovery", python_repo, {"db_url": url}))
    planning = _run_child("planning", python_repo, {})
    replay = _with_database(args.pg_url, args.pg_prefix,
                            lambda url: _run_child("replay", python_repo, {"db_url": url}))

    _write(output / "models.json", {"meta": _meta_block(python_repo, ("pydantic",), {
        "count": len(models["cases"]), "effective": len(models["effective"])}), **models})
    _write(output / "admission.json", {"meta": _meta_block(python_repo, ("SQLAlchemy", "psycopg"), {
        "t0": T0, "timezone": TIMEZONE, "count": len(ADMISSION_OPS)}), "ops": ADMISSION_OPS, **admission})
    _write(output / "recovery.json", {"meta": _meta_block(python_repo, ("SQLAlchemy", "psycopg"), {
        "t0": T0, "timezone": TIMEZONE, "count": len(RECOVERY_OPS)}), "ops": RECOVERY_OPS, **recovery})
    _write(output / "planning.json", {"meta": _meta_block(python_repo, ("Jinja2",), {
        "count": len(planning["cases"]), "hostname": HOSTNAME}), **planning})
    _write(output / "replay.json", {"meta": _meta_block(python_repo, ("SQLAlchemy", "psycopg"), {
        "t0": T0, "timezone": TIMEZONE, "count": len(REPLAY_ROWS)}), "rows_spec": REPLAY_ROWS, **replay})
    print(f"模型 {len(models['cases'])} 例，准入操作 {len(ADMISSION_OPS)} 步，恢复操作 {len(RECOVERY_OPS)} 步，规划 {len(planning['cases'])} 例，"
          f"回放 {len(REPLAY_ROWS)} 条，已输出到 {output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
