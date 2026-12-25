"""Pluggable IMAP/SMTP email client MCP server on stdio + read-only Web UI lens.

Serves:
  - mail_accounts (list configured accounts & optional connectivity check; zero secrets)
  - mail_list     (list mailbox folders or message summaries without marking read)
  - mail_read     (read message by UID with optional sanitized /home attachment save)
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


def _bound_answer(answer: dict[str, Any]) -> dict[str, Any]:
    """Ensure tool responses fit within ANSWER_BYTES without truncating JSON mid-object."""
    if _size(answer) <= ANSWER_BYTES:
        return answer
    bounded = dict(answer)
    if isinstance(bounded.get("body_text"), str):
        text = bounded["body_text"]
        while _size(bounded) > ANSWER_BYTES and len(text) > 200:
            text = text[: int(len(text) * 0.75)]
            bounded["body_text"] = text + "…[truncated]"
            bounded["body_truncated"] = True
        return bounded
    if isinstance(bounded.get("messages"), list):
        msgs = [dict(m) for m in bounded["messages"]]
        bounded["messages"] = msgs
        # First shrink snippets; if still too large, trim trailing messages.
        for msg in msgs:
            if isinstance(msg.get("snippet"), str) and len(msg["snippet"]) > 80:
                msg["snippet"] = msg["snippet"][:79] + "…"
        while _size(bounded) > ANSWER_BYTES and len(msgs) > 1:
            msgs.pop()
            bounded["returned"] = len(msgs)
            bounded["list_truncated"] = True
        return bounded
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


def mail_send(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.send_mail(DATA, arguments)
    _record(result["account"], "send", f"to={len(result['to'])} msg_id={result['message_id']}")
    return _bound_answer(result)


def mail_manage(arguments: dict[str, Any]) -> dict[str, Any]:
    result = client.manage_mail(DATA, arguments)
    detail = f"uid={result['uid']}" if result.get("uid") else f"folder={result.get('target_folder')}"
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
        "missing": "尚未配置邮箱账号。请由本机所有者创建以下文件并设置 chmod 600（凭据隔离在受管 /home 与记忆目录之外）：",
        "setup_hint": "账号凭据文件路径（建议 chmod 600）：",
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
        "missing": "No mail account is configured yet. Create this file on the host with chmod 600 (kept outside /home and memory):",
        "setup_hint": "Account credentials file (chmod 600 recommended):",
        "warnings": "Security Notices",
    },
}


def page(arguments: dict[str, Any]) -> dict[str, Any]:
    """Read-only Web UI lens showing configured accounts (zero secrets) and setup path."""
    word = WORDS["en" if str(arguments.get("locale", "")).startswith("en") else "zh"]
    config_path = DATA / "accounts.json"

    def node(name: str, kind: str, children: list[dict[str, Any]] | tuple[dict[str, Any], ...] = (), **props: Any) -> dict[str, Any]:
        return {"node_id": name, "kind": kind, "props": props, "children": list(children)}

    account_children: list[dict[str, Any]] = []
    try:
        store = client.load_account_store(DATA)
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
        account_children.append(
            node("mail-config-path", "text", text=f"{word['setup_hint']} {config_path}")
        )
        if store.warnings:
            account_children.append(
                node("mail-warnings", "text", text=f"{word['warnings']}: " + "; ".join(store.warnings))
            )
    except client.MailError:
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
                [node("mail-setup-example", "code", language=str(config_path), code=example)],
                text=word["missing"],
            )
        )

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
    return {**result, "structuredContent": answer} if name == "page" else result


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
