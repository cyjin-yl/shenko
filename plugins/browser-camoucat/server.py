"""The browser.engine tool of Shenko's Camoucat plugin, as an MCP server on stdio."""

import json
import os
import signal
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from engine import Engines


def run(engines, arguments):
    action, version = arguments.get("action", "status"), arguments.get("version")
    if action not in ("status", "update", "rollback", "use"):
        raise ValueError("action is status, update, rollback or use")
    if (action == "use") != bool(version):
        raise ValueError("version belongs to action use, which needs it")
    done = None
    if action == "rollback":
        done = f"switched to {engines.rollback()}"
    elif action != "status":
        done = engines.update(version)
    return {"action": action, "outcome": done, **engines.status()}


def serve(package: Path, engines: Engines):
    manifest = json.loads((package / "plugin.json").read_text())
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request or "method" not in request:
            continue
        method, params = request["method"], request.get("params", {})
        reply = {}
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            reply["result"] = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": info}
        elif method == "ping":
            reply["result"] = {}
        elif method == "tools/list":
            reply["result"] = {"tools": tools}
        elif method == "tools/call" and params.get("name") == "browser_engine":
            try:
                answer, failed = run(engines, params.get("arguments") or {}), False
            except Exception as error:
                answer, failed = {"error": f"{error}"}, True
            text = json.dumps(answer, ensure_ascii=False)
            reply["result"] = {"content": [{"type": "text", "text": text}], "isError": failed}
        else:
            reply["error"] = {"code": -32601, "message": f"{method} is not served"}
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}, ensure_ascii=False), flush=True)


def check_daily(engines):
    while True:
        try:
            engines.check_when_due()
        except OSError as error:
            print(f"the check could not start: {error}", file=sys.stderr, flush=True)
        time.sleep(60)


if __name__ == "__main__":
    # A normal exit also stops a browser that is just being checked.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    engines = Engines(Path(os.environ["SHENKO_PLUGIN_DATA"]))
    threading.Thread(target=check_daily, args=(engines,), daemon=True).start()
    serve(Path(__file__).resolve().parent, engines)
