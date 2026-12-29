"""Offline tests for plugins/oxr: no network, no engine, a fake provider command.

Run: python3 -m unittest plugins/tests/test_oxr.py
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

PLUGIN_DIR = Path(__file__).resolve().parents[1] / "oxr"
sys.path.insert(0, str(PLUGIN_DIR))
import config  # noqa: E402
import jobs  # noqa: E402
import provider  # noqa: E402

# A fake provider: it logs every call and answers from a plan file, so the
# tests never touch a real SoMarkAI/OXR service or an OCR engine.
FAKE = '''
import json, sys
plan = json.load(open(sys.argv[1]))
log = sys.argv[2]
argv = sys.argv[3:]
try:
    prior = open(log).read()
except FileNotFoundError:
    prior = ""
seen = sum(1 for line in prior.splitlines() if "--check" in line)
with open(log, "a") as handle:
    handle.write(json.dumps(argv) + "\\n")
if argv[:1] == ["--check"]:
    if plan["check"] == "success" or (plan["check"] == "once" and seen >= 1):
        answer = plan["done"]
    else:
        answer = plan["waiting"]
else:
    answer = plan["submit"]
print(json.dumps(answer))
'''

PAGES = [
    {
        "page_num": 0,
        "page_size": {"w": 595, "h": 842},
        "blocks": [{"idx": 0, "type": "text", "content": "first page", "bbox": [1, 2, 3, 4], "format": "plain"}],
    },
    {"page_num": 1, "blocks": [{"idx": 0, "type": "title", "content": "second page"}]},
    {"page_num": 2, "blocks": []},
]

DONE = {
    "code": 0,
    "message": "ok",
    "data": {
        "status": "success",
        "task_id": "t-1",
        "result": {"outputs": {"json": {"pages": PAGES}}},
        "metadata": {"page_num": 3},
    },
}
WAITING = {"code": 0, "message": "ok", "data": {"status": "processing", "task_id": "t-1"}}
QUEUED = {"code": 0, "message": "ok", "data": {"status": "queuing", "task_id": "t-1"}}


class OxrTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.data = Path(self.dir.name) / "data"
        self.data.mkdir()
        self.script = Path(self.dir.name) / "fake_provider.py"
        self.script.write_text(FAKE, encoding="utf-8")
        self.plan = Path(self.dir.name) / "plan.json"
        self.log = Path(self.dir.name) / "calls.log"
        self.source = Path(self.dir.name) / "paper.pdf"
        self.source.write_bytes(b"%PDF-1.7\n% a stand-in document\n")

    def settings(self, **over):
        base = dict(
            transport="cli", mode="async", endpoint=None, api_key="", model=None,
            cli=sys.executable, cli_args=[str(self.script), str(self.plan), str(self.log)],
            request_timeout=30, poll_timeout=30, poll_interval=1,
            max_open_jobs=4, max_pages=100, max_source_bytes=1024 * 1024, notes=[],
        )
        base.update(over)
        return config.Config(**base)

    def write_plan(self, submit, check, done=None, waiting=None):
        self.plan.write_text(json.dumps({
            "submit": submit, "check": check,
            "done": done or DONE, "waiting": waiting or WAITING,
        }), encoding="utf-8")

    def calls(self):
        if not self.log.is_file():
            return []
        return [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]

    def uploads(self):
        return [call for call in self.calls() if call[:1] != ["--check"]]

    # ------------------------------------------------------------------
    def test_an_unbound_provider_says_so_and_sends_nothing(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            answer = jobs.Jobs(self.data).parse({"source": str(self.source)})
        self.assertEqual(answer["state"], "unavailable")
        self.assertEqual(answer["outcome"], "unavailable")
        self.assertFalse(answer["provider"]["available"])
        self.assertTrue(answer["provider"]["missing"])
        self.assertTrue(answer["provider"]["guide"])
        self.assertEqual(self.calls(), [])

    def test_a_finished_parse_is_read_page_by_page(self):
        self.write_plan(DONE, "success")
        answer = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source)})
        self.assertEqual(answer["state"], "succeeded")
        self.assertEqual(answer["pages_total"], 3)
        self.assertEqual(len(self.uploads()), 1)
        read = jobs.Jobs(self.data, self.settings()).read({"job": answer["job"], "limit": 2})
        self.assertEqual([page["page"] for page in read["pages"]], [1, 2])
        self.assertEqual(read["next_offset"], 2)
        self.assertEqual(read["pages"][0]["text"], "first page")
        self.assertEqual(read["pages"][0]["blocks"][0]["bbox"], [1.0, 2.0, 3.0, 4.0])
        self.assertEqual(read["pages"][0]["size"], {"w": 595.0, "h": 842.0})
        self.assertEqual(read["pages"][0]["source_sha256"], answer["source"]["sha256"])
        rest = jobs.Jobs(self.data, self.settings()).read({"job": answer["job"], "offset": 2})
        self.assertEqual([page["page"] for page in rest["pages"]], [3])
        self.assertIsNone(rest["next_offset"])

    def test_a_page_range_keeps_only_those_pages(self):
        self.write_plan(DONE, "success")
        answer = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "pages": "2-3"})
        read = jobs.Jobs(self.data, self.settings()).read({"job": answer["job"]})
        self.assertEqual([page["page_index"] for page in read["pages"]], [1, 2])
        self.assertEqual(read["kept"], 2)
        self.assertEqual(jobs.parse_pages("1-2,2-3", 10), [0, 1, 2])
        self.assertIsNone(jobs.parse_pages("", 10))
        for bad in ("0-2", "3-1", "a-b", "1-"):
            with self.assertRaises(config.Trouble):
                jobs.parse_pages(bad, 10)
        with self.assertRaises(config.Trouble):
            jobs.parse_pages("1-11", 10)

    def test_resuming_never_uploads_the_document_twice(self):
        self.write_plan(QUEUED, "once")
        first = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "wait": 1})
        self.assertEqual(first["state"], "running")
        self.assertEqual(first["task_id"], "t-1")
        second = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "wait": 5})
        self.assertEqual(second["state"], "succeeded")
        self.assertEqual(second["job"], first["job"])
        self.assertEqual(len(self.uploads()), 1)
        again = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "wait": 5})
        self.assertEqual(again["state"], "succeeded")
        self.assertEqual(len(self.uploads()), 1)

    def test_cancelling_leaves_the_provider_task_unknown(self):
        self.write_plan(QUEUED, "waiting")
        started = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "wait": 1})
        self.assertEqual(started["state"], "running")
        stopped = jobs.Jobs(self.data, self.settings()).cancel({"job": started["job"]})
        self.assertEqual(stopped["state"], "cancelled")
        self.assertEqual(stopped["outcome"], "unknown")
        self.assertIn("not stopped", stopped["note"])
        listed = jobs.Jobs(self.data, self.settings()).jobs({"state": "cancelled"})
        self.assertEqual([one["job"] for one in listed["jobs"]], [started["job"]])
        again = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source), "wait": 1})
        self.assertEqual(again["state"], "cancelled")
        self.assertEqual(len(self.uploads()), 1)

    def test_an_answer_without_pages_is_refused_not_empty(self):
        broken = {"code": 0, "message": "ok", "data": {"status": "success", "task_id": "t-1", "result": {"outputs": {"json": {}}}}}
        self.write_plan(broken, "success")
        answer = jobs.Jobs(self.data, self.settings()).parse({"source": str(self.source)})
        self.assertEqual(answer["state"], "failed")
        self.assertIn("pages", answer["error"])
        read = jobs.Jobs(self.data, self.settings()).read({"job": answer["job"]})
        self.assertEqual(read["state"], "failed")

    def test_the_batch_of_open_jobs_is_bounded(self):
        self.write_plan(QUEUED, "waiting")
        first = jobs.Jobs(self.data, self.settings(max_open_jobs=1)).parse({"source": str(self.source), "wait": 1})
        self.assertEqual(first["state"], "running")
        with self.assertRaises(config.Trouble) as caught:
            jobs.Jobs(self.data, self.settings(max_open_jobs=1)).parse({"source": str(self.source), "fresh": True, "wait": 1})
        self.assertIn("OXR_MAX_OPEN_JOBS", str(caught.exception))
        self.assertEqual(len(self.uploads()), 1)

    def test_a_server_error_leaves_the_upload_unknown_and_is_not_repeated(self):
        bound = self.settings(transport="http", endpoint="https://example.invalid/v1", cli=None, cli_args=[])
        refused = urllib.error.HTTPError("https://example.invalid/v1/parse/async", 503, "busy", {}, None)
        with mock.patch.object(provider.urllib.request, "urlopen", side_effect=refused) as sent:
            first = jobs.Jobs(self.data, bound).parse({"source": str(self.source)})
            self.assertEqual(first["state"], "unknown")
            self.assertEqual(first["outcome"], "unknown")
            self.assertIsNone(first["task_id"])
            self.assertIsNone(first["pages_total"])
            second = jobs.Jobs(self.data, bound).parse({"source": str(self.source)})
            self.assertEqual(second["state"], "unknown")
            self.assertEqual(sent.call_count, 1, "an unobserved upload was repeated on its own")
            third = jobs.Jobs(self.data, bound).parse({"source": str(self.source), "fresh": True})
            self.assertEqual(third["state"], "unknown")
            self.assertEqual(sent.call_count, 2)
            self.assertNotEqual(third["job"], first["job"])

    def test_settings_and_sources_are_refused_with_a_reason(self):
        with mock.patch.dict(os.environ, {"OXR_ENDPOINT": "ftp://example.invalid/v1"}, clear=True):
            with self.assertRaises(config.Trouble):
                config.load(self.data)
        with mock.patch.dict(os.environ, {"OXR_ENDPOINT": "https://user:secret@example.invalid/v1"}, clear=True):
            with self.assertRaises(config.Trouble):
                config.load(self.data)
        with mock.patch.dict(os.environ, {"OXR_ENDPOINT": "https://example.invalid/v1", "OXR_MAX_PAGES": "0"}, clear=True):
            with self.assertRaises(config.Trouble):
                config.load(self.data)
        with mock.patch.dict(os.environ, {"OXR_ENDPOINT": "https://example.invalid/v1"}, clear=True):
            bound = config.load(self.data)
        self.assertTrue(bound.available)
        self.assertEqual(bound.describe()["credential"], "absent")
        other = Path(self.dir.name) / "notes.txt"
        other.write_bytes(b"just text, not a document\n")
        self.write_plan(DONE, "success")
        with self.assertRaises(config.Trouble):
            jobs.Jobs(self.data, self.settings()).parse({"source": str(other)})
        with self.assertRaises(config.Trouble):
            jobs.Jobs(self.data, self.settings()).parse({"source": str(Path(self.dir.name) / "missing.pdf")})
        with self.assertRaises(config.Trouble):
            jobs.Jobs(self.data, self.settings()).read({"job": "oxr-000000000000000000000000"})


if __name__ == "__main__":
    unittest.main()
