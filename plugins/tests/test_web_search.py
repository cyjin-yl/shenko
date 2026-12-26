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


def saved_text(name):
    return (PAGES / name).read_text()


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
            "so360": engines.so360_results(saved("so360")),
            "yahoo": engines.yahoo_results(saved("yahoo")),
            "baidu": engines.baidu_results(saved("baidu")),
            "duckduckgo": engines.duckduckgo_results(saved("duckduckgo")),
            "searxng_world": engines.searxng_results(saved_text("searxng_world.json")),
            "yahoo_news": engines.yahoo_news_results(saved("yahoo_news")),
        }
        found = {name: list(results) for name, results in found.items()}
        self.assertEqual(
            found["so360"],
            [
                {"title": "Rust 异步编程 async/await | 菜鸟教程", "url": "https://www.runoob.com/rust/rust-async-await.html", "snippet": "异步编程是一种处理非阻塞操作的方式。"},
                {"title": "Rust 异步指南", "url": "https://example.cn/blog/async", "snippet": "详细介绍异步运行时。"},
            ],
        )
        self.assertEqual(found["yahoo"], [{"title": "Asynchronous Programming in Rust", "url": "https://rust-lang.github.io/async-book/?a=1", "snippet": "2 days ago A book about async & await"}])
        self.assertEqual(found["baidu"], [{"title": "噗噗是什么", "url": "https://example.cn/a?x=1&y=2", "snippet": "一段摘要文字"}])
        self.assertEqual(found["duckduckgo"], [{"title": "Async Book", "url": "https://doc.rust-lang.org/book/async.html", "snippet": "Learn async and await in Rust."}])
        self.assertEqual(
            found["searxng_world"],
            [
                {"title": "Introduction - Asynchronous Programming in Rust", "url": "https://rust-lang.github.io/async-book/", "snippet": "Asynchronous Programming in Rust."},
                {"title": "Async/await", "url": "https://en.wikipedia.org/wiki/Async/await", "snippet": "Syntactic feature for asynchronous programming."},
            ],
        )
        self.assertIn("duckduckgo", engines.SEARCH)
        self.assertIn("searxng-world", engines.SEARCH)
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
        with self.assertRaisesRegex(engines.NoAnswer, "yahoo: .*so360: .*baidu: .*duckduckgo: "):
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
        self.assertEqual(replies[1]["result"]["serverInfo"]["version"], "1.3.0")
        tools = replies[2]["result"]["tools"]
        self.assertEqual([tool["name"] for tool in tools], ["web_search", "web_news", "web_read"])
        self.assertIn("engines", tools[0]["inputSchema"]["properties"])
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

    def test_captcha_classification_and_wikipedia_fallback(self):
        class FakeWeb:
            def __init__(self, responses):
                self.responses = responses
                self.title = ""
                self.body_head = ""

            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                for prefix, response in self.responses.items():
                    if url.startswith(prefix):
                        return response
                raise AssertionError(f"unexpected url: {url}")

        zh_wiki_json = json.dumps({
            "query": {
                "search": [
                    {"title": "量子计算机", "snippet": "<span class=\"searchmatch\">量子计算</span>的基本原理。"},
                    {"title": "量子力学", "snippet": "研究微观粒子运动规律的物理学分支。"},
                ]
            }
        })
        en_wiki_json = json.dumps({
            "query": {
                "search": [
                    {"title": "Async/await", "snippet": "Syntactic feature for asynchronous programming."},
                ]
            }
        })

        # 1) All primary engines hit CAPTCHA / 403 -> Wikipedia fallback rescues Chinese query.
        blocked_responses = {
            "https://www.so.com/s": mock.Mock(status=403, text="<html><title>Forbidden</title><body>Access Denied</body></html>"),
            "https://search.yahoo.com/search": mock.Mock(status=403, text="<html><title>Forbidden</title><body>403</body></html>"),
            "https://www.baidu.com/s": mock.Mock(status=200, text="<html><title>安全验证码-独立验证</title><body>请完成验证</body></html>"),
            "https://html.duckduckgo.com/html/": mock.Mock(status=202, text="<html><title>DuckDuckGo</title><body>anomaly-modal</body></html>"),
            "https://searxng.world/search": mock.Mock(status=403, text="<html><title>Forbidden</title><body>403</body></html>"),
            "https://zh.wikipedia.org/w/api.php": mock.Mock(status=200, text=zh_wiki_json),
            "https://en.wikipedia.org/w/api.php": mock.Mock(status=200, text=en_wiki_json),
        }
        cn_found = engines.ask(
            engines.SEARCH, lambda: FakeWeb(blocked_responses), "量子计算 原理", 1, 5, fallback=engines.SEARCH_FALLBACK
        )
        self.assertEqual([r["title"] for r in cn_found["results"]], ["量子计算机", "量子力学"])
        self.assertEqual(cn_found["results"][0]["engines"], ["wikipedia"])
        self.assertIn("zh.wikipedia.org/wiki/", cn_found["results"][0]["url"])
        self.assertIn("http_403", cn_found["engines_that_failed"]["so360"])
        self.assertIn("http_403", cn_found["engines_that_failed"]["yahoo"])
        self.assertIn("captcha_blocked", cn_found["engines_that_failed"]["baidu"])
        self.assertIn("captcha_blocked", cn_found["engines_that_failed"]["duckduckgo"])
        self.assertEqual(cn_found["engine_status"]["duckduckgo"]["status"], "captcha_blocked")
        self.assertEqual(cn_found["engine_status"]["duckduckgo"]["hits"], 0)
        self.assertEqual(cn_found["engine_status"]["searxng-world"]["status"], "http_403")
        self.assertEqual(cn_found["engine_status"]["wikipedia"], {"status": "ok", "hits": 2, "detail": ""})

        # 2) English query falls back to en.wikipedia.org.
        en_found = engines.ask(
            engines.SEARCH, lambda: FakeWeb(blocked_responses), "rust async programming", 1, 5, fallback=engines.SEARCH_FALLBACK
        )
        self.assertEqual(en_found["results"][0]["url"], "https://en.wikipedia.org/wiki/Async/await")

        # 3) A normal results page whose query/title mentions "验证码" is NOT false-positive blocked,
        # and sparse hits (1 primary hit < 3) are topped up by Wikipedia while keeping primary first.
        normal_captcha_topic = (
            '<html><head><title>验证码 原理_360搜索</title></head><body><ul class="result">'
            '<li class="res-list"><h3 class="res-title"><a data-mdurl="https://example.cn/captcha-guide">验证码设计原理</a></h3>'
            '<p class="res-desc"><span data-result-summary>图灵测试与图形验证码原理。</span></p></li></ul></body></html>'
        )
        sparse_responses = dict(blocked_responses, **{"https://www.so.com/s": mock.Mock(status=200, text=normal_captcha_topic)})
        sparse_found = engines.ask(
            engines.SEARCH, lambda: FakeWeb(sparse_responses), "验证码 原理", 1, 5, fallback=engines.SEARCH_FALLBACK
        )
        self.assertEqual(sparse_found["results"][0]["url"], "https://example.cn/captcha-guide")
        self.assertEqual(sparse_found["results"][0]["engines"], ["so360"])
        self.assertIn("wikipedia", sparse_found["results"][1]["engines"])

    def test_all_engines_captcha_blocked_returns_structured_diagnostic(self):
        class BlockedWeb:
            def __init__(self):
                self.title = ""
                self.body_head = ""

            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                if "wikipedia.org" in url:
                    return mock.Mock(status=200, text='{"query": {"search": []}}')
                if "baidu.com" in url:
                    return mock.Mock(status=200, text="<html><title>安全验证码-独立验证</title></html>")
                if "duckduckgo.com" in url:
                    return mock.Mock(status=202, text="<html><title>DuckDuckGo</title></html>")
                return mock.Mock(status=403, text="<html><title>Forbidden</title></html>")

        with tempfile.TemporaryDirectory() as data, \
             mock.patch.object(server, "DATA", Path(data)), \
             mock.patch.object(client, "Browser", lambda *_: BlockedWeb()):
            reply = server._call("web_search", {"query": "不存在的词条 xyz"})
        self.assertTrue(reply["isError"])
        payload = json.loads(reply["content"][0]["text"])
        self.assertEqual(payload["reason"], "captcha_blocked")
        self.assertIn("captcha_blocked", payload["error"])
        self.assertIn("Camoufox", payload["error"])
        self.assertIn("web.read", payload["error"])
        self.assertIn("captcha_blocked", payload["engines_that_failed"]["baidu"])
        self.assertIn("http_403", payload["engines_that_failed"]["so360"])
        self.assertEqual(payload["engine_status"]["duckduckgo"]["status"], "captcha_blocked")
        self.assertEqual(payload["engine_status"]["baidu"]["status"], "captcha_blocked")
        self.assertEqual(payload["engine_status"]["so360"]["status"], "http_403")

    def test_empty_http_200_echoing_captcha_query_is_not_misclassified(self):
        class EmptyEchoWeb:
            def __init__(self, page_title, query):
                self.page_title = page_title
                self.query = query
                self.title = ""
                self.body_head = ""

            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                if "wikipedia.org" in url or "searxng.world" in url:
                    return mock.Mock(status=200, text='{"query": {"search": []}, "results": []}')
                body = (
                    f'<html><head><title>{self.page_title}</title></head>'
                    f'<body><input name="q" value="{self.query}"><p>No results for {self.query}.</p></body></html>'
                )
                return mock.Mock(status=200, text=body)

        for query, page_title in (
            ("captcha xyznonexistent", "captcha xyznonexistent - Search"),
            ("验证码 xyznonexistent", "验证码 xyznonexistent - 360搜索"),
        ):
            with self.assertRaises(engines.NoAnswer) as caught:
                engines.ask(
                    engines.SEARCH,
                    lambda q=query, t=page_title: EmptyEchoWeb(t, q),
                    query,
                    1,
                    5,
                    fallback=engines.SEARCH_FALLBACK,
                )
            error = caught.exception
            self.assertIsNone(error.reason)
            self.assertNotIn("captcha_blocked", str(error))
            for engine_name in engines.SEARCH:
                why = error.engines_that_failed[engine_name]
                self.assertIn("its answer held no results", why)
                self.assertNotIn("captcha_blocked", why)

        # An HTTP 200 empty page whose title literally contains captcha_blocked/http_403
        # is still no_results, not a blocked engine.
        literal_title = "captcha_blocked http_403 - Search"
        with self.assertRaises(engines.NoAnswer) as caught:
            engines.ask(
                engines.SEARCH,
                lambda: EmptyEchoWeb(literal_title, "xyznonexistent"),
                "xyznonexistent",
                1,
                5,
                fallback=engines.SEARCH_FALLBACK,
            )
        literal_error = caught.exception
        self.assertIsNone(literal_error.reason)
        for engine_name in engines.SEARCH:
            self.assertEqual(literal_error.engine_status[engine_name]["status"], "no_results", engine_name)
        self.assertTrue(all(item["status"] == "no_results" for item in literal_error.engine_status.values()))

    def test_engine_status_engines_selection_and_ddg_priority(self):
        def one(*urls):
            return lambda *_: [{"title": url, "url": url, "snippet": ""} for url in urls]

        # DuckDuckGo's 1.25 merge weight ranks its healthy results above equal-rank peers.
        weighted = engines.ask(
            {"a": one("https://a/"), "duckduckgo": one("https://ddg/")}, lambda: mock.MagicMock(title="q"), "q", 1, 5
        )
        self.assertEqual([item["url"] for item in weighted["results"]], ["https://ddg/", "https://a/"])
        self.assertEqual(weighted["engine_status"], {
            "a": {"status": "ok", "hits": 1, "detail": ""},
            "duckduckgo": {"status": "ok", "hits": 1, "detail": ""},
        })
        self.assertEqual(weighted["engines_that_failed"], {})

        searxng_json = saved_text("searxng_world.json")
        yahoo_html = saved_text("yahoo.html")

        class MixedWeb:
            seen = []

            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                self.seen.append(url)
                if "duckduckgo.com" in url:
                    return mock.Mock(status=202, text="<html><title>DuckDuckGo</title><body>anomaly-modal</body></html>")
                if url.startswith("https://search.yahoo.com/search"):
                    return mock.Mock(status=200, text=yahoo_html)
                if url.startswith("https://searxng.world/search"):
                    return mock.Mock(status=200, text=searxng_json)
                return mock.Mock(status=403, text="<html><title>Forbidden</title><body>Access Denied</body></html>")

        with tempfile.TemporaryDirectory() as data, \
             mock.patch.object(server, "DATA", Path(data)), \
             mock.patch.object(client, "Browser", lambda *_: MixedWeb()):
            reply = server._call("web_search", {"query": "rust async"})
            self.assertFalse(reply["isError"], reply)
            payload = json.loads(reply["content"][0]["text"])
            self.assertIn("captcha_blocked", payload["engines_that_failed"]["duckduckgo"])
            self.assertEqual(payload["engine_status"]["duckduckgo"]["status"], "captcha_blocked")
            self.assertEqual(payload["engine_status"]["duckduckgo"]["hits"], 0)
            self.assertEqual(payload["engine_status"]["yahoo"]["status"], "ok")
            self.assertEqual(payload["engine_status"]["yahoo"]["hits"], 1)
            self.assertEqual(payload["engine_status"]["searxng-world"]["hits"], 2)
            self.assertEqual(payload["engine_status"]["so360"]["status"], "http_403")
            self.assertTrue(payload["results"])

            MixedWeb.seen.clear()
            selected = server._call("web_search", {"query": "rust async", "engines": ["yahoo", "searxng-world"]})
            self.assertFalse(selected["isError"], selected)
            selected_payload = json.loads(selected["content"][0]["text"])
            self.assertEqual(list(selected_payload["engine_status"]), ["yahoo", "searxng-world"])
            self.assertEqual(selected_payload["engines_that_failed"], {})
            self.assertTrue(all("search.yahoo.com" in url or "searxng.world" in url for url in MixedWeb.seen))

            unknown = server._call("web_search", {"query": "rust async", "engines": ["nope"]})
            self.assertTrue(unknown["isError"])
            unknown_text = unknown["content"][0]["text"]
            self.assertIn("unknown engine(s): nope", unknown_text)
            self.assertIn("available engines:", unknown_text)
            self.assertIn("duckduckgo", unknown_text)
            self.assertIn("wikipedia", unknown_text)

            empty = server._call("web_search", {"query": "rust async", "engines": []})
            self.assertTrue(empty["isError"])
            self.assertIn("available engines:", empty["content"][0]["text"])

    def test_explicit_engines_skip_automatic_wikipedia_fallback(self):
        yahoo_html = saved_text("yahoo.html")

        class OnlyYahooWeb:
            seen = []

            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                self.seen.append(url)
                if url.startswith("https://search.yahoo.com/search"):
                    return mock.Mock(status=200, text=yahoo_html)
                raise AssertionError(f"unexpected url: {url}")

        with tempfile.TemporaryDirectory() as data, \
             mock.patch.object(server, "DATA", Path(data)), \
             mock.patch.object(client, "Browser", lambda *_: OnlyYahooWeb()):
            reply = server._call("web_search", {"query": "rust async", "max_results": 6, "engines": ["yahoo"]})
            self.assertFalse(reply["isError"], reply)
            payload = json.loads(reply["content"][0]["text"])
            self.assertEqual(len(payload["results"]), 1)
            self.assertEqual(payload["results"][0]["engines"], ["yahoo"])
            self.assertEqual(list(payload["engine_status"]), ["yahoo"])
            self.assertEqual(payload["engines_that_failed"], {})
            self.assertTrue(OnlyYahooWeb.seen)
            self.assertTrue(all("search.yahoo.com" in url for url in OnlyYahooWeb.seen), OnlyYahooWeb.seen)

        wiki_json = json.dumps({"query": {"search": [{"title": "Async/await", "snippet": "Syntactic feature."}]}})

        class OnlyWikiWeb:
            def __enter__(self):
                return self

            def __exit__(self, *_):
                pass

            def request(self, method, url, **options):
                if "wikipedia.org" in url:
                    return mock.Mock(status=200, text=wiki_json)
                raise AssertionError(f"unexpected url: {url}")

        with tempfile.TemporaryDirectory() as data, \
             mock.patch.object(server, "DATA", Path(data)), \
             mock.patch.object(client, "Browser", lambda *_: OnlyWikiWeb()):
            reply = server._call("web_search", {"query": "async rust", "engines": ["wikipedia"]})
            self.assertFalse(reply["isError"], reply)
            payload = json.loads(reply["content"][0]["text"])
            self.assertEqual(list(payload["engine_status"]), ["wikipedia"])
            self.assertEqual(payload["engine_status"]["wikipedia"]["status"], "ok")
            self.assertIn("wikipedia.org/wiki/", payload["results"][0]["url"])

    def test_request_timeout_reports_timeout_status(self):
        def one(*urls):
            return lambda *_: [{"title": url, "url": url, "snippet": ""} for url in urls]

        def slow(*_):
            raise TimeoutError("request timed out")

        def wrapped_timeout(*_):
            try:
                raise TimeoutError("connect timed out")
            except TimeoutError as cause:
                raise client.Refused("PrimpError: request failed") from cause

        found = engines.ask(
            {"ok": one("https://ok/"), "slow": slow, "wrapped": wrapped_timeout},
            lambda: mock.MagicMock(title="q"),
            "q",
            1,
            5,
        )
        self.assertEqual(found["engine_status"]["slow"], {"status": "timeout", "hits": 0, "detail": "request timed out"})
        self.assertEqual(found["engine_status"]["wrapped"]["status"], "timeout")
        self.assertEqual(found["engines_that_failed"]["wrapped"], "PrimpError: request failed")
        self.assertEqual(found["engine_status"]["ok"], {"status": "ok", "hits": 1, "detail": ""})

    def test_optional_configured_search_providers(self):
        with tempfile.TemporaryDirectory() as data:
            data_dir = Path(data)
            self.assertEqual(engines.load_configured_engines(data_dir), {})

            # Malformed JSON is ignored safely without breaking zero-config search.
            (data_dir / "search-config.json").write_text("{not valid json", encoding="utf-8")
            self.assertEqual(engines.load_configured_engines(data_dir), {})

            secret_brave = "BSA-secret-token-xyz"
            secret_tavily = "tvly-secret-token-abc"
            (data_dir / "search-config.json").write_text(json.dumps({
                "searxng_url": "https://searx.example.org/",
                "brave_api_key": secret_brave,
                "tavily_api_key": secret_tavily,
            }), encoding="utf-8")
            configured = engines.load_configured_engines(data_dir)
            self.assertEqual(set(configured), {"searxng", "brave", "tavily"})

            class FakeApiWeb:
                def __init__(self, fail_brave=False):
                    self.fail_brave = fail_brave
                    self.title = ""
                    self.body_head = ""

                def __enter__(self):
                    return self

                def __exit__(self, *_):
                    pass

                def request(self, method, url, **options):
                    if url.startswith("https://searx.example.org/search"):
                        return mock.Mock(status=200, text=json.dumps({
                            "results": [{"title": "SearX Hit", "url": "https://example.org/sx", "content": "From SearXNG"}]
                        }))
                    if url.startswith("https://api.search.brave.com/"):
                        assert options["headers"]["X-Subscription-Token"] == secret_brave
                        if self.fail_brave:
                            return mock.Mock(status=403, text="Forbidden")
                        return mock.Mock(status=200, text=json.dumps({
                            "web": {"results": [{"title": "Brave Hit", "url": "https://example.org/br", "description": "From Brave"}]}
                        }))
                    if url.startswith("https://api.tavily.com/search"):
                        assert options["headers"]["Authorization"] == f"Bearer {secret_tavily}"
                        return mock.Mock(status=200, text=json.dumps({
                            "results": [{"title": "Tavily Hit", "url": "https://example.org/tv", "content": "From Tavily"}]
                        }))
                    raise AssertionError(f"unexpected url: {url}")

            found = engines.ask(configured, lambda: FakeApiWeb(), "test query", 1, 6)
            self.assertEqual({r["url"] for r in found["results"]}, {
                "https://example.org/sx", "https://example.org/br", "https://example.org/tv",
            })

            # Failed API provider reports http_403 and never leaks the API key.
            partial = engines.ask(configured, lambda: FakeApiWeb(fail_brave=True), "test query", 1, 6)
            self.assertIn("http_403", partial["engines_that_failed"]["brave"])
            self.assertNotIn(secret_brave, json.dumps(partial))


if __name__ == "__main__":
    unittest.main()
