"""Bounded, resumable parse jobs kept in this plugin's own data directory.

One document is uploaded once. A job remembers the accepted task identity, so
calling again resumes it and never uploads the same document twice; only an
explicit `fresh` starts a new upload. The batch of open jobs is bounded.

No lock is held while a provider is waited on: a running parse never blocks
`oxr.read`, `oxr.jobs`, `oxr.status` or `oxr.cancel`, and a cancellation written
while waiting is seen by the next poll.
"""

import hashlib
import json
import os
import re
import threading
import time
import uuid
from pathlib import Path

import config
import provider
from config import Trouble

OPEN = ("queued", "running", "unknown")
# A child is shown 16 KiB of a tool result; a window of pages stays under this.
ANSWER_BYTES = 12000
TERMINAL = ("succeeded", "failed", "cancelled")
JOB_ID = re.compile(r"^oxr-[0-9a-f]{24}$")
MAGIC = (
    (b"%PDF-", "application/pdf"),
    (b"\x89PNG\r\n\x1a\n", "image/png"),
    (b"\xff\xd8\xff", "image/jpeg"),
)
# Held only while a record is read, changed and written back.
CLAIM = threading.Lock()


def parse_pages(text, maximum):
    """`1-5,8` -> zero-based page indexes; nothing means the whole document."""
    if text is None or not str(text).strip():
        return None
    chosen, seen = [], set()
    for piece in str(text).replace(" ", "").split(","):
        if not piece:
            continue
        first, _, last = piece.partition("-")
        if not first.isdigit() or (last and not last.isdigit()) or ("-" in piece and not last):
            raise Trouble(f"pages must look like 1-5,8; {piece!r} does not")
        low, high = int(first), int(last or first)
        if low < 1 or high < low:
            raise Trouble(f"pages must count from 1 and rise; {piece!r} does not")
        for number in range(low, high + 1):
            if number - 1 in seen:
                continue
            seen.add(number - 1)
            chosen.append(number - 1)
        if len(chosen) > maximum:
            raise Trouble(f"a job keeps at most {maximum} pages (OXR_MAX_PAGES); {len(chosen)} were asked for")
    return chosen


def media_of(head):
    for magic, media in MAGIC:
        if head.startswith(magic):
            return media
    return None


def fingerprint(path, limit):
    file = Path(path)
    if not file.is_file():
        raise Trouble("the source is not a readable file in this sandbox")
    size = file.stat().st_size
    if size > limit:
        raise Trouble(f"the source is {size} bytes; this plugin reads at most {limit} (OXR_MAX_SOURCE_BYTES)")
    digest = hashlib.sha256()
    with file.open("rb") as handle:
        head = handle.read(16)
        digest.update(head)
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
    media = media_of(head)
    if media is None:
        raise Trouble("only PDF, PNG and JPEG documents are parsed; the source is none of them")
    return {"sha256": digest.hexdigest(), "bytes": size, "media": media}


class Jobs:
    def __init__(self, data_dir, settings=None):
        self.data_dir = Path(data_dir)
        self.root = self.data_dir / "jobs"
        self.root.mkdir(parents=True, exist_ok=True)
        self.cfg = settings or config.load(self.data_dir)

    # ---- records -------------------------------------------------------
    def _path(self, job):
        if not isinstance(job, str) or not JOB_ID.match(job):
            raise Trouble("a job is named oxr- followed by 24 hexadecimal digits")
        return self.root / f"{job}.json"

    def _load(self, job):
        path = self._path(job)
        if not path.is_file():
            raise Trouble(f"there is no job {job}")
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            raise Trouble(f"job {job} could not be read: {error}") from None

    def _save(self, record):
        record["updated_at"] = int(time.time())
        path = self._path(record["job"])
        temporary = path.with_suffix(".new")
        temporary.write_text(json.dumps(record, ensure_ascii=False), encoding="utf-8")
        os.replace(temporary, path)

    def _update(self, job, cancelled_ok=False, **changes):
        """Change one record under the claim lock. A cancelled job stays cancelled."""
        with CLAIM:
            record = self._load(job)
            if record["state"] == "cancelled" and not cancelled_ok:
                return record, False
            record.update(changes)
            self._save(record)
            return record, True

    def _all(self):
        found = []
        for path in sorted(self.root.glob("oxr-*.json")):
            try:
                found.append(json.loads(path.read_text(encoding="utf-8")))
            except (OSError, ValueError):
                continue
        return found

    def _open(self):
        return [one for one in self._all() if one.get("state") in OPEN]

    def _derived(self, source, selected):
        """The one job a document and a page selection belong to, whatever the spelling."""
        key = json.dumps({
            "source": source["sha256"], "pages": "all" if selected is None else selected,
            "transport": self.cfg.kind, "endpoint": self.cfg.endpoint or "", "command": self.cfg.cli or "",
            "mode": self.cfg.mode, "model": self.cfg.model or "",
        }, sort_keys=True)
        return "oxr-" + hashlib.sha256(key.encode("utf-8")).hexdigest()[:24]

    def _summary(self, record, note=None):
        answer = {
            "job": record["job"],
            "state": record["state"],
            "source": {**record["source"], "name": record.get("name")},
            "pages_total": record.get("pages_total"),
            "selected": record.get("selected"),
            "task_id": record.get("task_id"),
            "note": note or record.get("note"),
            "provider": self.cfg.describe(),
        }
        if record.get("error"):
            answer["error"] = record["error"]
        if record.get("warnings"):
            answer["warnings"] = record["warnings"]
        if record["state"] == "unknown":
            answer["outcome"] = "unknown"
        return answer

    # ---- tools ---------------------------------------------------------
    def status(self, given):
        return {"provider": self.cfg.describe(), "open_jobs": len(self._open())}

    def jobs(self, given):
        state = str(given.get("state") or "open")
        if state not in ("open", "all", *TERMINAL, "unknown"):
            raise Trouble("state must be open, succeeded, failed, cancelled, unknown or all")
        found = [one for one in self._all() if state == "all" or (one.get("state") in OPEN if state == "open" else one.get("state") == state)]
        found.sort(key=lambda one: one.get("updated_at", 0), reverse=True)
        offset = int(given.get("offset") or 0)
        limit = min(max(int(given.get("limit") or 20), 1), 50)
        page = found[offset:offset + limit]
        return {
            "open": len(self._open()),
            "limit_open": self.cfg.max_open_jobs,
            "jobs": [self._summary(one) for one in page],
            "next_offset": offset + len(page) if offset + len(page) < len(found) else None,
            "provider": self.cfg.describe(),
        }

    def parse(self, given):
        if not self.cfg.available:
            return {
                "state": "unavailable",
                "outcome": "unavailable",
                "note": "no provider is bound, so nothing was sent and nothing was parsed",
                "provider": self.cfg.describe(),
            }
        source = given.get("source")
        if not isinstance(source, str) or not source:
            raise Trouble("source must be a file the host opened for this call")
        name = str(given.get("name") or Path(source).name)
        selected = parse_pages(given.get("pages"), self.cfg.max_pages)
        fingerprint_of = fingerprint(source, self.cfg.max_source_bytes)
        asked_wait = given.get("wait")
        wait = self.cfg.poll_timeout if asked_wait is None else min(max(int(asked_wait), 0), self.cfg.poll_timeout)
        deadline = time.monotonic() + wait
        asked = given.get("job")
        fresh = bool(given.get("fresh"))
        with CLAIM:
            if asked:
                record = self._load(asked)
                if record["source"]["sha256"] != fingerprint_of["sha256"]:
                    raise Trouble(f"job {asked} belongs to another document")
            elif fresh:
                record = self._new("oxr-" + uuid.uuid4().hex[:24], fingerprint_of, name, selected)
            else:
                record = self._existing_or_new(self._derived(fingerprint_of, selected), fingerprint_of, name, selected)
            state = record["state"]
            if state == "succeeded":
                return self._summary(record, "this document was already parsed; nothing was uploaded again")
            if state == "cancelled":
                return self._summary(record, "this job was cancelled here; the provider's task may still run. "
                                             "Pass \"fresh\": true to send a new upload.")
            if state == "failed":
                return self._summary(record, "this job ended in a refusal. Pass \"fresh\": true to send a new upload.")
            if state == "unknown" and not record.get("task_id"):
                return self._summary(record, "an earlier upload's outcome is unknown and no task identity was kept, so it is "
                                             "not repeated. Pass \"fresh\": true to send a new upload.")
            send = state == "queued"
            if send:
                others = [one for one in self._open() if one["job"] != record["job"]]
                if len(others) >= self.cfg.max_open_jobs:
                    raise Trouble(f"the bounded batch already holds {self.cfg.max_open_jobs} open jobs "
                                  f"(OXR_MAX_OPEN_JOBS); read or cancel one first")
                record["state"] = "running"
                record["note"] = None
                self._save(record)
            job = record["job"]
        if send:
            try:
                answer = provider.submit(self.cfg, source, name, deadline)
            except provider.Unavailable as error:
                self._update(job, state="queued", note=str(error))
                raise Trouble(str(error)) from None
            except provider.Refused as error:
                return self._finish(job, "failed", error=str(error))
            except provider.Unknown as error:
                return self._finish(job, "unknown", note=str(error), task_id=error.task_id)
            if answer["state"] == "running":
                record, kept = self._update(job, task_id=answer["task_id"], warnings=answer.get("warnings") or [])
                if not kept:
                    return self._summary(record, "this job was cancelled here; the provider's task was not stopped")
            else:
                return self._finish(job, "succeeded", pages=answer["pages"], warnings=answer.get("warnings"))
        return self._poll(job, deadline)

    def _existing_or_new(self, job, fingerprint_of, name, selected):
        path = self._path(job)
        if path.is_file():
            record = self._load(job)
            if record["source"]["sha256"] == fingerprint_of["sha256"]:
                return record
        return self._new(job, fingerprint_of, name, selected)

    def _new(self, job, fingerprint_of, name, selected):
        record = {
            "job": job,
            "state": "queued",
            "source": fingerprint_of,
            "name": name,
            "selected": selected,
            "pages_total": None,
            "task_id": None,
            "note": None,
            "error": None,
            "warnings": [],
            "pages": [],
            "created_at": int(time.time()),
        }
        self._save(record)
        return record

    def _finish(self, job, state, pages=None, warnings=None, error=None, note=None, task_id=None):
        changes = {"state": state}
        if pages is not None:
            changes["pages"] = pages
            changes["pages_total"] = len(pages)
        if warnings is not None:
            changes["warnings"] = warnings
        if error is not None:
            changes["error"] = error
        if note is not None:
            changes["note"] = note
        if task_id is not None:
            changes["task_id"] = task_id
        record, kept = self._update(job, cancelled_ok=(state == "cancelled"), **changes)
        if not kept:
            return self._summary(record, "this job was cancelled here; the provider's task was not stopped")
        return self._summary(record)

    def _poll(self, job, deadline):
        while True:
            record = self._load(job)
            if record["state"] == "cancelled":
                return self._summary(record, "this job was cancelled here; the provider's task was not stopped")
            if record["state"] == "succeeded":
                return self._summary(record)
            if not record.get("task_id"):
                return self._summary(record, "local waiting ended before a task identity was kept; the outcome stays unknown")
            if time.monotonic() >= deadline:
                return self._summary(record, "local waiting ended; the provider's task keeps running and was not stopped")
            try:
                answer = provider.check(self.cfg, record["task_id"], deadline)
            except provider.Refused as error:
                return self._finish(job, "failed", error=str(error))
            except provider.Unknown as error:
                return self._finish(job, "unknown", note=str(error))
            if answer["state"] == "succeeded":
                return self._finish(job, "succeeded", pages=answer["pages"], warnings=answer.get("warnings"), note=None)
            time.sleep(min(self.cfg.poll_interval, max(deadline - time.monotonic(), 0)))

    def read(self, given):
        record = self._load(given.get("job"))
        if record["state"] != "succeeded":
            return self._summary(record, "this job has no parsed pages yet")
        chosen = parse_pages(given.get("pages"), self.cfg.max_pages)
        indexes = chosen if chosen is not None else record.get("selected")
        pages = record["pages"] if indexes is None else [page for page in record["pages"] if page["page_index"] in set(indexes)]
        offset = int(given.get("offset") or 0)
        limit = min(max(int(given.get("limit") or 20), 1), 50)
        sha = record["source"]["sha256"]
        window, used = [], 0
        for page in pages[offset:offset + limit]:
            shown = {**page, "source_sha256": sha}
            size = len(json.dumps(shown, ensure_ascii=False))
            if window and used + size > ANSWER_BYTES:
                break
            window.append(shown)
            used += size
        end = offset + len(window)
        return {
            "job": record["job"],
            "state": record["state"],
            "source": {**record["source"], "name": record.get("name")},
            "pages_total": record.get("pages_total"),
            "kept": len(pages),
            "offset": offset,
            "limit": limit,
            "next_offset": end if end < len(pages) else None,
            "pages": window,
        }

    def cancel(self, given):
        record = self._load(given.get("job"))
        if record["state"] == "succeeded":
            return self._summary(record, "this job already finished; nothing was cancelled")
        if record["state"] == "cancelled":
            return self._summary(record, "this job was already cancelled here; the provider's task is not claimed stopped")
        note = "local waiting and reading stopped; the provider's task was not stopped and may still be running"
        if not record.get("task_id"):
            note = "local work stopped before any upload was accepted; nothing was sent to the provider"
        answer = self._finish(record["job"], "cancelled", note=note)
        if record.get("task_id"):
            answer["outcome"] = "unknown"
        return answer
