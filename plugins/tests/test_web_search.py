"""python3 -m unittest plugins/tests/test_web_search.py (fetches the pinned client from PyPI)."""

import http.server
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

PACKAGE = Path(__file__).resolve().parents[1] / "web-search"
PAGES = Path(__file__).resolve().parent / "pages"
sys.path.insert(0, str(PACKAGE))
import client
import engines
import page
import server


def saved(name):
    return page.parse((PAGES / f"{name}.html").read_text())


class Site(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.seen.append(self.path)
        if self.path.startswith("/to?"):
            self.send_response(302)
            self.send_header("Location", self.path[4:])
            self.end_headers()
            return
        if self.path == "/slow":
            time.sleep(1.5)
        text = '<meta charset="gbk"><title>标题</title><body><h1>你好</h1><p>看<a href="/b">这里</a></p><script>x</script><pre>a\n  b</pre>'
        body = (text + "<p>" + "很长的正文" * 3000).encode("gbk")
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class WebSearch(unittest.TestCase):
    def test_each_engine_page_gives_results(self):
        found = {
            "yahoo": engines.yahoo_results(saved("yahoo")),
            "baidu": engines.baidu_results(saved("baidu")),
            "startpage": engines.startpage_results(saved("startpage")),
            "mojeek": engines.mojeek_results(saved("mojeek")),
            "yahoo_news": engines.yahoo_news_results(saved("yahoo_news")),
        }
        found = {name: list(results) for name, results in found.items()}
        self.assertEqual(found["yahoo"], [{"title": "Asynchronous Programming in Rust", "url": "https://rust-lang.github.io/async-book/?a=1", "snippet": "2 days ago A book about async & await"}])
        self.assertEqual(found["baidu"], [{"title": "噗噗是什么", "url": "https://example.cn/a?x=1&y=2", "snippet": "一段摘要文字"}])
        self.assertEqual(found["startpage"], [{"title": "The Guide", "url": "https://doc.example.org/guide", "snippet": "How it works."}])
        self.assertEqual(found["mojeek"], [{"title": "Rust Language", "url": "https://www.rust-lang.org/", "snippet": "Reliable and efficient software."}])
        news = {item["url"]: item for item in found["yahoo_news"]}["https://news.example.com/story.html?guccounter=1"]
        self.assertEqual((news["title"], news["source"], news["snippet"]), ("Big story", "Example Times", "What happened."))
        self.assertRegex(news["date"], r"^\d{4}-\d\d-\d\dT")

    def test_a_page_is_read_in_parts_and_no_connection_leaves_the_public_internet(self):
        site = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Site)
        site.seen = []
        threading.Thread(target=site.serve_forever, daemon=True).start()
        self.addCleanup(site.server_close)
        self.addCleanup(site.shutdown)
        port = site.server_port
        real = socket.getaddrinfo

        def lookup(host, *args, **kwargs):
            return real("127.0.0.1" if host == "public.example" else host, *args, **kwargs)

        with tempfile.TemporaryDirectory() as data, mock.patch.object(server, "DATA", Path(data)):
            private = server._call("web_read", {"url": f"http://localhost:{port}/secret"})
            self.assertTrue(private["isError"])
            self.assertIn("localhost is not a public address", private["content"][0]["text"])
            # public.example stands for a public site that sends the reader to a private one.
            checked = []

            def public(address):
                checked.append(address)
                return len(checked) == 1

            with mock.patch.object(socket, "getaddrinfo", lookup), mock.patch.object(client, "is_public", public):
                hop = server._call("web_read", {"url": f"http://public.example:{port}/to?http://127.0.0.1:{port}/secret"})
            self.assertIn("127.0.0.1 is not a public address", hop["content"][0]["text"])
            self.assertEqual([path for path in site.seen if path == "/secret"], [])

            with mock.patch.object(socket, "getaddrinfo", lookup), mock.patch.object(client, "is_public", lambda _: True):
                text, offset = "", 0
                while offset is not None:
                    reply = server._call("web_read", {"url": f"http://public.example:{port}/a", "offset": offset})
                    self.assertFalse(reply["isError"], reply)
                    self.assertLess(len(json.dumps(reply["content"][0]["text"], ensure_ascii=False).encode()), 16000)
                    part = json.loads(reply["content"][0]["text"])
                    self.assertEqual(part["url"], f"http://public.example:{port}/a")
                    text, offset = text + part["text_from_the_site"], part["next_offset"]
                with mock.patch.object(client, "TIMEOUT", 2):
                    slow = server._call("web_read", {"url": f"http://public.example:{port}/slow"})
                self.assertFalse(slow["isError"], slow)
        self.assertTrue(text.startswith(f"# 你好\n\n看[这里](http://public.example:{port}/b)\n\n```\na\n  b\n```"), text[:200])
        self.assertEqual(text.count("很长的正文"), 3000)
        for address in ("10.0.0.1", "169.254.169.254", "::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1", "224.0.0.1", "100.64.0.1"):
            self.assertFalse(client.is_public(address), address)

    def test_the_server_answers_mcp_and_names_every_engine_that_failed(self):
        def one(*urls):
            return lambda *_: [{"title": url, "url": url, "snippet": ""} for url in urls]

        merged = engines.ask(
            {"a": one("https://one/", "https://www.two/x/?utm_source=a"), "b": one("https://two/x", "https://three/"), "c": one()},
            lambda: mock.MagicMock(title="empty"), "q", 1, 5,
        )
        self.assertEqual([(item["url"], item["engines"]) for item in merged["results"]], [
            ("https://www.two/x/?utm_source=a", ["a", "b"]), ("https://one/", ["a"]), ("https://three/", ["b"]),
        ])
        self.assertEqual(list(merged["engines_that_failed"]), ["c"])
        text = "关于我们\n\n" + "无关的话。" * 200 + "\n\n噗噗的生日是十二月一日。\n\n" + "别的内容。" * 200
        found = page.passages(text, "噗噗 生日", 300)
        self.assertIn("噗噗的生日是十二月一日。", found)
        self.assertNotIn("别的内容", found)
        self.assertLessEqual(len(found), 300)
        with self.assertRaisesRegex(engines.NoAnswer, "yahoo: .*baidu: .*startpage: .*mojeek: "):
            engines.ask(engines.SEARCH, mock.Mock(side_effect=client.Refused("refused")), "q", 1, 5)
        with tempfile.TemporaryDirectory() as data:
            asked = [
                {"id": 0, "method": "server/discover"},
                {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}},
                {"method": "notifications/initialized"},
                {"id": 2, "method": "tools/list"},
                {"id": 3, "method": "tools/call", "params": {"name": "web_search", "arguments": {"query": " "}}},
            ]
            process = subprocess.Popen(
                ["/usr/bin/python3", "-I", "server.py"], cwd=PACKAGE, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                env={"PATH": os.environ["PATH"], "SHENKO_PLUGIN_DATA": data}, text=True,
            )
            replies = []
            for request in asked:
                process.stdin.write(json.dumps({"jsonrpc": "2.0", **request}) + "\n")
                process.stdin.flush()
                if "id" in request:
                    replies.append(json.loads(process.stdout.readline()))
            process.stdin.close()
            self.assertEqual(process.wait(10), 0)
            process.stdout.close()
        self.assertEqual(replies[0]["error"]["code"], -32601)
        self.assertEqual(replies[1]["result"]["serverInfo"]["name"], "web-search")
        self.assertEqual([tool["name"] for tool in replies[2]["result"]["tools"]], ["web_search", "web_news", "web_read"])
        self.assertTrue(replies[3]["result"]["isError"])

    def test_news_period_works_for_baidu_and_bing_rss(self):
        baidu_html = """
        <html><head><title>百度资讯搜索</title></head><body>
          <div mu="https://example.cn/fresh">
            <h3><a href="#">今日人工智能进展</a></h3>
            <span aria-label="发布于">3小时前</span>
            <span aria-label="新闻来源">示例新闻</span>
            <span aria-label="摘要">刚刚发布的消息</span>
          </div>
          <div mu="https://example.cn/old">
            <h3><a href="#">去年的旧新闻</a></h3>
            <span aria-label="发布于">2024年1月5日</span>
            <span aria-label="新闻来源">示例新闻</span>
            <span aria-label="摘要">很久以前</span>
          </div>
        </body></html>
        """
        seen_params = []

        class FakeWeb:
            def __init__(self, body):
                self.body = body
                self.title = ""

            def request(self, method, url, **options):
                seen_params.append((url, options.get("params")))
                return mock.Mock(status=200, text=self.body)

        baidu_items = list(engines.baidu_news(FakeWeb(baidu_html), "人工智能", "d"))
        self.assertEqual([item["url"] for item in baidu_items], ["https://example.cn/fresh"])
        self.assertIn("gpc", seen_params[0][1])
        self.assertEqual(seen_params[0][1]["tfflag"], "1")

        bing_xml = """<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0" xmlns:News="http://www.bing.com/news">
          <channel><item>
            <title>人工智能新动态</title>
            <link>https://www.bing.com/news/apiclick.aspx?tid=1&amp;url=https%3a%2f%2fnews.example.cn%2fstory%2f42</link>
            <description>&lt;b&gt;要闻&lt;/b&gt;摘要</description>
            <pubDate>Thu, 24 Dec 2026 16:00:00 GMT</pubDate>
            <News:Source>示例日报</News:Source>
          </item></channel>
        </rss>"""
        bing_items = list(engines.bing_news(FakeWeb(bing_xml), "人工智能", "w"))
        self.assertEqual(bing_items, [{
            "title": "人工智能新动态",
            "url": "https://news.example.cn/story/42",
            "date": "2026-12-24T16:00Z",
            "source": "示例日报",
            "snippet": "要闻摘要",
        }])
        self.assertEqual(seen_params[1][1]["qft"], 'interval="8"')
        self.assertIn("bing-news", engines.NEWS)

    def test_web_read_caches_redirected_url_and_reports_offset(self):
        site = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Site)
        site.seen = []
        threading.Thread(target=site.serve_forever, daemon=True).start()
        self.addCleanup(site.server_close)
        self.addCleanup(site.shutdown)
        port = site.server_port
        real = socket.getaddrinfo

        def lookup(host, *args, **kwargs):
            return real("127.0.0.1" if host == "public.example" else host, *args, **kwargs)

        with tempfile.TemporaryDirectory() as data, mock.patch.object(server, "DATA", Path(data)):
            with server._pages_lock:
                server._pages.clear()
            with mock.patch.object(socket, "getaddrinfo", lookup), mock.patch.object(client, "is_public", lambda _: True):
                first = json.loads(server._call(
                    "web_read", {"url": f"http://public.example:{port}/to?http://public.example:{port}/a"}
                )["content"][0]["text"])
                self.assertEqual(first["offset"], 0)
                self.assertEqual(first["url"], f"http://public.example:{port}/a")
                self.assertGreater(first["next_offset"], 0)
                fetches_after_first = len(site.seen)

                second = json.loads(server._call(
                    "web_read", {"url": first["url"], "offset": first["next_offset"]}
                )["content"][0]["text"])
                self.assertEqual(second["offset"], first["next_offset"])
                self.assertEqual(len(site.seen), fetches_after_first)
                if second["next_offset"] is not None:
                    self.assertGreater(second["next_offset"], second["offset"])

                past_end = json.loads(server._call(
                    "web_read", {"url": first["url"], "offset": first["total_characters"] + 100}
                )["content"][0]["text"])
                self.assertEqual(past_end["text_from_the_site"], "")
                self.assertIsNone(past_end["next_offset"])


if __name__ == "__main__":
    unittest.main()
