"""Offline loopback mock IMAP/SMTP protocol & security tests for plugins/mail.

Run: python3 -m unittest plugins/tests/test_mail.py
"""

from __future__ import annotations

import base64
import email
import email.header
import email.message
import json
import os
import re
import smtplib
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

PLUGIN_DIR = Path(__file__).resolve().parents[1] / "mail"
sys.path.insert(0, str(PLUGIN_DIR))
import client
import server


# ---------------------------------------------------------------------------
# Pure-Python Loopback Mock IMAP4 Server
# ---------------------------------------------------------------------------

class MockImapState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.users: dict[str, str] = {"bot@example.test": "s3cr3t-imap-pass"}
        self.oauth_tokens: dict[str, str] = {"oauth@example.test": "tok-xoauth2-secret-999"}
        self.folders: dict[str, dict[str, dict[str, object]]] = {
            "INBOX": {},
            "Trash": {},
            "Archive": {},
            client.imap_utf7_encode("重要&通知"): {},
        }
        self.folder_flags: dict[str, list[str]] = {
            "INBOX": [],
            "Trash": [r"\Trash"],
            "Archive": [r"\Archive"],
            client.imap_utf7_encode("重要&通知"): [],
        }
        self.folder_uidvalidity: dict[str, int] = {
            "INBOX": 1001,
            "Trash": 1002,
            "Archive": 1003,
            client.imap_utf7_encode("重要&通知"): 1004,
        }
        self.reject_utf8_search = True
        self.echo_secret_on_auth_fail = False
        self.advertise_move = True
        self.advertise_uidplus = True
        self.global_expunge_calls = 0
        self.literal_list = False
        self.drop_move_ack = False


class _MockImapHandler(socketserver.StreamRequestHandler):
    def _send(self, line: str) -> None:
        self.wfile.write((line + "\r\n").encode("utf-8"))
        self.wfile.flush()

    def _unquote(self, token: str) -> str:
        token = token.strip()
        if token.startswith('"') and token.endswith('"') and len(token) >= 2:
            return token[1:-1].replace('\\"', '"').replace("\\\\", "\\")
        return token

    def handle(self) -> None:
        state: MockImapState = self.server.state  # type: ignore[attr-defined]
        authed = False
        selected: str | None = None
        self._send("* OK Mock IMAP4rev1 ready")

        while True:
            raw_line = self.rfile.readline()
            if not raw_line:
                return
            line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
            if not line:
                continue
            parts = line.split(" ", 2)
            tag = parts[0]
            cmd = parts[1].upper() if len(parts) > 1 else ""
            rest = parts[2] if len(parts) > 2 else ""

            if cmd == "CAPABILITY":
                caps = ["IMAP4rev1", "AUTH=PLAIN", "AUTH=XOAUTH2"]
                if authed and state.advertise_move:
                    caps.append("MOVE")
                if authed and state.advertise_uidplus:
                    caps.append("UIDPLUS")
                self._send("* CAPABILITY " + " ".join(caps))
                self._send(f"{tag} OK CAPABILITY completed")
            elif cmd == "NOOP":
                self._send(f"{tag} OK NOOP completed")
            elif cmd == "LOGOUT":
                self._send("* BYE Logging out")
                self._send(f"{tag} OK LOGOUT completed")
                return
            elif cmd == "LOGIN":
                m = re.match(r'^("[^"]*"|\S+)\s+("[^"]*"|\S+)$', rest.strip())
                if not m:
                    self._send(f"{tag} BAD invalid LOGIN syntax")
                    continue
                user = self._unquote(m.group(1))
                pwd = self._unquote(m.group(2))
                if state.users.get(user) == pwd:
                    authed = True
                    self._send(f"{tag} OK LOGIN completed")
                else:
                    extra = f" rejected password={pwd}" if state.echo_secret_on_auth_fail else ""
                    self._send(f"{tag} NO AUTHENTICATIONFAILED{extra}")
            elif cmd == "AUTHENTICATE":
                mech = rest.strip().upper()
                if mech != "XOAUTH2":
                    self._send(f"{tag} NO unsupported mechanism")
                    continue
                self._send("+ ")
                b64_line = self.rfile.readline().decode("ascii", errors="replace").strip()
                try:
                    decoded = base64.b64decode(b64_line).decode("utf-8", errors="replace")
                except Exception:
                    decoded = ""
                m = re.match(r"^user=([^\x01]+)\x01auth=Bearer ([^\x01]+)\x01\x01$", decoded)
                if m and state.oauth_tokens.get(m.group(1)) == m.group(2):
                    authed = True
                    self._send(f"{tag} OK AUTHENTICATE completed")
                else:
                    extra = f" bad_blob={b64_line} raw={decoded}" if state.echo_secret_on_auth_fail else ""
                    self._send(f"{tag} NO XOAUTH2 failed{extra}")
            elif not authed:
                self._send(f"{tag} NO authenticate first")
            elif cmd == "LIST":
                with state.lock:
                    for name in state.folders:
                        flags = " ".join(state.folder_flags.get(name, []))
                        if state.literal_list:
                            encoded_name = name.encode("utf-8")
                            self.wfile.write(
                                f'* LIST ({flags}) "/" {{{len(encoded_name)}}}\r\n'.encode("utf-8")
                                + encoded_name
                                + b"\r\n"
                            )
                            self.wfile.flush()
                        else:
                            self._send(f'* LIST ({flags}) "/" "{name}"')
                self._send(f"{tag} OK LIST completed")
            elif cmd == "CREATE":
                folder = self._unquote(rest)
                with state.lock:
                    state.folders.setdefault(folder, {})
                    state.folder_flags.setdefault(folder, [])
                self._send(f"{tag} OK CREATE completed")
            elif cmd in ("SELECT", "EXAMINE"):
                folder = self._unquote(rest)
                with state.lock:
                    if folder not in state.folders:
                        self._send(f"{tag} NO mailbox does not exist")
                        continue
                    selected = folder
                    count = len(state.folders[folder])
                    uidvalidity = state.folder_uidvalidity.setdefault(
                        folder, 2000 + len(state.folder_uidvalidity)
                    )
                self._send(f"* {count} EXISTS")
                self._send(f"* OK [UIDVALIDITY {uidvalidity}] UIDs valid")
                self._send(f"{tag} OK [READ-WRITE] {cmd} completed")
            elif cmd == "EXPUNGE":
                if selected:
                    with state.lock:
                        state.global_expunge_calls += 1
                        box = state.folders[selected]
                        for uid in list(box):
                            if r"\Deleted" in box[uid]["flags"]:  # type: ignore[operator]
                                del box[uid]
                self._send(f"{tag} OK EXPUNGE completed")
            elif cmd == "UID":
                self._handle_uid(tag, rest, state, selected)
            else:
                self._send(f"{tag} BAD unsupported command {cmd}")

    def _handle_uid(self, tag: str, rest: str, state: MockImapState, selected: str | None) -> None:
        if not selected:
            self._send(f"{tag} NO no folder selected")
            return
        subparts = rest.split(" ", 1)
        subcmd = subparts[0].upper()
        args = subparts[1] if len(subparts) > 1 else ""

        with state.lock:
            box = state.folders[selected]
            if subcmd == "SEARCH":
                if "CHARSET UTF-8" in args.upper() and state.reject_utf8_search:
                    self._send(f"{tag} NO [BADCHARSET] UTF-8 search not supported")
                    return
                unseen_only = "UNSEEN" in args.upper()
                term_match = re.findall(r'"([^"]+)"', args)
                needle = term_match[0].lower() if term_match else None
                matched: list[str] = []
                for uid, rec in sorted(box.items(), key=lambda kv: int(kv[0])):
                    flags: set[str] = rec["flags"]  # type: ignore[assignment]
                    if unseen_only and r"\Seen" in flags:
                        continue
                    if needle:
                        raw_text = rec["raw"].decode("utf-8", errors="ignore").lower()  # type: ignore[union-attr]
                        if needle not in raw_text:
                            continue
                    matched.append(uid)
                self._send(f"* SEARCH {' '.join(matched)}".rstrip())
                self._send(f"{tag} OK SEARCH completed")
            elif subcmd == "FETCH":
                m = re.match(r"^(\S+)\s+(.+)$", args)
                if not m:
                    self._send(f"{tag} BAD FETCH syntax")
                    return
                uid_spec, what = m.group(1), m.group(2)
                for uid in uid_spec.split(","):
                    rec = box.get(uid)
                    if not rec:
                        continue
                    flags_str = " ".join(sorted(rec["flags"]))  # type: ignore[arg-type]
                    raw_bytes: bytes = rec["raw"]  # type: ignore[assignment]
                    if "BODYSTRUCTURE" in what.upper():
                        self._send(
                            f"* {uid} FETCH (UID {uid} FLAGS ({flags_str}) RFC822.SIZE {len(raw_bytes)} "
                            f'BODYSTRUCTURE ("TEXT" "PLAIN" NIL NIL NIL "7BIT" {len(raw_bytes)} 1))'
                        )
                    elif "BODY.PEEK[]" in what.upper():
                        header = f"* {uid} FETCH (UID {uid} FLAGS ({flags_str}) BODY[] {{{len(raw_bytes)}}}\r\n"
                        self.wfile.write(header.encode("utf-8") + raw_bytes + b")\r\n")
                        self.wfile.flush()
                    elif "BODY.PEEK[HEADER]" in what.upper():
                        hdr, _, body = raw_bytes.partition(b"\r\n\r\n")
                        body_part = body[:4096]
                        out = (
                            f"* {uid} FETCH (UID {uid} FLAGS ({flags_str}) "
                            f"BODY[HEADER] {{{len(hdr)}}}\r\n".encode("utf-8")
                            + hdr
                            + f" BODY[TEXT]<0> {{{len(body_part)}}}\r\n".encode("utf-8")
                            + body_part
                            + b")\r\n"
                        )
                        self.wfile.write(out)
                        self.wfile.flush()
                self._send(f"{tag} OK FETCH completed")
            elif subcmd == "STORE":
                m = re.match(r"^([0-9]+)\s+([+-]?FLAGS(?:\.SILENT)?)\s+\(([^)]*)\)$", args.strip(), re.IGNORECASE)
                if not m:
                    self._send(f"{tag} BAD STORE syntax")
                    return
                uid, op, flag_str = m.group(1), m.group(2).upper(), m.group(3)
                rec = box.get(uid)
                if not rec:
                    self._send(f"{tag} NO missing uid")
                    return
                new_flags = {f for f in flag_str.split() if f}
                if op.startswith("+"):
                    rec["flags"].update(new_flags)  # type: ignore[union-attr]
                elif op.startswith("-"):
                    rec["flags"].difference_update(new_flags)  # type: ignore[union-attr]
                else:
                    rec["flags"] = set(new_flags)
                self._send(f"{tag} OK STORE completed")
            elif subcmd == "MOVE":
                m = re.match(r'^([0-9]+)\s+(.+)$', args.strip())
                if not m:
                    self._send(f"{tag} BAD MOVE syntax")
                    return
                uid, target = m.group(1), self._unquote(m.group(2))
                if target not in state.folders or uid not in box:
                    self._send(f"{tag} NO MOVE failed")
                    return
                state.folders[target][uid] = box.pop(uid)
                if state.drop_move_ack:
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                self._send(f"{tag} OK MOVE completed")
            elif subcmd == "COPY":
                m = re.match(r'^([0-9]+)\s+(.+)$', args.strip())
                if not m:
                    self._send(f"{tag} BAD COPY syntax")
                    return
                uid, target = m.group(1), self._unquote(m.group(2))
                if target not in state.folders or uid not in box:
                    self._send(f"{tag} NO COPY failed")
                    return
                state.folders[target][uid] = {
                    "flags": set(box[uid]["flags"]),  # type: ignore[arg-type]
                    "raw": box[uid]["raw"],
                }
                self._send(f"{tag} OK COPY completed")
            elif subcmd == "EXPUNGE":
                for uid in args.strip().split(","):
                    if uid in box and r"\Deleted" in box[uid]["flags"]:  # type: ignore[operator]
                        del box[uid]
                self._send(f"{tag} OK UID EXPUNGE completed")
            else:
                self._send(f"{tag} BAD unsupported UID subcommand {subcmd}")


# ---------------------------------------------------------------------------
# Pure-Python Loopback Mock SMTP Server
# ---------------------------------------------------------------------------

class MockSmtpState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.users: dict[str, str] = {"bot@example.test": "s3cr3t-smtp-pass"}
        self.oauth_tokens: dict[str, str] = {"oauth@example.test": "tok-xoauth2-secret-999"}
        self.sent: list[dict[str, object]] = []
        self.echo_secret_on_auth_fail = False
        self.require_ehlo_for_auth = False
        self.drop_after_data = False
        self.reject_rcpt = False
        self.advertise_8bitmime = True


class _MockSmtpHandler(socketserver.StreamRequestHandler):
    def _send(self, line: str) -> None:
        self.wfile.write((line + "\r\n").encode("utf-8"))
        self.wfile.flush()

    def handle(self) -> None:
        state: MockSmtpState = self.server.state  # type: ignore[attr-defined]
        authed = False
        ehlo_seen = False
        mail_from: str | None = None
        mail_options: list[str] = []
        rcpt_to: list[str] = []
        self._send("220 mock.example.test ESMTP ready")

        while True:
            raw = self.rfile.readline()
            if not raw:
                return
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            upper = line.upper()

            if upper.startswith("EHLO") or upper.startswith("HELO"):
                ehlo_seen = True
                self._send("250-mock.example.test")
                self._send("250-AUTH PLAIN LOGIN XOAUTH2")
                if state.advertise_8bitmime:
                    self._send("250-8BITMIME")
                self._send("250 SMTPUTF8")
            elif upper == "NOOP":
                self._send("250 OK")
            elif upper == "RSET":
                mail_from, rcpt_to = None, []
                self._send("250 OK")
            elif upper == "QUIT":
                self._send("221 Bye")
                return
            elif upper.startswith("AUTH PLAIN "):
                if state.require_ehlo_for_auth and not ehlo_seen:
                    self._send("503 Send EHLO first")
                    continue
                blob = line.split(" ", 2)[2].strip()
                try:
                    decoded = base64.b64decode(blob).decode("utf-8", errors="replace")
                    parts = decoded.split("\x00")
                    user, pwd = parts[-2], parts[-1]
                except Exception:
                    user, pwd = "", ""
                if state.users.get(user) == pwd:
                    authed = True
                    self._send("235 Authentication successful")
                else:
                    extra = f" bad_blob={blob} bad_pwd={pwd}" if state.echo_secret_on_auth_fail else ""
                    self._send(f"535 Authentication credentials invalid{extra}")
            elif upper.startswith("AUTH LOGIN"):
                if state.require_ehlo_for_auth and not ehlo_seen:
                    self._send("503 Send EHLO first")
                    continue
                parts = line.split(" ", 2)
                if len(parts) == 3 and parts[2].strip():
                    user_b64 = parts[2].strip()
                else:
                    self._send("334 VXNlcm5hbWU6")
                    user_b64 = self.rfile.readline().decode("ascii", errors="replace").strip()
                self._send("334 UGFzc3dvcmQ6")
                pwd_b64 = self.rfile.readline().decode("ascii", errors="replace").strip()
                try:
                    user = base64.b64decode(user_b64).decode("utf-8", errors="replace")
                    pwd = base64.b64decode(pwd_b64).decode("utf-8", errors="replace")
                except Exception:
                    user, pwd = "", ""
                if state.users.get(user) == pwd:
                    authed = True
                    self._send("235 Authentication successful")
                else:
                    extra = f" bad_pwd_b64={pwd_b64} bad_pwd={pwd}" if state.echo_secret_on_auth_fail else ""
                    self._send(f"535 Authentication credentials invalid{extra}")
            elif upper.startswith("AUTH XOAUTH2 "):
                if state.require_ehlo_for_auth and not ehlo_seen:
                    self._send("503 Send EHLO first")
                    continue
                blob = line.split(" ", 2)[2].strip()
                try:
                    decoded = base64.b64decode(blob).decode("utf-8", errors="replace")
                except Exception:
                    decoded = ""
                m = re.match(r"^user=([^\x01]+)\x01auth=Bearer ([^\x01]+)\x01\x01$", decoded)
                if m and state.oauth_tokens.get(m.group(1)) == m.group(2):
                    authed = True
                    self._send("235 Authentication successful")
                else:
                    extra = f" bad_blob={blob}" if state.echo_secret_on_auth_fail else ""
                    self._send(f"535 XOAUTH2 failed{extra}")
            elif not authed:
                self._send("530 Authentication required")
            elif upper.startswith("MAIL FROM:"):
                m = re.search(r"<([^>]*)>", line)
                mail_from = m.group(1) if m else line[10:].strip()
                mail_options = upper.partition(">")[2].split()
                rcpt_to = []
                self._send("250 OK")
            elif upper.startswith("RCPT TO:"):
                if state.reject_rcpt:
                    self._send("550 5.1.1 Recipient rejected")
                    continue
                m = re.search(r"<([^>]*)>", line)
                rcpt_to.append(m.group(1) if m else line[8:].strip())
                self._send("250 OK")
            elif upper == "DATA":
                self._send("354 End data with <CR><LF>.<CR><LF>")
                data_lines: list[bytes] = []
                while True:
                    chunk = self.rfile.readline()
                    if not chunk or chunk in (b".\r\n", b".\n"):
                        break
                    if chunk.startswith(b".."):
                        chunk = chunk[1:]
                    data_lines.append(chunk)
                with state.lock:
                    state.sent.append({
                        "mail_from": mail_from,
                        "mail_options": mail_options,
                        "rcpt_to": list(rcpt_to),
                        "raw": b"".join(data_lines),
                    })
                mail_from, rcpt_to = None, []
                if state.drop_after_data:
                    return
                self._send("250 Queued")
            else:
                self._send(f"500 Unknown command: {line}")


class _ThreadedServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


def _build_multipart_email(
    *,
    sender: str,
    to: str,
    subject: str,
    plain_body: str | None = None,
    html_body: str | None = None,
    attachments: list[tuple[str, str, bytes]] | None = None,
    message_id: str = "<msg-1@example.test>",
    charset: str = "utf-8",
) -> bytes:
    msg = email.message.EmailMessage()
    msg["From"] = sender
    msg["To"] = to
    msg["Subject"] = email.header.Header(subject, charset).encode()
    msg["Date"] = "Sat, 26 Dec 2026 06:00:00 +0000"
    msg["Message-ID"] = message_id
    if plain_body is not None:
        msg.set_content(plain_body, subtype="plain", charset=charset)
        if html_body is not None:
            msg.add_alternative(html_body, subtype="html", charset="utf-8")
    elif html_body is not None:
        msg.set_content(html_body, subtype="html", charset="utf-8")
    else:
        msg.set_content("", subtype="plain", charset="utf-8")
    for filename, mime, payload in attachments or []:
        maintype, subtype = mime.split("/", 1)
        msg.add_attachment(payload, maintype=maintype, subtype=subtype, filename=filename)
    return msg.as_bytes()


class MailPluginTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmpdir.cleanup)
        self.root = Path(self.tmpdir.name)
        self.home_dir = self.root / "home"
        self.home_dir.mkdir()
        self.data_dir = self.root / "plugins" / "mail" / "data"
        self.data_dir.mkdir(parents=True)

        self.imap_state = MockImapState()
        self.smtp_state = MockSmtpState()
        self.imap_server = _ThreadedServer(("127.0.0.1", 0), _MockImapHandler)
        self.imap_server.state = self.imap_state  # type: ignore[attr-defined]
        self.smtp_server = _ThreadedServer(("127.0.0.1", 0), _MockSmtpHandler)
        self.smtp_server.state = self.smtp_state  # type: ignore[attr-defined]
        threading.Thread(target=self.imap_server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        threading.Thread(target=self.smtp_server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.addCleanup(self.imap_server.server_close)
        self.addCleanup(self.imap_server.shutdown)
        self.addCleanup(self.smtp_server.server_close)
        self.addCleanup(self.smtp_server.shutdown)

        self.imap_port = self.imap_server.server_address[1]
        self.smtp_port = self.smtp_server.server_address[1]

        # Seed sample messages in INBOX.
        self.imap_state.folders["INBOX"]["101"] = {
            "flags": set(),  # Unread
            "raw": _build_multipart_email(
                sender="Alice <alice@example.test>",
                to="bot@example.test",
                subject="项目周报与附件测试",
                plain_body="你好！请查收本周的测试报告正文。",
                attachments=[
                    ("../../evil/escape.txt", "text/plain", b"safe content inside sanitized name"),
                    ("报告.txt", "text/plain", "中文附件内容".encode("utf-8")),
                ],
                message_id="<m101@example.test>",
            ),
        }
        self.imap_state.folders["INBOX"]["102"] = {
            "flags": {r"\Seen"},
            "raw": _build_multipart_email(
                sender="Updates <updates@example.test>",
                to="bot@example.test",
                subject="HTML Only Newsletter",
                html_body=(
                    "<html><head><title>Ignored</title><style>body{color:red}</style></head>"
                    "<body><h1>Welcome</h1><script>alert(1)</script>"
                    "<p>Read <a href='https://docs.example.test/guide'>the guide</a> now.</p></body></html>"
                ),
                message_id="<m102@example.test>",
            ),
        }
        self.imap_state.folders["INBOX"]["103"] = {
            "flags": set(),
            "raw": _build_multipart_email(
                sender="GBK Sender <gbk@example.test>",
                to="bot@example.test",
                subject="中文GBK主题测试",
                plain_body="这是一封GBK编码的邮件正文。",
                charset="gb18030",
                message_id="<m103@example.test>",
            ),
        }

        self.config_dir = self.home_dir / ".config" / "mail"
        self.config_dir.mkdir(mode=0o700, parents=True)
        token_path = self.config_dir / "tokens" / "oauth.tok"
        token_path.parent.mkdir(parents=True, exist_ok=True)
        token_path.write_text("tok-xoauth2-secret-999\n", encoding="utf-8")
        token_path.chmod(0o600)

        self.accounts_cfg = {
            "default_account": "primary",
            "accounts": {
                "primary": {
                    "address": "bot@example.test",
                    "display_name": "Agent Bot",
                    "imap": {
                        "host": "127.0.0.1",
                        "port": self.imap_port,
                        "tls": "plain",
                        "auth": {"type": "password", "username": "bot@example.test", "password": "s3cr3t-imap-pass"},
                    },
                    "smtp": {
                        "host": "127.0.0.1",
                        "port": self.smtp_port,
                        "tls": "plain",
                        "auth": {"type": "password", "username": "bot@example.test", "password": "s3cr3t-smtp-pass"},
                    },
                },
                "oauth_acc": {
                    "address": "oauth@example.test",
                    "display_name": "OAuth Bot",
                    "imap": {"host": "127.0.0.1", "port": self.imap_port, "tls": "plain"},
                    "smtp": {"host": "127.0.0.1", "port": self.smtp_port, "tls": "plain"},
                    "auth": {
                        "type": "xoauth2",
                        "username": "oauth@example.test",
                        "token_file": "tokens/oauth.tok",
                    },
                },
            },
        }
        self.accounts_path = self.config_dir / "accounts.json"
        self.accounts_path.write_text(json.dumps(self.accounts_cfg), encoding="utf-8")
        self.accounts_path.chmod(0o600)
        server.RECENT.clear()

    def test_accounts_credentials_isolation_and_redaction(self) -> None:
        with mock.patch.object(server, "DATA", self.data_dir):
            # 新文件缺失时才读旧目录，相对 token_file 随配置移动。
            legacy = self.data_dir / "accounts.json"
            self.accounts_path.rename(legacy)
            (self.config_dir / "tokens").rename(self.data_dir / "tokens")
            migrated = server.mail_accounts({})
            self.assertEqual(migrated["storage_scope"], "legacy_plugin_data")
            self.assertEqual(migrated["config_path"], "/home/.config/mail/accounts.json")
            self.assertEqual(migrated["default_account"], "primary")
            legacy.chmod(0o644)
            self.assertTrue(any("chmod 600" in w for w in server.mail_accounts({})["warnings"]))
            legacy.chmod(0o600)
            self.accounts_path.symlink_to(legacy)
            with self.assertRaisesRegex(client.MailError, "symlink"):
                server.mail_accounts({})
            self.accounts_path.unlink()
            legacy.rename(self.accounts_path)
            (self.data_dir / "tokens").rename(self.config_dir / "tokens")
            legacy.write_text("invalid legacy data", encoding="utf-8")
            res = server.mail_accounts({"check": True})
            self.assertEqual(res["storage_scope"], "wasm_home")
            self.assertEqual(res["config_path"], "/home/.config/mail/accounts.json")
            dumped = json.dumps(res, ensure_ascii=False)
            self.assertNotIn("s3cr3t-imap-pass", dumped)
            self.assertNotIn("s3cr3t-smtp-pass", dumped)
            self.assertNotIn("tok-xoauth2-secret-999", dumped)
            self.assertEqual(res["warnings"], [])
            by_alias = {a["account"]: a for a in res["accounts"]}
            self.assertTrue(by_alias["primary"]["default"])
            self.assertTrue(by_alias["primary"]["connectivity"]["imap"]["ok"])
            self.assertTrue(by_alias["primary"]["connectivity"]["smtp"]["ok"])
            self.assertTrue(by_alias["oauth_acc"]["connectivity"]["imap"]["ok"])
            self.assertTrue(by_alias["oauth_acc"]["connectivity"]["smtp"]["ok"])

            self.config_dir.chmod(0o755)
            with self.assertRaisesRegex(client.MailError, "chmod 700"):
                server.mail_accounts({})
            self.config_dir.chmod(0o700)
            self.accounts_path.chmod(0o644)
            with self.assertRaisesRegex(client.MailError, "chmod 600"):
                server.mail_accounts({})
            self.accounts_path.chmod(0o600)

        # 非回环地址拒绝明文连接，token_file 不得越过账号所在目录。
        bad_plain = json.loads(json.dumps(self.accounts_cfg))
        bad_plain["accounts"]["primary"]["imap"]["host"] = "imap.example.test"
        self.accounts_path.write_text(json.dumps(bad_plain), encoding="utf-8")
        with self.assertRaisesRegex(client.MailError, "127.0.0.1"):
            client.load_account_store(self.data_dir)

        bad_tok = json.loads(json.dumps(self.accounts_cfg))
        bad_tok["accounts"]["oauth_acc"]["auth"]["token_file"] = "../escape.tok"
        self.accounts_path.write_text(json.dumps(bad_tok), encoding="utf-8")
        with self.assertRaisesRegex(client.MailError, "account configuration directory"):
            client.load_account_store(self.data_dir)
        self.accounts_path.write_text(json.dumps(self.accounts_cfg), encoding="utf-8")
        self.accounts_path.chmod(0o600)

        # Auth error text echoing secrets must be redacted on every channel.
        self.imap_state.echo_secret_on_auth_fail = True
        self.smtp_state.echo_secret_on_auth_fail = True
        self.imap_state.users["bot@example.test"] = "different-pass"
        self.smtp_state.users["bot@example.test"] = "different-pass"
        self.imap_state.oauth_tokens["oauth@example.test"] = "different-tok"

        with mock.patch.object(server, "DATA", self.data_dir):
            for call_name, args in (
                ("mail_list", {"account": "primary"}),
                ("mail_list", {"account": "oauth_acc"}),
                ("mail_send", {"account": "primary", "to": "alice@example.test", "subject": "s", "body": "b"}),
            ):
                reply = server._call(call_name, args)
                self.assertTrue(reply["isError"])
                text = reply["content"][0]["text"]
                self.assertNotIn("s3cr3t-imap-pass", text)
                self.assertNotIn("s3cr3t-smtp-pass", text)
                self.assertNotIn("tok-xoauth2-secret-999", text)
                self.assertIn("[REDACTED]", text)

    def test_imap_list_literal_names_and_search_pagination(self) -> None:
        with mock.patch.object(server, "DATA", self.data_dir):
            # Literal LIST response tuples must not leak "{n} " into mailbox names.
            self.imap_state.literal_list = True
            try:
                folders = server.mail_list({"folders_only": True})
            finally:
                self.imap_state.literal_list = False
            names = [f["name"] for f in folders["folders"]]
            self.assertIn("INBOX", names)
            self.assertIn("重要&通知", names)
            self.assertTrue(all("{" not in name and "}" not in name for name in names))
            parsed_literal = client._parse_list_folders([(b'(\\HasNoChildren) "/" {5}', b"INBOX")])
            self.assertEqual(parsed_literal[0]["name"], "INBOX")
            self.assertEqual(parsed_literal[0]["delimiter"], "/")
            self.assertIn(r"\HasNoChildren", parsed_literal[0]["flags"])

            unread = server.mail_list({"unread_only": True})
            self.assertEqual([m["uid"] for m in unread["messages"]], ["103", "101"])
            by_uid = {m["uid"]: m for m in unread["messages"]}
            self.assertEqual(by_uid["101"]["subject"], "项目周报与附件测试")
            self.assertEqual(by_uid["103"]["subject"], "中文GBK主题测试")
            self.assertTrue(by_uid["101"]["has_attachments"])
            self.assertIn("escape.txt", by_uid["101"]["attachment_names"])
            self.assertIn("untrusted_content_notice", unread)

            # CJK query falls back cleanly when server rejects CHARSET UTF-8.
            cjk = server.mail_list({"query": "周报"})
            self.assertEqual([m["uid"] for m in cjk["messages"]], ["101"])
            # Listing via BODY.PEEK[] must NOT mark unread messages as \Seen.
            self.assertNotIn(r"\Seen", self.imap_state.folders["INBOX"]["101"]["flags"])

        # Local search fallback matches deep body and preserves SMTPUTF8 headers.
        deep_prefix = "这是一段用于测试超过两百字符摘要截断长度的前置正文内容。" * 15
        self.imap_state.folders["INBOX"]["202"] = {
            "flags": set(),
            "raw": (
                "From: 张三 <zhangsan@example.test>\r\n"
                "To: 李四 <bot@example.test>\r\n"
                "Subject: 中文原始标题\r\n"
                "Date: Sat, 26 Dec 2026 07:00:00 +0000\r\n"
                "Message-ID: <m202-utf8@example.test>\r\n"
                "Content-Type: text/plain; charset=utf-8\r\n"
                "\r\n"
                f"{deep_prefix}关键深层检索词：青松计划确认书\r\n"
            ).encode("utf-8"),
        }
        with mock.patch.object(server, "DATA", self.data_dir):
            found = server.mail_list({"query": "青松计划确认书"})
            self.assertEqual([m["uid"] for m in found["messages"]], ["202"])
            self.assertEqual(found["messages"][0]["subject"], "中文原始标题")
            self.assertEqual(found["messages"][0]["from"], "张三 <zhangsan@example.test>")
            self.assertNotIn("\ufffd", found["messages"][0]["subject"])
            self.assertNotIn("\ufffd", found["messages"][0]["from"])

            full = server.mail_read({"uid": "202"})
            self.assertEqual(full["subject"], "中文原始标题")
            self.assertEqual(full["from"], "张三 <zhangsan@example.test>")
            self.assertIn("青松计划确认书", full["body_text"])

        # Capped fallback scan reports incompleteness and continues via before_uid.
        for uid in range(1000, 1205):  # 205 newer non-matching messages
            self.imap_state.folders["INBOX"][str(uid)] = {
                "flags": set(),
                "raw": (
                    "From: Noise <noise@example.test>\r\n"
                    "To: bot@example.test\r\n"
                    f"Subject: Noise {uid}\r\n"
                    "Date: Sat, 26 Dec 2026 08:00:00 +0000\r\n"
                    f"Message-ID: <noise-{uid}@example.test>\r\n"
                    "Content-Type: text/plain; charset=utf-8\r\n"
                    "\r\n"
                    "unrelated noise body\r\n"
                ).encode("utf-8"),
            }
        self.imap_state.folders["INBOX"]["101"] = {
            "flags": set(),
            "raw": (
                "From: Old <old@example.test>\r\n"
                "To: bot@example.test\r\n"
                "Subject: Old matching mail\r\n"
                "Date: Sat, 26 Dec 2026 06:00:00 +0000\r\n"
                "Message-ID: <old-101@example.test>\r\n"
                "Content-Type: text/plain; charset=utf-8\r\n"
                "\r\n"
                "older unique needle: 旧档唯一暗号七号\r\n"
            ).encode("utf-8"),
        }
        with mock.patch.object(server, "DATA", self.data_dir):
            first = server.mail_list({"query": "旧档唯一暗号七号"})
            self.assertEqual(first["total_matched"], 0)
            self.assertEqual(first["messages"], [])
            self.assertTrue(first["search_incomplete"])
            self.assertEqual(first["scanned_count"], 200)
            self.assertEqual(first["total_candidates"], 209)
            self.assertEqual(first["next_before_uid"], "1005")

            second = server.mail_list({
                "query": "旧档唯一暗号七号",
                "before_uid": first["next_before_uid"],
            })
            self.assertEqual([m["uid"] for m in second["messages"]], ["101"])
            self.assertEqual(second["total_matched"], 1)
            self.assertFalse(second["search_incomplete"])
            self.assertEqual(second["scanned_count"], 9)
            self.assertEqual(second["total_candidates"], 9)
            self.assertIsNone(second["next_before_uid"])

        # When limit caps matches, next_before_uid points at the lowest returned UID
        # so omitted matches are never skipped.
        for uid in range(201, 206):
            self.imap_state.folders["Archive"][str(uid)] = {
                "flags": set(),
                "raw": (
                    "From: Match <match@example.test>\r\n"
                    "To: bot@example.test\r\n"
                    f"Subject: Match {uid}\r\n"
                    "Date: Sat, 26 Dec 2026 09:00:00 +0000\r\n"
                    f"Message-ID: <match-{uid}@example.test>\r\n"
                    "Content-Type: text/plain; charset=utf-8\r\n"
                    "\r\n"
                    "五封匹配邮件 unique needle\r\n"
                ).encode("utf-8"),
            }
        with mock.patch.object(server, "DATA", self.data_dir):
            capped = server.mail_list({
                "folder": "Archive",
                "query": "五封匹配邮件",
                "limit": 1,
                "scan_limit": 3,
            })
            self.assertEqual([m["uid"] for m in capped["messages"]], ["205"])
            self.assertEqual(capped["total_matched"], 3)
            self.assertTrue(capped["search_incomplete"])
            self.assertEqual(capped["scanned_count"], 3)
            self.assertEqual(capped["total_candidates"], 5)
            self.assertEqual(capped["next_before_uid"], "205")

            next_page = server.mail_list({
                "folder": "Archive",
                "query": "五封匹配邮件",
                "limit": 1,
                "scan_limit": 3,
                "before_uid": capped["next_before_uid"],
            })
            self.assertEqual([m["uid"] for m in next_page["messages"]], ["204"])
            self.assertEqual(next_page["next_before_uid"], "204")

    def test_read_only_mail_read_mime_html_rfc822_and_utf8_headers(self) -> None:
        outer = email.message.EmailMessage()
        outer["From"] = "Alice <alice@example.test>"
        outer["To"] = "bot@example.test"
        outer["Subject"] = "Forwarded Message Test"
        outer["Date"] = "Sat, 26 Dec 2026 07:10:00 +0000"
        outer["Message-ID"] = "<m203-outer@example.test>"
        outer.set_content("Outer message body only.")
        inner = email.message.EmailMessage()
        inner["From"] = "Inner <inner@example.test>"
        inner["To"] = "alice@example.test"
        inner["Subject"] = "Inner Confidential Subject"
        inner.set_content("INNER_EML_SECRET_BODY_DO_NOT_LEAK_INTO_OUTER")
        outer.add_attachment(inner, filename="forwarded.eml")
        self.imap_state.folders["INBOX"]["203"] = {"flags": set(), "raw": outer.as_bytes()}

        with mock.patch.object(server, "DATA", self.data_dir):
            # mail.read is strictly read-only: even a legacy save_attachments argument writes nothing.
            legacy = server.mail_read({"uid": "101", "save_attachments": True})
            self.assertEqual(legacy["subject"], "项目周报与附件测试")
            self.assertIn("测试报告正文", legacy["body_text"])
            self.assertIn("untrusted_content_notice", legacy)
            self.assertFalse((self.home_dir / ".mail").exists())
            self.assertTrue(all("saved_path" not in a for a in legacy["attachments"]))

            msg = server.mail_read({"uid": "101"})
            self.assertEqual([a["filename"] for a in msg["attachments"]], ["escape.txt", "报告.txt"])
            self.assertTrue(all("saved_path" not in a for a in msg["attachments"]))
            self.assertFalse((self.home_dir / ".mail").exists())
            # Reading must not mark message \Seen.
            self.assertNotIn(r"\Seen", self.imap_state.folders["INBOX"]["101"]["flags"])

            # HTML-only message extracts readable text and strips script/style.
            html_msg = server.mail_read({"uid": "102"})
            self.assertIn("Welcome", html_msg["body_text"])
            self.assertIn("the guide (https://docs.example.test/guide)", html_msg["body_text"])
            self.assertNotIn("alert(1)", html_msg["body_text"])
            self.assertNotIn("color:red", html_msg["body_text"])

            # Attached RFC 822 message stays isolated and is only metadata on read.
            eml_msg = server.mail_read({"uid": "203"})
            self.assertEqual(eml_msg["body_text"], "Outer message body only.")
            self.assertNotIn("INNER_EML_SECRET_BODY_DO_NOT_LEAK_INTO_OUTER", eml_msg["body_text"])
            self.assertEqual(len(eml_msg["attachments"]), 1)
            self.assertEqual(eml_msg["attachments"][0]["filename"], "forwarded.eml")
            self.assertEqual(eml_msg["attachments"][0]["content_type"], "message/rfc822")
            self.assertTrue(all("saved_path" not in a for a in eml_msg["attachments"]))
            self.assertFalse((self.home_dir / ".mail").exists())

    def test_save_attachments_scoping_selection_naming_and_utf8_bound(self) -> None:
        outer = email.message.EmailMessage()
        outer["From"] = "Alice <alice@example.test>"
        outer["To"] = "bot@example.test"
        outer["Subject"] = "Forwarded Message Test"
        outer["Date"] = "Sat, 26 Dec 2026 07:10:00 +0000"
        outer["Message-ID"] = "<m203-outer@example.test>"
        outer.set_content("Outer message body only.")
        inner = email.message.EmailMessage()
        inner["From"] = "Inner <inner@example.test>"
        inner["To"] = "alice@example.test"
        inner["Subject"] = "Inner Confidential Subject"
        inner.set_content("INNER_EML_SECRET_BODY_DO_NOT_LEAK_INTO_OUTER")
        outer.add_attachment(inner, filename="forwarded.eml")
        self.imap_state.folders["INBOX"]["203"] = {"flags": set(), "raw": outer.as_bytes()}

        self.imap_state.folders["INBOX"]["201"] = {
            "flags": set(),
            "raw": _build_multipart_email(
                sender="Alice <alice@example.test>",
                to="bot@example.test",
                subject="Inbox Doc",
                plain_body="Inbox version",
                attachments=[("report.txt", "text/plain", b"FROM_INBOX_201")],
                message_id="<m201-inbox@example.test>",
            ),
        }
        self.imap_state.folders["Archive"]["201"] = {
            "flags": set(),
            "raw": _build_multipart_email(
                sender="Alice <alice@example.test>",
                to="bot@example.test",
                subject="Archive Doc",
                plain_body="Archive version",
                attachments=[("report.txt", "text/plain", b"FROM_ARCHIVE_201")],
                message_id="<m201-archive@example.test>",
            ),
        }
        long_name = "中" * 90 + ".txt"
        self.assertEqual(len(long_name.encode("utf-8")), 274)
        self.imap_state.folders["INBOX"]["205"] = {
            "flags": set(),
            "raw": _build_multipart_email(
                sender="Alice <alice@example.test>",
                to="bot@example.test",
                subject="Long UTF-8 attachment name",
                plain_body="See attachment.",
                attachments=[(long_name, "text/plain", b"long-name-content")],
                message_id="<m205@example.test>",
            ),
        }
        self.imap_state.folders["INBOX"]["206"] = {
            "flags": set(),
            "raw": _build_multipart_email(
                sender="Alice <alice@example.test>",
                to="bot@example.test",
                subject="Duplicate attachment names",
                plain_body="Two same names.",
                attachments=[
                    ("same.txt", "text/plain", b"FIRST_ATTACH"),
                    ("same.txt", "text/plain", b"SECOND_ATTACH"),
                ],
                message_id="<m206@example.test>",
            ),
        }

        with mock.patch.object(server, "DATA", self.data_dir):
            saved = server.mail_save_attachments({"uid": "101"})
            self.assertTrue(saved["ok"])
            self.assertEqual(saved["saved_count"], 2)
            self.assertIn("untrusted_content_notice", saved)
            saved_paths = [a["saved_path"] for a in saved["attachments"]]
            expected_scope = client._mailbox_scope_segment("INBOX", "1001")
            self.assertEqual(
                saved_paths,
                [
                    f"/home/.mail/attachments/primary/{expected_scope}/101/escape.txt",
                    f"/home/.mail/attachments/primary/{expected_scope}/101/报告.txt",
                ],
            )
            # Confirm no traversal escaped outside /home/.mail/attachments/primary/<scope>/101/.
            self.assertFalse((self.home_dir / "evil").exists())
            self.assertTrue(
                (self.home_dir / f".mail/attachments/primary/{expected_scope}/101/escape.txt").is_file()
            )
            self.assertEqual(
                (self.home_dir / f".mail/attachments/primary/{expected_scope}/101/报告.txt").read_text(
                    encoding="utf-8"
                ),
                "中文附件内容",
            )
            # Selection by 1-based indices and by filenames.
            by_index = server.mail_save_attachments({"uid": "101", "indices": [2]})
            self.assertEqual(by_index["saved_count"], 1)
            self.assertEqual([a["filename"] for a in by_index["attachments"]], ["报告.txt"])
            by_name = server.mail_save_attachments({"uid": "101", "filenames": ["escape.txt"]})
            self.assertEqual(by_name["saved_count"], 1)
            self.assertEqual([a["filename"] for a in by_name["attachments"]], ["escape.txt"])

            # Attached RFC 822 message saves as a bounded file with inner content.
            eml_saved = server.mail_save_attachments({"uid": "203"})
            saved_eml = eml_saved["attachments"][0]["saved_path"]
            self.assertTrue(saved_eml.endswith("/203/forwarded.eml"))
            saved_bytes = (self.home_dir / saved_eml[len("/home/") :]).read_bytes()
            self.assertIn(b"INNER_EML_SECRET_BODY_DO_NOT_LEAK_INTO_OUTER", saved_bytes)

            # Folder + UIDVALIDITY scoping prevents collisions.
            inbox_saved = server.mail_save_attachments({"uid": "201", "folder": "INBOX"})
            archive_saved = server.mail_save_attachments({"uid": "201", "folder": "Archive"})
            inbox_path = inbox_saved["attachments"][0]["saved_path"]
            archive_path = archive_saved["attachments"][0]["saved_path"]
            self.assertNotEqual(inbox_path, archive_path)
            self.assertIn("v1001", inbox_path)
            self.assertIn("v1003", archive_path)
            self.assertEqual(
                (self.home_dir / inbox_path[len("/home/") :]).read_bytes(),
                b"FROM_INBOX_201",
            )
            self.assertEqual(
                (self.home_dir / archive_path[len("/home/") :]).read_bytes(),
                b"FROM_ARCHIVE_201",
            )

            # Filenames are bounded by UTF-8 encoded byte length with extension preserved.
            long_saved = server.mail_save_attachments({"uid": "205"})
            self.assertEqual(long_saved["saved_count"], 1)
            filename = long_saved["attachments"][0]["filename"]
            self.assertLessEqual(len(filename.encode("utf-8")), 180)
            self.assertTrue(filename.endswith(".txt"))
            self.assertEqual(filename.count("中"), len(filename) - len(".txt"))
            long_path = long_saved["attachments"][0]["saved_path"]
            self.assertEqual(
                (self.home_dir / long_path[len("/home/") :]).read_bytes(),
                b"long-name-content",
            )

            # Filtered saves allocate destinations using all attachments first, so
            # index 1 -> same.txt and index 2 -> same-2.txt without overwriting.
            first_dup = server.mail_save_attachments({"uid": "206", "indices": [1]})
            second_dup = server.mail_save_attachments({"uid": "206", "indices": [2]})
            first_path = first_dup["attachments"][0]["saved_path"]
            second_path = second_dup["attachments"][0]["saved_path"]
            self.assertTrue(first_path.endswith("/206/same.txt"))
            self.assertTrue(second_path.endswith("/206/same-2.txt"))
            self.assertNotEqual(first_path, second_path)
            self.assertEqual(
                (self.home_dir / first_path[len("/home/") :]).read_bytes(),
                b"FIRST_ATTACH",
            )
            self.assertEqual(
                (self.home_dir / second_path[len("/home/") :]).read_bytes(),
                b"SECOND_ATTACH",
            )

            # 超长响应只省略完整条目。每个返回的路径都必须能重新打开原文件。
            folder = "LongAttachmentMailboxForReceipts"
            files = [(f"{i:02}-" + "a" * 173 + ".txt", "text/plain", str(i).encode()) for i in range(36)]
            self.imap_state.folders[folder] = {"207": {
                "flags": set(),
                "raw": _build_multipart_email(
                    sender="alice@example.test", to="bot@example.test",
                    subject="many files", plain_body="files", attachments=files,
                ),
            }}
            receipt = server.mail_save_attachments({"folder": folder, "uid": "207"})
            self.assertLessEqual(server._size(receipt), server.ANSWER_BYTES)
            self.assertEqual(receipt["saved_count"], len(files))
            self.assertTrue(receipt["truncated"])
            self.assertGreater(receipt["attachments_omitted"], 0)
            self.assertEqual(receipt["attachments_omitted"], len(files) - len(receipt["attachments"]))
            self.assertGreater(len(receipt["attachments"][0]["saved_path"]), 256)
            for i, att in enumerate(receipt["attachments"]):
                self.assertEqual(att["filename"], files[i][0])
                path = self.home_dir / att["saved_path"].removeprefix("/home/")
                self.assertEqual(path.read_bytes(), files[i][2])

    def test_send_smtp_ehlo_attachments_security_and_unknown_outcome(self) -> None:
        attach_file = self.home_dir / "note.txt"
        attach_file.write_text("hello from managed home", encoding="utf-8")
        outside_file = self.root / "host_secret.txt"
        outside_file.write_text("DO_NOT_EXFILTRATE", encoding="utf-8")
        symlink_in_home = self.home_dir / "escape_link.txt"
        symlink_in_home.symlink_to(outside_file)

        with mock.patch.object(server, "DATA", self.data_dir):
            res = server.mail_send({
                "to": ["alice@example.test", "bob@example.test"],
                "cc": "carol@example.test",
                "bcc": "hidden@example.test",
                "subject": "回复：测试中文标题",
                "body": "这是UTF-8回复正文。",
                "in_reply_to": "<m101@example.test>",
                "attachments": ["/home/note.txt"],
            })
            self.assertTrue(res["sent"])
            self.assertEqual(res["bcc_count"], 1)
            self.assertEqual(len(self.smtp_state.sent), 1)
            tx = self.smtp_state.sent[0]
            self.assertEqual(tx["mail_from"], "bot@example.test")
            self.assertEqual(tx["mail_options"], ["BODY=8BITMIME"])
            self.assertIn("这是UTF-8回复正文。".encode(), tx["raw"])
            self.assertEqual(
                tx["rcpt_to"],
                ["alice@example.test", "bob@example.test", "carol@example.test", "hidden@example.test"],
            )
            parsed = email.message_from_bytes(tx["raw"])  # type: ignore[arg-type]
            self.assertIsNone(parsed.get("Bcc"))
            self.assertEqual(client.decode_mime_header(parsed.get("Subject")), "回复：测试中文标题")
            self.assertEqual(parsed.get("In-Reply-To"), "<m101@example.test>")
            self.assertEqual(parsed.get("References"), "<m101@example.test>")
            part_names = [p.get_filename() for p in parsed.walk() if p.get_filename()]
            self.assertEqual(part_names, ["note.txt"])

            # Security rejections: CRLF header injection, host path, .. traversal, symlink.
            for bad_args in (
                {"to": "alice@example.test\r\nBcc: evil@example.test", "subject": "Hi", "body": "x"},
                {"to": "alice@example.test", "subject": "Hi\nX-Injected: yes", "body": "x"},
                {"to": "alice@example.test", "subject": "Hi", "body": "x", "attachments": [str(outside_file)]},
                {"to": "alice@example.test", "subject": "Hi", "body": "x", "attachments": ["/home/../host_secret.txt"]},
                {"to": "alice@example.test", "subject": "Hi", "body": "x", "attachments": ["/home/escape_link.txt"]},
                {"to": "alice@example.test", "subject": "Hi", "body": "x", "attachments": [client.CONFIG_PATH]},
            ):
                reply = server._call("mail_send", bad_args)
                self.assertTrue(reply["isError"], f"expected error for {bad_args}")

            # Pre-DATA RCPT refusal is a definite failure: nothing was sent.
            self.smtp_state.reject_rcpt = True
            try:
                rejected = server._call("mail_send", {
                    "to": "alice@example.test",
                    "subject": "rejected recipient",
                    "body": "never sent",
                })
            finally:
                self.smtp_state.reject_rcpt = False
            self.assertTrue(rejected["isError"])
            self.assertNotIn("outcome", json.loads(rejected["content"][0]["text"]))
            self.assertEqual(len(self.smtp_state.sent), 1)

            # A connect/authentication transport failure is also a definite failure.
            connect_args = {"to": "alice@example.test", "subject": "connect failure", "body": "never sent"}
            with mock.patch.object(client, "_connect_smtp", side_effect=TimeoutError("connect timed out")):
                connect_failed = server._call("mail_send", connect_args)
            self.assertTrue(connect_failed["isError"])
            self.assertIn("connect timed out", connect_failed["content"][0]["text"])
            self.assertNotIn("outcome", json.loads(connect_failed["content"][0]["text"]))
            self.assertEqual(len(self.smtp_state.sent), 1)

            # Transport drop after DATA before final 250 ACK returns a structured
            # unknown outcome preserving the generated Message-ID for reconciliation.
            self.smtp_state.drop_after_data = True
            try:
                unknown_reply = server._call("mail_send", {
                    "to": ["alice@example.test"],
                    "subject": "uncertain delivery",
                    "body": ".\nbody reached DATA",
                })
            finally:
                self.smtp_state.drop_after_data = False
            self.assertFalse(unknown_reply["isError"])
            unknown = json.loads(unknown_reply["content"][0]["text"])
            self.assertEqual(unknown_reply["structuredContent"], unknown)
            self.assertEqual(unknown["outcome"], "unknown")
            self.assertEqual(unknown["delivery_status"], "unknown")
            self.assertEqual(unknown["account"], "primary")
            self.assertEqual(unknown["to"], ["alice@example.test"])
            self.assertEqual(unknown["subject"], "uncertain delivery")
            self.assertEqual(unknown["stage"], "post_data_ack")
            self.assertTrue(unknown["reason"])
            self.assertIn("message_id", unknown["note"])
            self.assertIn("Sent folder", unknown["note"])
            self.assertEqual(len(self.smtp_state.sent), 2)
            dropped_tx = email.message_from_bytes(self.smtp_state.sent[1]["raw"])  # type: ignore[arg-type]
            self.assertEqual(
                client.decode_mime_header(dropped_tx.get("Message-ID")),
                unknown["message_id"],
            )
            self.assertIn(b"\r\n.\r\nbody reached DATA\r\n", self.smtp_state.sent[1]["raw"])

            # 服务器未声明 8BITMIME 时，中文正文也必须能通过七位传输。
            self.smtp_state.advertise_8bitmime = False
            server.mail_send({
                "to": "alice@example.test", "subject": "中文标题", "body": "这是UTF-8回复正文。",
                "attachments": ["/home/note.txt"],
            })
            legacy_tx = self.smtp_state.sent[-1]
            self.assertEqual(legacy_tx["mail_options"], [])
            self.assertTrue(legacy_tx["raw"].isascii())
            text_part = email.message_from_bytes(legacy_tx["raw"]).get_payload(0)
            self.assertIn(text_part["Content-Transfer-Encoding"], ("base64", "quoted-printable"))
            self.assertEqual(text_part.get_payload(decode=True).decode().strip(), "这是UTF-8回复正文。")

            # Strict SMTP server requiring EHLO before XOAUTH2 over implicit TLS.
            self.smtp_state.require_ehlo_for_auth = True
            cfg = json.loads(json.dumps(self.accounts_cfg))
            cfg["accounts"]["oauth_acc"]["smtp"]["tls"] = "ssl"
            cfg["accounts"]["oauth_acc"]["address"] = "用户@example.test"
            cfg["accounts"]["oauth_acc"]["display_name"] = "邮件助手"
            self.accounts_path.write_text(json.dumps(cfg), encoding="utf-8")
            self.accounts_path.chmod(0o600)

            class _LoopbackImplicitTlsSmtp(smtplib.SMTP):
                def __init__(
                    self,
                    host: str,
                    port: int,
                    timeout: float | None = None,
                    context: object | None = None,
                ) -> None:
                    super().__init__(host, port, timeout=timeout)

            with mock.patch.object(client.smtplib, "SMTP_SSL", _LoopbackImplicitTlsSmtp):
                res_oauth = server.mail_send({
                    "account": "oauth_acc",
                    "to": "alice@example.test",
                    "subject": "implicit tls ehlo",
                    "body": "hello over xoauth2",
                })
            self.assertTrue(res_oauth["sent"])
            self.assertEqual(len(self.smtp_state.sent), 4)
            self.assertEqual(self.smtp_state.sent[-1]["mail_options"], ["SMTPUTF8"])
            self.assertEqual(self.smtp_state.sent[-1]["mail_from"], "用户@example.test")
            self.assertIn("From: 邮件助手 <用户@example.test>".encode(), self.smtp_state.sent[-1]["raw"])

    def test_manage_flags_move_delete_and_uidplus_safety(self) -> None:
        # Without MOVE/UIDPLUS, never fall back to mailbox-wide EXPUNGE.
        self.imap_state.advertise_move = False
        self.imap_state.advertise_uidplus = False
        # Pre-mark UID 102 as \Deleted in INBOX to prove unrelated messages survive.
        self.imap_state.folders["INBOX"]["102"]["flags"].add(r"\Deleted")  # type: ignore[union-attr]

        with mock.patch.object(server, "DATA", self.data_dir):
            moved = server.mail_manage({"action": "move", "uid": "101", "target_folder": "Archive"})
            self.assertTrue(moved["ok"])
            self.assertIn("101", self.imap_state.folders["Archive"])
            self.assertIn(r"\Deleted", self.imap_state.folders["INBOX"]["101"]["flags"])
            self.assertIn("102", self.imap_state.folders["INBOX"])
            self.assertEqual(self.imap_state.global_expunge_calls, 0)
            self.assertIn("UIDPLUS", moved["note"])

            deleted = server.mail_manage({"action": "delete", "uid": "103", "expunge": True})
            self.assertTrue(deleted["ok"])
            self.assertIn(r"\Deleted", self.imap_state.folders["INBOX"]["103"]["flags"])
            self.assertIn("102", self.imap_state.folders["INBOX"])
            self.assertEqual(self.imap_state.global_expunge_calls, 0)
            self.assertIn("UIDPLUS", deleted["note"])

        self.imap_state.advertise_move = True
        self.imap_state.advertise_uidplus = True
        with mock.patch.object(server, "DATA", self.data_dir):
            server.mail_manage({"action": "mark_read", "uid": "101"})
            self.assertIn(r"\Seen", self.imap_state.folders["INBOX"]["101"]["flags"])
            server.mail_manage({"action": "mark_unread", "uid": "101"})
            self.assertNotIn(r"\Seen", self.imap_state.folders["INBOX"]["101"]["flags"])
            server.mail_manage({"action": "flag", "uid": "101"})
            self.assertIn(r"\Flagged", self.imap_state.folders["INBOX"]["101"]["flags"])
            server.mail_manage({"action": "unflag", "uid": "101"})
            self.assertNotIn(r"\Flagged", self.imap_state.folders["INBOX"]["101"]["flags"])

            server.mail_manage({"action": "create_folder", "target_folder": "已归档"})
            self.assertIn(client.imap_utf7_encode("已归档"), self.imap_state.folders)

            server.mail_manage({"action": "move", "uid": "101", "target_folder": "Archive"})
            self.assertNotIn("101", self.imap_state.folders["INBOX"])
            self.assertIn("101", self.imap_state.folders["Archive"])

            # Soft delete moves to Trash; expunge=True removes permanently.
            del_soft = server.mail_manage({"action": "delete", "uid": "102"})
            self.assertEqual(del_soft["target_folder"], "Trash")
            self.assertIn("102", self.imap_state.folders["Trash"])
            self.assertNotIn("102", self.imap_state.folders["INBOX"])

            server.mail_manage({"action": "delete", "uid": "103", "expunge": True})
            self.assertNotIn("103", self.imap_state.folders["INBOX"])
            self.assertEqual(self.imap_state.global_expunge_calls, 0)

            # SELECT 被拒绝时没有发送变更命令。MOVE 成功后丢失确认则须对账。
            args = {"action": "move", "uid": "101", "folder": "Archive", "target_folder": "已归档"}
            failed = server._call("mail_manage", {**args, "folder": "Missing"})
            self.assertTrue(failed["isError"])
            self.imap_state.drop_move_ack = True
            reply = server._call("mail_manage", args)
            self.assertNotIn("101", self.imap_state.folders["Archive"])
            self.assertIn("101", self.imap_state.folders[client.imap_utf7_encode("已归档")])
            self.assertFalse(reply["isError"])
            pending = reply["structuredContent"]
            self.assertEqual(pending, json.loads(reply["content"][0]["text"]))
            self.assertEqual(pending["outcome"], "unknown")
            self.assertEqual(pending["status"], "unknown")
            self.assertEqual(pending["account"], "primary")
            self.assertEqual(pending["action"], "move")
            self.assertEqual(pending["folder"], "Archive")
            self.assertEqual(pending["destination"], "已归档")
            self.assertEqual(pending["uid"], "101")
            self.assertIn("MOVE", pending["reason"])
            self.assertIn("before retrying", pending["note"])

    def test_web_lens_mcp_stdio_cli_and_oversized_response_bounds(self) -> None:
        folded_subject = "\r\n ".join(["S" * 70 for _ in range(360)])  # ~25 KB folded Subject
        huge_raw = (
            f"From: Huge <huge@example.test>\r\n"
            f"To: bot@example.test\r\n"
            f"Subject: {folded_subject}\r\n"
            f"Date: Sat, 26 Dec 2026 07:15:00 +0000\r\n"
            f"Message-ID: <m204-huge@example.test>\r\n"
            f"Content-Type: text/plain; charset=utf-8\r\n"
            f"\r\n"
            f"Important normal body text must remain intact.\r\n"
        ).encode("utf-8")
        self.imap_state.folders["INBOX"]["204"] = {"flags": set(), "raw": huge_raw}

        manifest = json.loads((PLUGIN_DIR / "plugin.json").read_text(encoding="utf-8"))
        tools = {tool["kind"]: tool for tool in manifest["tools"]}
        self.assertEqual(tools["mail.read"]["effect"], "none")
        self.assertNotIn("save_attachments", tools["mail.read"]["input_schema"]["properties"])
        self.assertEqual(tools["mail.save_attachments"]["effect"], "external")
        self.assertEqual(tools["mail.save_attachments"]["command"]["name"], "mail-save-attachments")
        self.assertEqual(tools["mail.send"]["effect"], "external")
        self.assertIn("outcome", tools["mail.send"]["description"])

        with mock.patch.object(server, "DATA", self.data_dir):
            server.mail_read({"uid": "101"})
            zh_page = server._call("page", {"locale": "zh-CN"})
            self.assertFalse(zh_page["isError"])
            dumped = json.dumps(zh_page["structuredContent"], ensure_ascii=False)
            self.assertNotIn("s3cr3t-imap-pass", dumped)
            self.assertNotIn("s3cr3t-smtp-pass", dumped)
            self.assertNotIn("tok-xoauth2-secret-999", dumped)
            self.assertNotIn("测试报告正文", dumped)
            self.assertIn("bot@example.test", dumped)
            self.assertIn("/home/.config/mail/accounts.json", dumped)
            self.assertNotIn(str(self.root), dumped)

            en_page = server._call("page", {"locale": "en-US"})
            self.assertFalse(en_page["isError"])
            self.assertEqual(en_page["structuredContent"]["nodes"][0]["props"]["title"], "Configured Mail Accounts")

            # Unconfigured state shows setup help with example path.
            empty_dir = self.root / "empty" / "plugins" / "mail" / "data"
            empty_dir.mkdir(parents=True)
            empty_home = self.root / "empty" / "home"
            empty_home.mkdir()
            with mock.patch.object(server, "DATA", empty_dir):
                setup = server.mail_accounts({"check": True})
                self.assertEqual(setup["accounts"], [])
                self.assertEqual(setup["storage_scope"], "wasm_home")
                self.assertEqual(setup["config_path"], "/home/.config/mail/accounts.json")
                self.assertIn("WebUI", setup["setup_guide"])
                self.assertIn("0600", setup["setup_guide"])
                self.assertIn("MicroVM", setup["setup_guide"])
                self.assertFalse((empty_home / ".config").exists())
                missing_page = server._call("page", {"locale": "en-US"})
                self.assertFalse(missing_page["isError"])
                self.assertIn("/home/.config/mail/accounts.json", json.dumps(missing_page["structuredContent"]))
                self.assertIn("private", json.dumps(missing_page["structuredContent"]))

            # Oversized headers are bounded in both read and list answers.
            huge_msg = server.mail_read({"uid": "204"})
            self.assertLessEqual(server._size(huge_msg), server.ANSWER_BYTES)
            self.assertTrue(huge_msg.get("headers_truncated"))
            self.assertIn("Important normal body text must remain intact.", huge_msg["body_text"])
            listed = server.mail_list({"limit": 10})
            self.assertLessEqual(server._size(listed), server.ANSWER_BYTES)

        # End-to-end stdio JSON-RPC test running under `python3 -I server.py`.
        env = {"PATH": os.environ.get("PATH", ""), "HOME": str(self.root), "SHENKO_PLUGIN_DATA": str(self.data_dir)}
        proc = subprocess.Popen(
            ["/usr/bin/python3", "-I", str(PLUGIN_DIR / "server.py")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            cwd=str(PLUGIN_DIR),
            env=env,
            text=True,
        )
        try:
            requests = [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}},
                {"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}},
                {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "mail_accounts", "arguments": {}}},
            ]
            assert proc.stdin and proc.stdout and proc.stderr
            for req in requests:
                proc.stdin.write(json.dumps(req) + "\n")
            proc.stdin.flush()
            proc.stdin.close()
            responses = [json.loads(line) for line in proc.stdout if line.strip()]
            proc.stdout.close()
            proc.stderr.close()
            proc.wait(timeout=10)
            self.assertEqual(proc.returncode, 0)
            by_id = {r["id"]: r for r in responses}
            self.assertEqual(by_id[1]["result"]["serverInfo"]["name"], "mail")
            tool_names = {t["name"] for t in by_id[3]["result"]["tools"]}
            self.assertEqual(
                tool_names,
                {"mail_accounts", "mail_list", "mail_read", "mail_save_attachments", "mail_send", "mail_manage", "page"},
            )
            acc_payload = json.loads(by_id[4]["result"]["content"][0]["text"])
            self.assertEqual(acc_payload["default_account"], "primary")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    unittest.main()
