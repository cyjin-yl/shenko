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
from pathlib import Path

CONFIG = Path(os.environ.get("SHENKO_PLUGIN_DATA", "")) / "ssh_config"
# A child is shown 16 KiB of a tool result.
ANSWER_BYTES = 14000
KEPT = 6000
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


TOOLS = {"remote_hosts": remote_hosts, "remote_run": remote_run}


def _call(name, arguments):
    try:
        answer, failed = TOOLS[name](arguments), False
    except Exception as error:
        answer, failed = {"error": (f"{error}" or type(error).__name__)[:900]}, True
    return {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": failed}


def serve(package: Path):
    manifest = json.loads((package / "plugin.json").read_text())
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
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
