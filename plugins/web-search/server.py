"""Web search, news and page reading for Shenko, as an MCP server on stdio."""

import json
import os
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import client
import engines
import page

# A child is shown 16 KiB of a tool result.
ANSWER_BYTES = 14000
PAGE_SECONDS = 600
READ_SECONDS = 20
DATA = Path(os.environ.get("SHENKO_PLUGIN_DATA", ""))
_pages = {}
_pages_lock = threading.Lock()


def _size(value) -> int:
    """Bytes of an answer as a child sees it: its JSON as text inside the JSON of the task result."""
    return len(json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False).encode())


def _count(value) -> int:
    return max(1, min(int(value), 10))


def _find(kind, arguments, argument, *, fallback=None):
    query = str(arguments.get("query") or "").strip()
    if not query:
        raise client.Refused("query is empty")
    found = engines.ask(
        kind,
        lambda: client.Browser(DATA),
        query,
        argument,
        _count(arguments.get("max_results", 6)),
        fallback=fallback,
    )
    while _size(found) > ANSWER_BYTES:
        found["results"].pop()
    return found


def _look_into(result, query, limit):
    try:
        _, _, text = _read(result["url"])
        result["passages"] = page.passages(text, query, limit) or "nothing on the page matches the query"
    except Exception as error:  # the other results are still of use
        result["not_read"] = f"{error}"[:160] or type(error).__name__


def _selected_engines(arguments, available):
    chosen = arguments.get("engines")
    if chosen is None:
        return available
    names = [name.strip() for name in chosen if isinstance(name, str)] if isinstance(chosen, list) else []
    if not names or len(names) != len(chosen) or not all(names):
        raise client.Refused(
            f"engines must be a non-empty list of engine names; available engines: {', '.join(sorted(available))}"
        )
    deduped = list(dict.fromkeys(names))
    unknown = [name for name in deduped if name not in available]
    if unknown:
        raise client.Refused(
            f"unknown engine(s): {', '.join(unknown)}; available engines: {', '.join(sorted(available))}"
        )
    return {name: available[name] for name in deduped}


def web_search(arguments):
    configured = engines.load_configured_engines(DATA)
    available = engines.SEARCH | engines.SEARCH_FALLBACK | configured
    if arguments.get("engines") is None:
        selected, fallback = engines.SEARCH | configured, engines.SEARCH_FALLBACK
    else:
        selected, fallback = _selected_engines(arguments, available), None
    found = _find(
        selected,
        arguments,
        max(1, int(arguments.get("page", 1))),
        fallback=fallback,
    )
    reading = found["results"][: max(0, min(int(arguments.get("read", 0)), 3))]
    if reading:
        looks = [threading.Thread(target=_look_into, args=(result, str(arguments["query"]), 1500), daemon=True) for result in reading]
        for look in looks:
            look.start()
        until = time.monotonic() + READ_SECONDS
        for look in looks:
            look.join(max(0, until - time.monotonic()))
        found = json.loads(json.dumps(found))
        for result in found["results"][: len(reading)]:
            if "passages" not in result and "not_read" not in result:
                result["not_read"] = "the site had not answered in time"
        while _size(found) > ANSWER_BYTES:
            longest = max(found["results"], key=lambda result: len(result.get("passages", "")))
            if len(longest.get("passages", "")) > 300:
                longest["passages"] = longest["passages"][: len(longest["passages"]) * 3 // 4]
            else:
                found["results"].pop()
    return found


def web_news(arguments):
    period = arguments.get("period")
    if period not in (None, "d", "w", "m"):
        raise client.Refused("period is d (day), w (week) or m (month)")
    return _find(engines.NEWS, arguments, period)


def _read(url):
    with _pages_lock:
        kept = _pages.get(url)
    if kept and time.monotonic() - kept[0] < PAGE_SECONDS:
        return kept[1:]
    with client.Browser(DATA) as web:
        reply = web.request("GET", url)
    if reply.status >= 400:
        raise client.Refused(f"the site answered HTTP {reply.status}")
    if "html" in reply.kind:
        root = page.parse(reply.text)
        title, text = page.title(root), page.markdown(root, reply.url)
    elif reply.kind.startswith("text/") or "json" in reply.kind or "xml" in reply.kind:
        title, text = "", reply.text
    else:
        raise client.Refused(f"this is not a text page but {reply.kind or 'of an unnamed type'}")
    entry = (time.monotonic(), reply.url, title, text)
    keys = (url,) if reply.url == url else (url, reply.url)
    with _pages_lock:
        for key in keys:
            _pages.pop(key, None)
        while len(_pages) + len(keys) > 16:
            _pages.pop(next(iter(_pages)))
        for key in keys:
            _pages[key] = entry
    return reply.url, title, text


def web_read(arguments):
    """One part of a page. The rest follows from next_offset."""
    url, title, text = _read(str(arguments.get("url") or ""))
    start, length = max(0, int(arguments.get("offset", 0))), 5000
    if start >= len(text):
        return {
            "url": url,
            "title": title[:200],
            "offset": start,
            "total_characters": len(text),
            "next_offset": None,
            "text_from_the_site": "",
        }
    while True:
        end = min(len(text), start + length)
        answer = {
            "url": url,
            "title": title[:200],
            "offset": start,
            "total_characters": len(text),
            "next_offset": end if end < len(text) else None,
            "text_from_the_site": text[start:end],
        }
        if _size(answer) <= ANSWER_BYTES or length < 100:
            return answer
        length = max(1, length * 3 // 4)


TOOLS = {"web_search": web_search, "web_news": web_news, "web_read": web_read}


def _call(name, arguments):
    try:
        answer, failed = TOOLS[name](arguments), False
    except engines.NoAnswer as error:
        answer = {"error": (f"{error}" or type(error).__name__)[:900]}
        if error.reason:
            answer["reason"] = error.reason
        if error.engines_that_failed:
            answer["engines_that_failed"] = error.engines_that_failed
        if error.engine_status:
            answer["engine_status"] = error.engine_status
        failed = True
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
