"""Search engines, in the order they are asked.

The order of SEARCH was measured on 2026-12-23 with Chinese and English queries.
Bing is left out on purpose: for Chinese queries it returned poisoned results.
"""

import re
from datetime import datetime, timedelta, timezone
from urllib.parse import unquote

from page import parse, title


class NoAnswer(Exception):
    """An engine gave no usable result. The text says what it gave instead."""


def _text(node):
    return node.text() if node else ""


def _open(web, method, url, **options):
    reply = web.request(method, url, **options)
    root = parse(reply.text)
    web.title = title(root)[:60] or "no title"
    if reply.status != 200:
        raise NoAnswer(f"HTTP {reply.status}, page title: {web.title}")
    return root


def _yahoo_target(link):
    """Yahoo links go through its own counter; the real address is inside."""
    href = link.get("href") if link else ""
    found = re.search(r"/RU=(.+?)/R[KS]=", href)
    return unquote(found[1]) if found else href


def yahoo_results(root):
    for box in root.all("div", class_="relsrch"):
        head = box.first("div", class_="Title")
        if head:
            url = _yahoo_target(head.first("a"))
            if not url.startswith("https://www.bing.com/aclick?"):
                yield {"title": _text(head.first("h3")), "url": url, "snippet": _text(box.first("div", class_="Text"))}


def baidu_results(root):
    for box in root.all("div", mu=""):
        if box.first("h3"):
            yield {"title": _text(box.first("h3")), "url": box.get("mu"), "snippet": box.text(without=("h3",))}


def startpage_results(root):
    for box in root.all("div", class_="result css"):
        link = next((child for child in box.children if getattr(child, "tag", "") == "a"), None)
        if link and not link.get("href").startswith("https://www.google.com"):
            yield {"title": _text(box.first("h2")), "url": link.get("href"), "snippet": _text(box.first("p"))}


def mojeek_results(root):
    for results in root.all("ul", class_="results"):
        for box in results.all("li"):
            head = box.first("h2")
            link = head.first("a") if head else None
            if link:
                yield {"title": head.text(), "url": link.get("href"), "snippet": _text(box.first("p", class_="s"))}


def yahoo_news_results(root):
    for box in (root.first("div", id="web") or root).all("li"):
        head = box.first("h4")
        if head and head.first("a"):
            yield {
                "title": head.text(),
                "url": _yahoo_target(head.first("a")),
                "date": published(_text(box.first("span", class_="time"))),
                "source": _text(box.first("span", class_="source")).split(" · ")[0],
                "snippet": _text(box.first("p")),
            }


def baidu_news_results(root):
    for box in root.all("div", mu=""):
        head = box.first("h3")
        if head:
            yield {
                "title": head.text(),
                "url": box.get("mu"),
                "date": _text(box.first("span", aria_label="发布于")),
                "source": _text(box.first("span", aria_label="新闻来源")),
                "snippet": _text(box.first("span", aria_label="摘要")),
            }


def published(text):
    """The time an age such as "3 hours ago" names; other texts are kept."""
    found = re.search(r"(\d+)\s*(minute|hour|day|week|month|year)", text)
    if not found:
        return text
    minutes = {"minute": 1, "hour": 60, "day": 1440, "week": 10080, "month": 43200, "year": 525600}[found[2]]
    then = datetime.now(timezone.utc) - timedelta(minutes=int(found[1]) * minutes)
    return then.strftime("%Y-%m-%dT%H:%MZ" if minutes < 1440 else "%Y-%m-%d")


def yahoo(web, query, page):
    params = {"p": query} | ({"b": str((page - 1) * 7 + 1)} if page > 1 else {})
    return yahoo_results(_open(web, "GET", "https://search.yahoo.com/search", params=params))


def baidu(web, query, page):
    return baidu_results(_open(web, "GET", "https://www.baidu.com/s", params={"wd": query, "pn": str((page - 1) * 10)}))


def startpage(web, query, page):
    # Its search form carries a one-time value.
    form = _open(web, "GET", "https://www.startpage.com/").first("input", name="sc")
    data = {
        "query": query, "cat": "web", "t": "device", "sc": form.get("value") if form else "", "lui": "english",
        "language": "english", "abp": "1", "abd": "0", "abe": "0", "qsr": "en_US", "qadf": "moderate", "segment": "organic",
    } | ({"page": str(page)} if page > 1 else {})
    headers = {"Referer": "https://www.startpage.com/"}
    return startpage_results(_open(web, "POST", "https://www.startpage.com/sp/search", data=data, headers=headers))


def mojeek(web, query, page):
    params = {"q": query} | ({"s": str((page - 1) * 10 + 1)} if page > 1 else {})
    return mojeek_results(_open(web, "GET", "https://www.mojeek.com/search", params=params))


def yahoo_news(web, query, period):
    params = {"p": query} | ({"btf": period} if period else {})
    return yahoo_news_results(_open(web, "GET", "https://news.search.yahoo.com/search", params=params))


def baidu_news(web, query, period):
    if period:
        raise NoAnswer("it cannot limit news to a period")
    return baidu_news_results(_open(web, "GET", "https://www.baidu.com/s", params={"tn": "news", "word": query}))


SEARCH = {"yahoo": yahoo, "baidu": baidu, "startpage": startpage, "mojeek": mojeek}
NEWS = {"yahoo-news": yahoo_news, "baidu-news": baidu_news}


def ask(engines, open_web, query, argument, count):
    """The results of the first engine that has any, or why none had."""
    failed = {}
    for name, engine in engines.items():
        try:
            with open_web() as web:
                found = list(engine(web, query, argument))
        except Exception as error:  # one engine refusing is normal; the next one is asked
            failed[name] = f"{error}"[:160] or type(error).__name__
            continue
        kept = {}
        for item in found:
            if re.match("https?://", item["url"]) and item["title"] and len(item["url"]) <= 1000:
                item["title"], item["snippet"] = item["title"][:200], item["snippet"][:300]
                kept.setdefault(item["url"], item)
        if kept:
            return {"engine": name, "results": list(kept.values())[:count], "engines_that_failed": failed}
        failed[name] = f"its answer held no results (page title: {web.title})"
    raise NoAnswer("no search engine answered. " + "; ".join(f"{name}: {why}" for name, why in failed.items()))
