"""Document parsing through a configured SoMarkAI/OXR provider, as an MCP server on stdio."""

import json
import os
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import config
from jobs import Jobs

DATA = Path(os.environ.get("SHENKO_PLUGIN_DATA", ""))


def _answer(name, given):
    # No lock here: a parse that waits on a provider must not hold back a read,
    # a listing, a status or a cancellation. Records change under jobs.CLAIM.
    try:
        answer = Jobs(DATA)[name](given)
        return {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": False}
    except config.Trouble as error:
        told = {"error": (str(error) or type(error).__name__)[:900], "provider": _describe()}
        return {"content": [{"type": "text", "text": json.dumps(told, ensure_ascii=False)}], "isError": True}
    except Exception as error:  # never take the server down with a call
        told = {"error": (str(error) or type(error).__name__)[:900]}
        return {"content": [{"type": "text", "text": json.dumps(told, ensure_ascii=False)}], "isError": True}


def _describe():
    try:
        return config.load(DATA).describe()
    except config.Trouble as error:
        return {"available": False, "missing": [str(error)], "guide": list(config.GUIDE)}


TOOLS = {
    "oxr_parse": "parse",
    "oxr_read": "read",
    "oxr_jobs": "jobs",
    "oxr_cancel": "cancel",
    "oxr_status": "status",
}


def serve(package: Path):
    manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
    offered = [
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
        answer(request, result=_answer(TOOLS[params["name"]], params.get("arguments") or {}))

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
            answer(request, result={"tools": offered})
        elif method == "tools/call" and request.get("params", {}).get("name") in TOOLS:
            threading.Thread(target=call, args=(request,), daemon=True).start()
        else:
            answer(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    serve(Path(__file__).resolve().parent)
