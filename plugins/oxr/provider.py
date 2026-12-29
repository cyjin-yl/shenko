"""Provider adapters for the oxr plugin: the SoMarkAI/OXR HTTP contract and a local command.

Both adapters speak the same upstream envelope, `{code, message, warnings, data}`:

* `POST /parse/sync` — multipart upload, the whole result in one answer.
* `POST /parse/async`, then `POST /parse/async_check` — submit, then poll by task id.
* a command that takes `--input <file> --name <name>` (and `--check <task id>`) and prints
  the same envelope on stdout.

Nothing here invents a field. A missing page list, a page count that disagrees with the
returned pages, a malformed page index or an unknown task status is refused, never repaired
into an empty success. An answer whose outcome was not observed stays unknown.
"""

import json
import subprocess
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

MAX_ANSWER_BYTES = 64 * 1024 * 1024
KNOWN_STATUS = ("queuing", "processing", "success", "failed")


class Unavailable(Exception):
    """No provider is bound or the bound one cannot be started here."""


class Refused(Exception):
    """The provider answered, and the answer is terminal: nothing was parsed."""


class Unknown(Exception):
    """The outcome was not observed. An accepted task id, when there is one, is kept."""

    def __init__(self, reason, task_id=None):
        super().__init__(reason)
        self.task_id = task_id


def _text(value, limit=900):
    return str(value)[:limit]


def _non_empty(value):
    return value if isinstance(value, str) and value.strip() else None


def _whole_number(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _envelope(raw):
    try:
        found = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise Refused("the provider answer is not JSON") from None
    if not isinstance(found, dict):
        raise Refused("the provider answer is not a JSON object")
    return found


def _pages(envelope):
    data = envelope.get("data")
    if not isinstance(data, dict):
        raise Refused("`data` is missing from the parse answer")
    result = data.get("result")
    if not isinstance(result, dict):
        raise Refused("`data.result` is missing: the answer carries no parse result")
    outputs = result.get("outputs")
    document = outputs.get("json") if isinstance(outputs, dict) else None
    if not isinstance(document, dict):
        raise Refused("`data.result.outputs.json` is missing")
    reported = document.get("pages")
    if not isinstance(reported, list):
        raise Refused("`data.result.outputs.json.pages` is missing; an absent page list is not an empty document")
    metadata = data.get("metadata")
    count = metadata.get("page_num") if isinstance(metadata, dict) else None
    if count is not None:
        if not _whole_number(count):
            raise Refused("`data.metadata.page_num` is not a page count")
        if count != len(reported):
            raise Refused("the returned pages do not match `data.metadata.page_num`")
    seen, pages = set(), []
    for position, page in enumerate(reported):
        if not isinstance(page, dict):
            raise Refused("a page of the answer is not a JSON object")
        if "page_num" in page:
            number = page["page_num"]
            if not _whole_number(number):
                raise Refused("`pages[].page_num` is not an unsigned whole number")
        else:
            number = position
        if number >= len(reported):
            raise Refused("a page index lies outside the returned page inventory")
        if number in seen:
            raise Refused("two pages carry the same index")
        seen.add(number)
        pages.append(_page(page, number))
    return pages


def _page(page, number):
    blocks = page.get("blocks")
    if blocks is None:
        blocks = []
    if not isinstance(blocks, list):
        raise Refused("`pages[].blocks` is not a list")
    mapped = []
    for position, block in enumerate(blocks):
        if not isinstance(block, dict):
            raise Refused("a block of a page is not a JSON object")
        box = block.get("bbox")
        if isinstance(box, list) and len(box) == 4 and all(
            isinstance(one, (int, float)) and not isinstance(one, bool) for one in box
        ):
            box = [float(one) for one in box]
        else:
            box = None
        order = block.get("idx")
        mapped.append({
            "order": order if _whole_number(order) else position,
            "type": _non_empty(block.get("type")),
            "text": block.get("content") if isinstance(block.get("content"), str) else "",
            "format": _non_empty(block.get("format")),
            "bbox": box,
        })
    size = page.get("page_size")
    width = size.get("w") if isinstance(size, dict) else None
    height = size.get("h") if isinstance(size, dict) else None
    if not all(isinstance(one, (int, float)) and not isinstance(one, bool) and one > 0 for one in (width, height)):
        width = height = None
    return {
        "page": number + 1,
        "page_index": number,
        "text": "\n".join(block["text"] for block in mapped if block["text"]),
        "blocks": mapped,
        "size": {"w": float(width), "h": float(height)} if width is not None else None,
    }


def _interpret(envelope, asked_task=None):
    """What an envelope means: finished pages, a still running task, or a refusal."""
    data = envelope.get("data")
    if not isinstance(data, dict):
        raise Refused("`data` is missing from the answer")
    status = data.get("status")
    if asked_task is not None and data.get("task_id") != asked_task:
        raise Refused("the answer does not carry the task identity that was asked for")
    if status == "failed":
        raise Refused(_text(data.get("error") or "the provider reported the task as failed"))
    if status is not None and status not in KNOWN_STATUS:
        raise Refused("the answer carries an unknown task status")
    if status in ("queuing", "processing"):
        task_id = data.get("task_id") or asked_task
        if not _non_empty(task_id):
            raise Refused("the answer reports a running task without its identity")
        return {"state": "running", "task_id": task_id, "warnings": envelope.get("warnings") or []}
    if status == "success" or (status is None and isinstance(data.get("result"), dict)):
        return {"state": "succeeded", "task_id": data.get("task_id") or asked_task,
                "pages": _pages(envelope), "warnings": envelope.get("warnings") or []}
    raise Refused("the answer has neither a parse result nor a known task status")


def _task_id(data):
    task_id = data.get("task_id") if isinstance(data, dict) else None
    if not isinstance(task_id, str) or not task_id.strip() or len(task_id) > 4096:
        # The upload was answered, so it may well have been accepted: this is
        # not a refusal, and the document is not sent again on its own.
        raise Unknown("the provider answered the upload without `data.task_id`; whether it parses is unknown")
    return task_id


def _multipart(fields, file_name, payload):
    boundary = "----shenko-oxr-" + uuid.uuid4().hex
    body = bytearray()
    for key, value in fields.items():
        body += f"--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n".encode("utf-8")
    body += (
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n"
        "Content-Type: application/octet-stream\r\n\r\n"
    ).encode("utf-8")
    body += payload + b"\r\n" + f"--{boundary}--\r\n".encode("utf-8")
    return bytes(body), f"multipart/form-data; boundary={boundary}"


def _read_bounded(answer):
    declared = answer.headers.get("Content-Length") if hasattr(answer, "headers") else None
    if declared is not None and declared.isdigit() and int(declared) > MAX_ANSWER_BYTES:
        raise Refused("the provider answer is larger than 64 MiB and was not read")
    total, chunks = 0, []
    while True:
        chunk = answer.read(65536)
        if not chunk:
            break
        total += len(chunk)
        if total > MAX_ANSWER_BYTES:
            raise Refused("the provider answer is larger than 64 MiB and was not read whole")
        chunks.append(chunk)
    return b"".join(chunks)


def _budget(cfg, deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise Unknown("the local waiting budget ended before this request was sent")
    return min(cfg.request_timeout, left)


def _post(cfg, path, body, content_type, deadline):
    request = urllib.request.Request(
        cfg.endpoint + path, data=body, headers={"Content-Type": content_type}, method="POST"
    )
    timeout = _budget(cfg, deadline)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as answer:
            status = getattr(answer, "status", 200)
            raw = _read_bounded(answer)
    except urllib.error.HTTPError as error:
        if error.code >= 500:
            raise Unknown(f"the provider answered HTTP {error.code} for {path}; whether it was accepted is unknown") from None
        raise Refused(f"the provider answered HTTP {error.code} for {path}") from None
    except urllib.error.URLError as error:
        raise Unknown(f"no answer came from {path} ({_text(error.reason)}); whether it was accepted is unknown") from None
    except TimeoutError:
        raise Unknown(f"no answer came from {path} within the local budget; whether it was accepted is unknown") from None
    except OSError as error:
        raise Unknown(f"the connection to {path} broke ({_text(error)}); whether it was accepted is unknown") from None
    if status >= 500:
        raise Unknown(f"the provider answered HTTP {status} for {path}; whether it was accepted is unknown")
    if status >= 400:
        raise Refused(f"the provider answered HTTP {status} for {path}")
    return _envelope(raw)


def _fields(cfg):
    fields = {"output_formats": "json"}
    if cfg.api_key:
        fields["api_key"] = cfg.api_key
    return fields


def _safe_name(name):
    cleaned = "".join(one if one.isalnum() or one in "._-" else "_" for one in str(name))[:120]
    return cleaned or "document"


def submit(cfg, path, name, deadline):
    """Send one document once. Returns a running handle or the finished pages."""
    if cfg.kind == "cli":
        return _cli(cfg, ["--input", str(path), "--name", _safe_name(name)], deadline)
    payload = Path(path).read_bytes()
    body, content_type = _multipart(_fields(cfg), _safe_name(name), payload)
    if cfg.mode == "sync":
        return _interpret(_post(cfg, "/parse/sync", body, content_type, deadline))
    envelope = _post(cfg, "/parse/async", body, content_type, deadline)
    data = envelope.get("data")
    if not isinstance(data, dict):
        raise Refused("`data` is missing from the async acceptance")
    if isinstance(data.get("result"), dict) and data.get("status") in (None, "success"):
        return _interpret(envelope)
    return {"state": "running", "task_id": _task_id(data), "warnings": envelope.get("warnings") or []}


def check(cfg, task_id, deadline):
    """One bounded question about an accepted task. It never uploads anything."""
    if cfg.kind == "cli":
        return _cli(cfg, ["--check", task_id], deadline)
    fields = {"task_id": task_id}
    if cfg.api_key:
        fields["api_key"] = cfg.api_key
    body, content_type = _form(fields)
    return _interpret(_post(cfg, "/parse/async_check", body, content_type, deadline), asked_task=task_id)


def _form(fields):
    boundary = "----shenko-oxr-" + uuid.uuid4().hex
    body = bytearray()
    for key, value in fields.items():
        body += f"--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n".encode("utf-8")
    body += f"--{boundary}--\r\n".encode("utf-8")
    return bytes(body), f"multipart/form-data; boundary={boundary}"


def _cli(cfg, tail, deadline):
    command = cfg.cli_path
    if not command:
        raise Unavailable(f"OXR_CLI names {cfg.cli}, which is not an executable file in this sandbox")
    argv = [command] + list(cfg.cli_args) + tail
    try:
        done = subprocess.run(argv, capture_output=True, timeout=_budget(cfg, deadline), check=False)
    except FileNotFoundError:
        raise Unavailable(f"OXR_CLI names {cfg.cli}, which is not an executable file in this sandbox") from None
    except subprocess.TimeoutExpired:
        raise Unknown("the command did not answer within the local budget; its own work may continue") from None
    except OSError as error:
        raise Unknown(f"the command could not be run to an answer ({_text(error)}); its outcome is unknown") from None
    if done.returncode != 0:
        raise Refused(f"the command exited with {done.returncode}: {_text(done.stderr.decode('utf-8', 'replace').strip())}")
    if len(done.stdout) > MAX_ANSWER_BYTES:
        raise Refused("the command printed more than 64 MiB and its answer was not read whole")
    return _interpret(_envelope(done.stdout))
