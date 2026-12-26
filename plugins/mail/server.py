"""Pluggable IMAP/SMTP email client MCP server on stdio + read-only Web UI lens.

Serves:
  - mail_accounts (list configured accounts & optional connectivity check; zero secrets)
  - mail_list     (list mailbox folders or message summaries without marking read)
  - mail_read     (read-only message by UID; attachment metadata only, no file writes)
  - mail_save_attachments (persist selected/all attachments under managed /home/.mail/attachments)
  - mail_send     (send UTF-8 email over TLS SMTP with /home-confined attachments)
  - mail_manage   (mark read/unread, flag/unflag, move, delete, create folder)
  - page          (read-only semantic document lens for Shenko Web UI)
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import client

DATA = Path(os.environ.get("SHENKO_PLUGIN_DATA", ""))
# A child is shown 16 KiB of a tool result; stay safely under that bound.
ANSWER_BYTES = 14000
# Recent activity for the read-only Web UI lens (never stores bodies, OTPs, or secrets).
RECENT: deque[tuple[float, str, str, str]] = deque(maxlen=20)
_RECENT_LOCK = threading.Lock()


def _size(value: Any) -> int:
    return len(json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False).encode("utf-8"))


def _truncate_str(value: str, limit: int) -> tuple[str, bool]:
    if len(value) <= limit:
        return value, False
    suffix = "…[truncated]"
    keep = max(0, limit - len(suffix))
    return value[:keep] + suffix, True


def _bound_message_metadata(
    record: dict[str, Any],
    *,
    header_cap: int = 512,
    small_cap: int = 256,
) -> bool:
    """Cap oversized header/attachment metadata fields in place. Returns True if anything changed."""
    changed = False
    for key in ("subject", "from", "to", "cc", "reply_to", "references"):
        val = record.get(key)
        if isinstance(val, str) and len(val) > header_cap:
            record[key], did = _truncate_str(val, header_cap)
            changed = changed or did
    for key in ("message_id", "in_reply_to", "date", "folder", "note"):
        if key in ("message_id", "note") and record.get("outcome") == "unknown":
            continue
        val = record.get(key)
        if isinstance(val, str) and len(val) > small_cap:
            record[key], did = _truncate_str(val, small_cap)
            changed = changed or did
    if isinstance(record.get("attachment_names"), list):
        names = []
        for item in record["attachment_names"][:10]:
            s = str(item)
            if len(s) > 128:
                s, _ = _truncate_str(s, 128)
                changed = True
            names.append(s)
        if len(record["attachment_names"]) > 10:
            changed = True
        record["attachment_names"] = names
    if isinstance(record.get("attachments"), list):
        bounded_atts = []
        for att in record["attachments"]:
            if isinstance(att, dict):
                copy_att = dict(att)
                for field in ("save_skipped", "content_type"):
                    v = copy_att.get(field)
                    if isinstance(v, str) and len(v) > small_cap:
                        copy_att[field], did = _truncate_str(v, small_cap)
                        changed = changed or did
                bounded_atts.append(copy_att)
            else:
                bounded_atts.append(att)
        record["attachments"] = bounded_atts
    return changed


def _bound_answer(answer: dict[str, Any]) -> dict[str, Any]:
    """Ensure tool responses strictly fit within ANSWER_BYTES without breaking JSON."""
    if _size(answer) <= ANSWER_BYTES:
        return answer
    bounded = dict(answer)

    # 已落盘的文件名和路径是标识。仅保留能完整放入响应的前缀，保存总数不变。
    if "saved_count" in answer and answer.get("attachments"):
        items = answer["attachments"]
        kept: list[dict[str, Any]] = []
        bounded.update(
            attachments=kept, attachments_omitted=len(items), truncated=True,
            attachments_total=len(items), attachments_truncated=True,
        )
        for item in items:
            kept.append(item)
            bounded["attachments_omitted"] -= 1
            if _size(bounded) > ANSWER_BYTES:
                kept.pop()
                bounded["attachments_omitted"] += 1
                break
        if _size(bounded) <= ANSWER_BYTES:
            return bounded

    # 1. Bound oversized metadata fields first so huge headers do not crush body/messages.
    if _bound_message_metadata(bounded):
        bounded["headers_truncated"] = True

    if isinstance(bounded.get("messages"), list):
        msgs = [dict(m) for m in bounded["messages"]]
        bounded["messages"] = msgs
        for msg in msgs:
            if _bound_message_metadata(msg, header_cap=256, small_cap=160):
                msg["headers_truncated"] = True
            if isinstance(msg.get("snippet"), str) and len(msg["snippet"]) > 120:
                msg["snippet"], _ = _truncate_str(msg["snippet"], 120)
        if _size(bounded) > ANSWER_BYTES:
            for msg in msgs:
                if isinstance(msg.get("snippet"), str) and len(msg["snippet"]) > 64:
                    msg["snippet"], _ = _truncate_str(msg["snippet"], 64)
        while _size(bounded) > ANSWER_BYTES and len(msgs) > 1:
            msgs.pop()
            bounded["returned"] = len(msgs)
            bounded["list_truncated"] = True
            if "next_before_uid" in bounded:
                bounded["search_incomplete"] = True
                bounded["next_before_uid"] = msgs[-1]["uid"]
        if _size(bounded) > ANSWER_BYTES and msgs:
            _bound_message_metadata(msgs[0], header_cap=96, small_cap=64)
            if isinstance(msgs[0].get("snippet"), str):
                msgs[0]["snippet"], _ = _truncate_str(msgs[0]["snippet"], 40)

    # 2. If a single-message response has many attachments, trim list before crushing body.
    if _size(bounded) > ANSWER_BYTES and isinstance(bounded.get("attachments"), list):
        orig_len = len(bounded["attachments"])
        atts = list(bounded["attachments"])
        while _size(bounded) > ANSWER_BYTES and len(atts) > 5:
            atts.pop()
            bounded["attachments"] = atts
            bounded["attachments_truncated"] = True
            bounded["attachments_total"] = orig_len

    # 3. Shrink body_text if still above budget.
    if _size(bounded) > ANSWER_BYTES and isinstance(bounded.get("body_text"), str):
        text = bounded["body_text"]
        while _size(bounded) > ANSWER_BYTES and len(text) > 0:
            next_len = int(len(text) * 0.75) if len(text) > 120 else max(0, len(text) - 40)
            text = text[:next_len]
            bounded["body_text"] = (text + "…[truncated]") if text else "[truncated]"
            bounded["body_truncated"] = True

    # 4. Final strict cap pass over headers/lists if any other field pushed size over budget.
    if _size(bounded) > ANSWER_BYTES:
        if _bound_message_metadata(bounded, header_cap=128, small_cap=96):
            bounded["headers_truncated"] = True
    for list_key in ("attachments", "folders", "accounts", "warnings"):
        if _size(bounded) > ANSWER_BYTES and isinstance(bounded.get(list_key), list):
            items = list(bounded[list_key])
            while _size(bounded) > ANSWER_BYTES and items:
                items.pop()
                bounded[list_key] = items
                bounded[f"{list_key}_truncated"] = True
    if _size(bounded) > ANSWER_BYTES:
        for key, val in list(bounded.items()):
            if key in ("message_id", "note") and bounded.get("outcome") == "unknown":
                continue
            if isinstance(val, str) and len(val) > 128 and _size(bounded) > ANSWER_BYTES:
                bounded[key], _ = _truncate_str(val, 128)
    return bounded


def _record(account: str, action: str, outcome: str) -> None:
    with _RECENT_LOCK:
        RECENT.appendleft((time.time(), account or "-", action, outcome[:120]))


def mail_accounts(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.list_accounts(DATA, arguments)
    _record(str(arguments.get("account") or "all"), "accounts", f"{len(result['accounts'])} configured")
    return _bound_answer(result)


def mail_list(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.list_mail(DATA, arguments)
    if "folders" in result:
        _record(result["account"], "list_folders", f"{len(result['folders'])} folders")
    else:
        _record(result["account"], f"list({result['folder']})", f"{result['returned']}/{result['total_matched']} msgs")
    return _bound_answer(result)


def mail_read(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.read_mail(DATA, arguments)
    _record(result["account"], f"read({result['folder']})", f"uid={result['uid']}")
    return _bound_answer(result)


def mail_save_attachments(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.save_attachments(DATA, arguments)
    _record(
        result["account"],
        f"save_attachments({result['folder']})",
        f"uid={result['uid']} saved={result['saved_count']}",
    )
    return _bound_answer(result)


def mail_send(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.send_mail(DATA, arguments)
    status = result.get("delivery_status", "accepted")
    _record(result["account"], "send", f"{status} to={len(result['to'])} msg_id={result['message_id']}")
    return _bound_answer(result)


def mail_manage(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.manage_mail(DATA, arguments)
    detail = f"uid={result['uid']}" if result.get("uid") else f"folder={result.get('target_folder')}"
    if result.get("outcome") == "unknown":
        detail = f"unknown {detail} destination={result.get('destination')}"
    _record(result["account"], f"manage({result['action']})", detail)
    return _bound_answer(result)


WORDS = {
    "zh": {
        "accounts": "已配置的邮箱账号",
        "recent": "近期操作（不含正文与凭据）",
        "alias": "别名",
        "address": "邮箱地址",
        "imap": "IMAP",
        "smtp": "SMTP",
        "auth": "认证方式",
        "default": "默认",
        "yes": "是",
        "no": "否",
        "time": "时间",
        "action": "操作",
        "detail": "摘要",
        "none": "本次启动后尚无邮件操作。",
        "missing": "尚未配置邮箱账号。",
        "invalid": "邮箱配置无法读取，请检查文件格式、目录权限和符号链接。",
        "guide": "可在私密 IM 或 WebUI 直聊中让我协助配置。请提供邮箱地址、IMAP 和 SMTP 的主机、端口、TLS 与认证方式。仅在私密渠道提供应用密码或令牌，我不会在回复中复述凭据。也可在自己的 MicroVM 内配置。",
        "setup_hint": "WASI 账号文件（目录 0700，文件 0600）",
        "legacy": "当前使用旧插件数据目录中的账号。新配置优先读取下列路径。",
        "warnings": "安全提示",
    },
    "en": {
        "accounts": "Configured Mail Accounts",
        "recent": "Recent Activity (No Bodies or Secrets)",
        "alias": "Alias",
        "address": "Address",
        "imap": "IMAP",
        "smtp": "SMTP",
        "auth": "Auth",
        "default": "Default",
        "yes": "Yes",
        "no": "No",
        "time": "Time",
        "action": "Action",
        "detail": "Summary",
        "none": "No mail operations since the plugin started.",
        "missing": "No mail account is configured yet.",
        "invalid": "Cannot load mail configuration. Check the format, permissions and symlinks.",
        "guide": "I can help you set up mail in a private IM or WebUI conversation. Provide the address and IMAP/SMTP hosts, ports, TLS and authentication settings. Only share app passwords or tokens privately. I will not repeat them in replies. Setup in your own MicroVM is also an option.",
        "setup_hint": "WASI account file (directory 0700, file 0600)",
        "legacy": "Using the legacy plugin data directory. A new file at the path below takes precedence.",
        "warnings": "Security Notices",
    },
}


def page(arguments: dict[str, Any]) -> dict[str, Any]:
    """Read-only Web UI lens showing configured accounts (zero secrets) and setup path."""
    word = WORDS["en" if str(arguments.get("locale", "")).startswith("en") else "zh"]
    config_path = client.CONFIG_PATH

    def node(name: str, kind: str, children: list[dict[str, Any]] | tuple[dict[str, Any], ...] = (), **props: Any) -> dict[str, Any]:
        return {"node_id": name, "kind": kind, "props": props, "children": list(children)}

    account_children: list[dict[str, Any]] = []
    try:
        store = client.load_account_store(DATA)
    except client.MailError:
        store = None
    if store and store.storage_scope == "legacy_plugin_data":
        account_children.append(node("mail-legacy", "text", text=word["legacy"]))
    if store and store.accounts:
        rows = []
        for alias in sorted(store.accounts):
            acc = store.accounts[alias]
            rows.append([
                acc.alias,
                acc.address,
                f"{acc.imap.host}:{acc.imap.port} ({acc.imap.tls})",
                f"{acc.smtp.host}:{acc.smtp.port} ({acc.smtp.tls})",
                acc.imap_auth.auth_type,
                word["yes"] if acc.alias == store.default_account else word["no"],
            ])
        account_children.append(
            node(
                "mail-accounts-table",
                "table",
                columns=[word["alias"], word["address"], word["imap"], word["smtp"], word["auth"], word["default"]],
                rows=rows,
            )
        )
        if store.warnings:
            account_children.append(
                node("mail-warnings", "text", text=f"{word['warnings']}: " + "; ".join(store.warnings))
            )
    else:
        example = json.dumps(
            {
                "default_account": "personal",
                "accounts": {
                    "personal": {
                        "address": "agent@example.test",
                        "display_name": "Agent",
                        "imap": {"host": "imap.example.test", "port": 993, "tls": "ssl"},
                        "smtp": {"host": "smtp.example.test", "port": 465, "tls": "ssl"},
                        "auth": {
                            "type": "password",
                            "username": "agent@example.test",
                            "password": "CHANGE_ME_APP_PASSWORD",
                        },
                    }
                },
            },
            indent=2,
            ensure_ascii=False,
        )
        account_children.append(
            node(
                "mail-setup-help",
                "text",
                [node("mail-setup-example", "code", language="json", code=example)],
                text=f"{word['missing' if store else 'invalid']} {word['guide']}",
            )
        )

    account_children.append(node("mail-config-path", "text", text=f"{word['setup_hint']} {config_path}"))

    with _RECENT_LOCK:
        recent_snapshot = list(RECENT)
    recent_rows = []
    for started, acc_alias, action, detail in recent_snapshot:
        at = time.localtime(started)
        today = at[:3] == time.localtime()[:3]
        recent_rows.append([
            time.strftime("%H:%M" if today else "%m-%d %H:%M", at),
            acc_alias,
            action,
            detail,
        ])
    recent_node = (
        node(
            "mail-recent-table",
            "table",
            columns=[word["time"], word["alias"], word["action"], word["detail"]],
            rows=recent_rows,
        )
        if recent_rows
        else node("mail-recent-none", "text", text=word["none"])
    )
    return {
        "nodes": [
            node("mail-accounts", "section", account_children, title=word["accounts"]),
            node("mail-recent", "section", [recent_node], title=word["recent"]),
        ]
    }


TOOLS = {
    "mail_accounts": mail_accounts,
    "mail_list": mail_list,
    "mail_read": mail_read,
    "mail_save_attachments": mail_save_attachments,
    "mail_send": mail_send,
    "mail_manage": mail_manage,
    "page": page,
}


def _call(name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    try:
        answer, failed = TOOLS[name](arguments), False
    except Exception as error:
        message = f"{error}" or type(error).__name__
        # Best-effort extra redaction if accounts.json exists.
        try:
            secrets = client.load_account_store(DATA).secrets
            message = client.redact_secrets(message, secrets)
        except Exception:
            pass
        answer, failed = {"error": message[:900]}, True
    result: dict[str, Any] = {
        "content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}],
        "isError": failed,
    }
    if name == "page" or answer.get("outcome") == "unknown":
        result["structuredContent"] = answer
    return result


def serve(package: Path) -> None:
    manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    tools.append({"name": "page", "description": "Read-only mail status page for the owner.", "inputSchema": {"type": "object"}})
    writing = threading.Lock()

    def answer(request: dict[str, Any], **reply: Any) -> None:
        line = json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}, ensure_ascii=False)
        with writing:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    def call(request: dict[str, Any]) -> None:
        params = request.get("params", {})
        answer(request, result=_call(params.get("name"), params.get("arguments") or {}))

    workers: list[threading.Thread] = []
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        request = json.loads(line)
        if "id" not in request or "method" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            answer(
                request,
                result={
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": info,
                },
            )
        elif method == "ping":
            answer(request, result={})
        elif method == "tools/list":
            answer(request, result={"tools": tools})
        elif method == "tools/call" and request.get("params", {}).get("name") in TOOLS:
            workers = [t for t in workers if t.is_alive()]
            worker = threading.Thread(target=call, args=(request,), daemon=True)
            worker.start()
            workers.append(worker)
        else:
            answer(request, error={"code": -32601, "message": f"{method} is not served"})
    for worker in workers:
        worker.join(timeout=5.0)


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    serve(Path(__file__).resolve().parent)
