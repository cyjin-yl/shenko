"""Commands on configured SSH hosts for Shenko, as an MCP server on stdio.

The hosts are those of `ssh_config` in the plugin's data directory, in the
format of OpenSSH. The owner of the machine writes it; this program only reads it.
"""

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from collections import deque
from pathlib import Path

CONFIG = Path(os.environ.get("SHENKO_PLUGIN_DATA", "")) / "ssh_config"
# A child is shown 16 KiB of a tool result.
ANSWER_BYTES = 14000
KEPT = 6000
# What this process ran, for the owner's page.
RECENT = deque(maxlen=20)
# Options on the command line win over the file.
OPTIONS = [
    "BatchMode=yes", "StrictHostKeyChecking=yes", "ConnectTimeout=15", "ServerAliveInterval=15",
    "ServerAliveCountMax=4", "ForwardAgent=no", "ForwardX11=no", "ClearAllForwardings=yes",
]


class Refused(Exception):
    pass


def hosts():
    """The names of the file, each with the comment lines right above it."""
    try:
        lines = CONFIG.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        raise Refused(f"no host is configured: the owner of this machine writes {CONFIG}") from None
    found, about = {}, []
    for line in map(str.strip, lines):
        words = line.replace("=", " ", 1).split()
        if line.startswith("#"):
            about.append(line.lstrip("# "))
            continue
        if words and words[0].lower() == "host":
            for name in words[1:]:
                if not set(name) & set("*?!") and not name.startswith("-"):
                    found[name] = " ".join(about)
        about = []
    return found


def remote_hosts(_arguments):
    return {"hosts": [{"host": name, "about": about} for name, about in hosts().items()]}


# What the host's own key is, as the owner may want to check it. ssh prints the
# server's key line with `-o` options only; nothing is executed on the host.
def _host_key(host, limit):
    """Ask ssh for the host's public key line, without running anything there."""
    options = [word for option in OPTIONS for word in ("-o", option)]
    try:
        done = subprocess.run(
            ["ssh-keygen", "-F", host, "-f", str(CONFIG.with_name("known_hosts"))],
            capture_output=True, text=True, timeout=limit,
        )
    except (OSError, subprocess.SubprocessError):
        done = None
    lines = [line.strip() for line in (done.stdout.splitlines() if done and done.returncode == 0 else [])
             if line.strip() and not line.startswith("#")]
    if lines:
        return lines
    # No known_hosts entry: ask ssh itself without requesting any remote
    # session or authentication. `-N` forbids remote command execution and
    # disabling all auth methods stops right after host-key exchange, while
    # `-v` still prints the server's host-key fingerprint into the log.
    with tempfile.NamedTemporaryFile("r", encoding="utf-8", errors="replace") as log:
        try:
            subprocess.run(
                ["ssh", "-F", str(CONFIG), "-N", "-T", "-v", "-E", log.name, *options,
                 "-o", "BatchMode=yes",
                 "-o", "PreferredAuthentications=none",
                 "-o", "PubkeyAuthentication=no",
                 "-o", "PasswordAuthentication=no",
                 "-o", "KbdInteractiveAuthentication=no",
                 "-o", "GSSAPIAuthentication=no",
                 "--", host],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                timeout=limit,
            )
        except (OSError, subprocess.SubprocessError):
            pass
        said = log.read().splitlines()
    for line in said:
        if "Server host key:" in line:
            return [line.split("Server host key:", 1)[1].strip()]
    return []


def _fingerprint_of(key_line):
    """The SHA256 fingerprint ssh-keygen reports for one public key line."""
    for word in key_line.split():
        if word.startswith("SHA256:"):
            return word
    try:
        done = subprocess.run(
            ["ssh-keygen", "-lf", "-"], input=key_line + "\n", capture_output=True, text=True, timeout=15,
        )
    except (OSError, subprocess.SubprocessError):
        return ""
    for line in done.stdout.splitlines():
        for word in line.split():
            if word.startswith("SHA256:"):
                return word
    return ""


def remote_fingerprints(arguments):
    """The public-key fingerprint of each configured host, as ssh sees it."""
    known = hosts()
    wanted = arguments.get("host")
    names = [wanted] if wanted else list(known)
    if wanted is not None and wanted not in known:
        raise Refused(f"{wanted!r} is not a configured host; there are: {', '.join(known) or 'none'}")
    limit = max(1, min(int(arguments.get("timeout_seconds", 20)), 120))
    answer = []
    for name in names:
        keys = _host_key(name, limit)
        prints = [print_ for key in keys if (print_ := _fingerprint_of(key))]
        answer.append({"host": name, "fingerprints": prints,
                       "note": "" if prints else "The host's key could not be read; it may be off or unknown to this machine."})
    return {"hosts": answer}


class Kept:
    """The beginning and the end of a stream of any length."""

    def __init__(self, stream):
        self.head, self.tail, self.size = b"", b"", 0
        self.reader = threading.Thread(target=self._read, args=(stream,), daemon=True)
        self.reader.start()

    def _read(self, stream):
        while piece := stream.read1(65536):
            self.size += len(piece)
            room = KEPT - len(self.head)
            self.head, rest = self.head + piece[:room], piece[room:]
            self.tail = (self.tail + rest)[-KEPT:]

    def text(self, limit):
        half = limit // 2
        whole = self.head + self.tail
        if self.size <= limit and len(whole) == self.size:
            return whole.decode(errors="replace")
        head, tail = self.head[:half], whole[-half:]
        left = self.size - len(head) - len(tail)
        return f"{head.decode(errors='replace')}\n…[{left} bytes left out here]…\n{tail.decode(errors='replace')}"


def _feed(stream, text):
    try:
        stream.write(text.encode())
        stream.close()
    except OSError:
        pass  # The command ended without reading all of it.


def _size(value) -> int:
    """Bytes of an answer as a child sees it: its JSON as text inside the JSON of the task result."""
    return len(json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False).encode())


def remote_run(arguments):
    started = time.time()
    answer = _run(arguments)
    RECENT.appendleft((started, answer["host"], str(arguments["command"]), answer["ended"], answer["exit_code"]))
    return answer


def _run(arguments):
    host, command = str(arguments.get("host") or ""), str(arguments.get("command") or "")
    known = hosts()
    if host not in known:
        raise Refused(f"{host!r} is not a configured host; there are: {', '.join(known) or 'none'}")
    if not command.strip():
        raise Refused("command is empty")
    limit = max(1, min(int(arguments.get("timeout_seconds", 60)), 540))
    options = [word for option in OPTIONS for word in ("-o", option)]
    # What ssh itself says goes to its own file, so it is never mistaken for the command's stderr.
    with tempfile.NamedTemporaryFile("r", encoding="utf-8", errors="replace") as log:
        process = subprocess.Popen(
            ["ssh", "-F", str(CONFIG), "-T", "-v", "-E", log.name, *options, "--", host, command],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        out, err = Kept(process.stdout), Kept(process.stderr)
        threading.Thread(target=_feed, args=(process.stdin, str(arguments.get("stdin") or "")), daemon=True).start()
        try:
            process.wait(limit)
            timed_out = False
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            timed_out = True
        for stream in (out, err):
            stream.reader.join(5)
        said = log.read().splitlines()
    sent = any("Sending command: " in line for line in said)
    exited = any("client_input_channel_req" in line and "rtype exit-s" in line for line in said)
    own = "\n".join(line for line in said if not line.startswith(("debug", "OpenSSH_", "Authenticated to")))
    if not sent:
        ended, note = "not_connected", "Nothing ran there. " + (own or "ssh gave no reason.")
    elif timed_out:
        ended, note = "timed_out", f"No end within {limit} seconds. The command may still be running there."
    elif not exited:
        ended, note = "connection_lost", "The command was sent; how it ended is unknown. " + own
    else:
        ended, note = "exited", ""
        if any("rtype exit-signal" in line for line in said):
            note = "A signal ended the command."
    length = KEPT * 2
    while True:
        answer = {
            "host": host,
            "ended": ended,
            "exit_code": process.returncode if ended == "exited" else None,
            "stdout": out.text(length),
            "stderr": err.text(length),
            "note": note[:900],
        }
        if _size(answer) <= ANSWER_BYTES or length < 200:
            return answer
        length = length * 3 // 4


WORDS = {
    "zh": {
        "hosts": "电脑", "recent": "最近的命令", "host": "名称", "about": "说明", "time": "时间", "command": "命令",
        "ended": "结果", "none": "这次启动后还没有运行过命令。", "missing": "还没有配置电脑。把它们写进这个文件，一台一段：",
        "exited": "完成", "code": "退出码 {}", "not_connected": "没连上", "connection_lost": "连接中断", "timed_out": "超时",
        "key": "公钥指纹", "key_unknown": "未能读到",
    },
    "en": {
        "hosts": "Computers", "recent": "Recent commands", "host": "Name", "about": "About", "time": "Time", "command": "Command",
        "ended": "Result", "none": "No command since the plugin started.", "missing": "No computer yet. Write one block for each in this file:",
        "exited": "Done", "code": "Exit code {}", "not_connected": "Not connected", "connection_lost": "Connection lost", "timed_out": "Timed out",
        "key": "Public key fingerprint", "key_unknown": "Could not read",
    },
}


def page(arguments):
    """What the owner sees: the computers, and what was run on them."""
    word = WORDS["en" if str(arguments.get("locale", "")).startswith("en") else "zh"]

    def node(name, kind, children=(), **props):
        return {"node_id": name, "kind": kind, "props": props, "children": list(children)}

    try:
        known = hosts()
    except Refused:
        known = {}
    if known:
        prints = {row["host"]: row["fingerprints"] for row in remote_fingerprints({})["hosts"]}
        known_prints = [name for name, found in prints.items() if found]
        if known_prints:
            rows = [[name, about, ", ".join(prints.get(name) or []) or word["key_unknown"]]
                    for name, about in known.items()]
            table = node("host-table", "table", columns=[word["host"], word["about"], word["key"]], rows=rows)
        else:
            table = node("host-table", "table", columns=[word["host"], word["about"]],
                         rows=[list(row) for row in known.items()])
    else:
        example = f"# {word['about']}\nHost my-server\n  HostName 192.0.2.1\n  User me\n  IdentityFile ~/.ssh/id_ed25519"
        table = node("host-help", "text", [node("host-example", "code", language=str(CONFIG), code=example)], text=word["missing"])
    rows = []
    for started, host, command, ended, code in list(RECENT):
        result = word["code"].format(code) if ended == "exited" and code else word[ended]
        at = time.localtime(started)
        today = at[:3] == time.localtime()[:3]
        rows.append([time.strftime("%H:%M" if today else "%m-%d %H:%M", at), host, command[:200], result])
    recent = (node("recent-table", "table", columns=[word[key] for key in ("time", "host", "command", "ended")], rows=rows)
              if rows else node("recent-none", "text", text=word["none"]))
    return {"nodes": [node("hosts", "section", [table], title=word["hosts"]), node("recent", "section", [recent], title=word["recent"])]}


TOOLS = {"remote_hosts": remote_hosts, "remote_run": remote_run, "remote_fingerprints": remote_fingerprints, "page": page}


def _call(name, arguments):
    try:
        answer, failed = TOOLS[name](arguments), False
    except Exception as error:
        answer, failed = {"error": (f"{error}" or type(error).__name__)[:900]}, True
    result = {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": failed}
    return {**result, "structuredContent": answer} if name == "page" else result


def serve(package: Path):
    manifest = json.loads((package / "plugin.json").read_text())
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    tools.append({"name": "page", "description": "The owner's page.", "inputSchema": {"type": "object"}})
    writing = threading.Lock()

    def answer(request, **reply):
        line = json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}, ensure_ascii=False)
        with writing:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    def call(request):
        params = request.get("params", {})
        answer(request, result=_call(params.get("name"), params.get("arguments") or {}))

    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request or "method" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            answer(request, result={"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": info})
        elif method == "ping":
            answer(request, result={})
        elif method == "tools/list":
            answer(request, result={"tools": tools})
        elif method == "tools/call" and request.get("params", {}).get("name") in TOOLS:
            threading.Thread(target=call, args=(request,), daemon=True).start()
        else:
            answer(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    serve(Path(__file__).resolve().parent)
