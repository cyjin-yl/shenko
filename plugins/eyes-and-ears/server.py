"""Looking at videos and listening to sound for Shenko, as an MCP server on stdio."""

import json
import os
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from media import Media


def _call(tools, name, given):
    given = dict(given)
    if "from" in given:
        given["start"] = float(given.pop("from"))
    if "to" in given:
        given["end"] = float(given.pop("to"))
    try:
        return {"content": tools[name](**given), "isError": False}
    except Exception as error:
        told = json.dumps({"error": (f"{error}" or type(error).__name__)[:900]}, ensure_ascii=False)
        return {"content": [{"type": "text", "text": told}], "isError": True}


def serve(package: Path, data: Path):
    media = Media(data)
    tools = {"look": media.look, "look_image": media.look_image, "listen": media.listen, "notes": media.notes}
    manifest = json.loads((package / "plugin.json").read_text())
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
        answer(request, result=_call(tools, params.get("name"), params.get("arguments") or {}))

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
        elif method == "tools/call" and request.get("params", {}).get("name") in tools:
            threading.Thread(target=call, args=(request,), daemon=True).start()
        else:
            answer(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    serve(Path(__file__).resolve().parent, Path(os.environ["SHENKO_PLUGIN_DATA"]))
