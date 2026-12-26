"""Search engines. All of them are asked at the same time and their lists are merged.

Bing web search is left out on purpose: for Chinese queries it returns poisoned results.
Bing News RSS serves news items directly and supports day/week/month intervals.
Wikipedia (MediaWiki Search API) acts as an always-available encyclopedia fallback when
general web engines fail or return sparse hits. Optional owner-configured providers
(SearXNG, Brave Search API, Tavily API) can be added via <data-dir>/search-config.json.
"""

import email.utils
import html
import json
import queue
import re
import socket
import threading
import time
import xml.etree.ElementTree as ET
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import parse_qs, parse_qsl, quote, unquote, urlencode, urlsplit

from page import parse, title


class NoAnswer(Exception):
    """An engine gave no usable result. The text says what it gave instead."""

    def __init__(self, message, *, reason=None, engines_that_failed=None, engine_status=None):
        super().__init__(message)
        self.reason = reason
        self.engines_that_failed = dict(engines_that_failed) if engines_that_failed else {}
        self.engine_status = dict(engine_status) if engine_status else {}


_CAPTCHA_TITLE_PATTERNS = re.compile(
    r"^\s*(?:captcha|验证码|verification)\s*$|安全验证|百度安全验证|人机验证|"
    r"just a moment|attention required!\s*\|\s*cloudflare|^\s*access denied\b|"
    r"robot check|are you a robot|security check",
    re.I,
)
_CAPTCHA_BODY_PATTERNS = re.compile(
    r"anubis_challenge|anubis_version|anomaly-modal|cf-challenge|cf-turnstile|"
    r"challenges\.cloudflare\.com|g-recaptcha|h-captcha|wappass\.baidu\.com|"
    r"安全验证码|百度安全验证|人机验证|verify you are human|bots use duckduckgo|"
    r"unfortunately,\s*bots|attention required!\s*\|\s*cloudflare|antispider",
    re.I,
)
_CJK_RE = re.compile(r"[\u3400-\u9fff]")
_SO360_SKIP_HOSTS = frozenset({"ai.so.com", "image.so.com", "video.so.com", "map.360.cn"})
_WIKI_HEADERS = {"Api-User-Agent": "ShenkoWebSearch/1.3.0"}


def _text(node):
    return node.text() if node else ""


def _strip_query(text, query):
    if not (text and query):
        return text
    cleaned = text
    for needle in dict.fromkeys((query.strip(), html.escape(query.strip(), quote=True))):
        if needle:
            cleaned = re.sub(re.escape(needle), "", cleaned, flags=re.I)
    return cleaned


def _block_reason(status, page_title, body="", query=""):
    cleaned_title = _strip_query(page_title, query)
    cleaned_body = _strip_query(body[:8192], query)
    is_captcha = status == 202 or bool(
        _CAPTCHA_TITLE_PATTERNS.search(cleaned_title) or _CAPTCHA_BODY_PATTERNS.search(cleaned_body)
    )
    if status == 403 and is_captcha:
        return f"http_403, captcha_blocked (page title: {page_title})", "captcha_blocked"
    if status == 403:
        return f"http_403 (page title: {page_title})", "http_403"
    if is_captcha:
        detail = f"HTTP {status}, page title: {page_title}" if status != 200 else f"page title: {page_title}"
        return f"captcha_blocked ({detail})", "captcha_blocked"
    if status != 200:
        return f"HTTP {status}, page title: {page_title}", None
    return None, None


def _open(web, method, url, **options):
    reply = web.request(method, url, **options)
    root = parse(reply.text)
    web.title = title(root)[:60] or "no title"
    web.body_head = reply.text[:8192]
    if reply.status != 200:
        message, reason = _block_reason(reply.status, web.title, web.body_head)
        raise NoAnswer(message, reason=reason)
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
        # Baidu's own widgets carry an address that leads nowhere.
        if box.first("h3") and "//nourl." not in box.get("mu"):
            yield {"title": _text(box.first("h3")), "url": box.get("mu"), "snippet": box.text(without=("h3",))}


def _so360_usable_url(url):
    if not re.match(r"https?://", url):
        return False
    parts = urlsplit(url)
    host = (parts.hostname or "").lower()
    if host in _SO360_SKIP_HOSTS:
        return False
    if host in ("www.so.com", "so.com") and parts.path.startswith(("/link", "/s")):
        return False
    if host in ("wenku.so.com", "tv.360kan.com") and parts.path.startswith("/s"):
        return False
    return True


def so360_results(root):
    for box in root.all("li", class_="res-list"):
        head = box.first("h3")
        link = head.first("a") if head else None
        if not link:
            continue
        url = (link.get("data-mdurl") or link.get("href") or "").strip()
        if not _so360_usable_url(url):
            continue
        snippet = _text(box.first("span", data_result_summary="")) or _text(box.first("p", class_="res-desc"))
        yield {"title": _text(head), "url": url, "snippet": snippet}


def _ddg_target(href):
    if not href:
        return ""
    if href.startswith("//"):
        href = "https:" + href
    parts = urlsplit(href)
    if parts.hostname and parts.hostname.endswith("duckduckgo.com") and parts.path.startswith("/l/"):
        real = parse_qs(parts.query).get("uddg")
        return real[0] if real and real[0] else ""
    return href


def duckduckgo_results(root):
    for box in root.all("div", class_="result"):
        classes = box.get("class").split()
        if "result" not in classes or "result--ad" in classes:
            continue
        link = box.first("a", class_="result__a")
        if not link:
            continue
        url = _ddg_target(link.get("href"))
        if not url:
            continue
        snippet = _text(box.first("a", class_="result__snippet")) or _text(box.first("div", class_="result__snippet"))
        yield {"title": _text(link), "url": url, "snippet": snippet}


def wikipedia_results(json_text, lang):
    try:
        data = json.loads(json_text)
    except ValueError as error:
        raise NoAnswer(f"invalid Wikipedia JSON: {error}") from error
    for item in data.get("query", {}).get("search", []):
        page_title = str(item.get("title") or "").strip()
        if not page_title:
            continue
        slug = quote(page_title.replace(" ", "_"), safe="/:@!$&()*+,;=")
        snippet_html = str(item.get("snippet") or "")
        snippet = parse(snippet_html).text() if snippet_html else ""
        yield {
            "title": page_title,
            "url": f"https://{lang}.wikipedia.org/wiki/{slug}",
            "snippet": snippet,
        }


def searxng_results(json_text):
    try:
        data = json.loads(json_text)
    except ValueError as error:
        raise NoAnswer(f"invalid SearXNG JSON: {error}") from error
    for item in data.get("results", []):
        if isinstance(item, dict):
            yield {
                "title": str(item.get("title") or "").strip(),
                "url": str(item.get("url") or "").strip(),
                "snippet": str(item.get("content") or "").strip(),
            }


def brave_api_results(json_text):
    try:
        data = json.loads(json_text)
    except ValueError as error:
        raise NoAnswer(f"invalid Brave Search JSON: {error}") from error
    for item in data.get("web", {}).get("results", []):
        if isinstance(item, dict):
            yield {
                "title": str(item.get("title") or "").strip(),
                "url": str(item.get("url") or "").strip(),
                "snippet": str(item.get("description") or "").strip(),
            }


def tavily_api_results(json_text):
    try:
        data = json.loads(json_text)
    except ValueError as error:
        raise NoAnswer(f"invalid Tavily JSON: {error}") from error
    for item in data.get("results", []):
        if isinstance(item, dict):
            yield {
                "title": str(item.get("title") or "").strip(),
                "url": str(item.get("url") or "").strip(),
                "snippet": str(item.get("content") or "").strip(),
            }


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


def so360(web, query, page):
    params = {"q": query} | ({"pn": str(page)} if page > 1 else {})
    headers = {"Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8"}
    return so360_results(_open(web, "GET", "https://www.so.com/s", params=params, headers=headers))


def yahoo(web, query, page):
    params = {"p": query} | ({"b": str((page - 1) * 7 + 1)} if page > 1 else {})
    return yahoo_results(_open(web, "GET", "https://search.yahoo.com/search", params=params))


def baidu(web, query, page):
    headers = {"Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8"}
    return baidu_results(_open(web, "GET", "https://www.baidu.com/s", params={"wd": query, "pn": str((page - 1) * 10)}, headers=headers))


def duckduckgo(web, query, page):
    if page > 1:
        raise NoAnswer("only page 1 is supported")
    return duckduckgo_results(_open(web, "POST", "https://html.duckduckgo.com/html/", data={"q": query}))


def _wikipedia_lang(web, query, page, lang):
    params = {
        "action": "query",
        "list": "search",
        "srsearch": query,
        "format": "json",
        "utf8": "1",
        "srlimit": "10",
        "sroffset": str((page - 1) * 10),
    }
    reply = web.request("GET", f"https://{lang}.wikipedia.org/w/api.php", params=params, headers=_WIKI_HEADERS)
    web.title = f"wikipedia-{lang}"
    web.body_head = reply.text[:8192]
    if reply.status != 200:
        message, reason = _block_reason(reply.status, web.title, web.body_head)
        raise NoAnswer(message, reason=reason)
    return list(wikipedia_results(reply.text, lang))


def wikipedia(web, query, page):
    primary = "zh" if _CJK_RE.search(query) else "en"
    items = _wikipedia_lang(web, query, page, primary)
    if not items and primary == "zh" and page == 1 and re.search(r"[A-Za-z]{2,}", query):
        items = _wikipedia_lang(web, query, page, "en")
    return items


def _open_json(web, label, method, url, **options):
    reply = web.request(method, url, **options)
    web.title = label
    web.body_head = reply.text[:8192]
    if reply.status != 200:
        if reply.status == 403:
            raise NoAnswer(f"http_403 ({label})", reason="http_403")
        raise NoAnswer(f"HTTP {reply.status} ({label})")
    return reply.text


def searxng(web, query, page, base_url):
    text = _open_json(
        web,
        "searxng",
        "GET",
        f"{base_url.rstrip('/')}/search",
        params={"q": query, "format": "json", "pageno": str(page)},
        headers={"Accept": "application/json"},
    )
    return searxng_results(text)


def brave_api(web, query, page, api_key):
    text = _open_json(
        web,
        "brave-api",
        "GET",
        "https://api.search.brave.com/res/v1/web/search",
        params={"q": query, "count": "10", "offset": str(page - 1)},
        headers={"X-Subscription-Token": api_key, "Accept": "application/json"},
    )
    return brave_api_results(text)


def tavily_api(web, query, page, api_key):
    if page > 1:
        raise NoAnswer("only page 1 is supported")
    text = _open_json(
        web,
        "tavily-api",
        "POST",
        "https://api.tavily.com/search",
        json={"query": query, "max_results": 10},
        headers={"Authorization": f"Bearer {api_key}", "Accept": "application/json"},
    )
    return tavily_api_results(text)


def load_configured_engines(data_dir):
    """Return optional owner-configured search engines from <data-dir>/search-config.json."""
    if not data_dir:
        return {}
    config_path = Path(data_dir) / "search-config.json"
    if not config_path.is_file():
        return {}
    try:
        raw = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(raw, dict):
        return {}
    configured = {}
    searxng_url = str(raw.get("searxng_url") or "").strip().rstrip("/")
    if re.match(r"https?://[^/]+", searxng_url):
        configured["searxng"] = lambda web, query, page, base=searxng_url: searxng(web, query, page, base)
    brave_key = str(raw.get("brave_api_key") or "").strip()
    if brave_key:
        configured["brave"] = lambda web, query, page, key=brave_key: brave_api(web, query, page, key)
    tavily_key = str(raw.get("tavily_api_key") or "").strip()
    if tavily_key:
        configured["tavily"] = lambda web, query, page, key=tavily_key: tavily_api(web, query, page, key)
    return configured


def _bing_news_target(link):
    """Bing News RSS links wrap the publisher URL in a `url=` query parameter."""
    real = parse_qs(urlsplit(link).query).get("url")
    return real[0] if real and real[0] else link


def bing_news_results(xml_text):
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as error:
        raise NoAnswer(f"invalid news feed XML: {error}") from error
    for item in root.findall(".//item"):
        title_text = (item.findtext("title") or "").strip()
        link = _bing_news_target((item.findtext("link") or "").strip())
        if not (title_text and link):
            continue
        pub_raw = (item.findtext("pubDate") or "").strip()
        date_text = pub_raw
        if pub_raw:
            try:
                parsed = email.utils.parsedate_to_datetime(pub_raw)
                if parsed.tzinfo is None:
                    parsed = parsed.replace(tzinfo=timezone.utc)
                date_text = parsed.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%MZ")
            except (TypeError, ValueError):
                date_text = pub_raw
        source = next((child.text.strip() for child in item if child.tag.endswith("Source") and child.text), "")
        description = (item.findtext("description") or "").strip()
        snippet = parse(description).text() if description else ""
        yield {
            "title": title_text,
            "url": link,
            "date": date_text,
            "source": source,
            "snippet": snippet,
        }


PERIOD_DAYS = {"d": 1, "w": 7, "m": 30}
BING_NEWS_INTERVAL = {"d": "7", "w": "8", "m": "9"}
_CST = timezone(timedelta(hours=8))


def _baidu_published_at(text, now=None):
    """Best-effort UTC timestamp for a Baidu News Chinese date string, or None."""
    now = now or datetime.now(timezone.utc)
    local_now = now.astimezone(_CST)
    text = text.strip()
    if not text:
        return None
    if found := re.search(r"(\d+)\s*(分钟|小时|天)前", text):
        amount, unit = int(found[1]), found[2]
        minutes = {"分钟": 1, "小时": 60, "天": 1440}[unit]
        return now - timedelta(minutes=amount * minutes)
    if text.startswith(("刚刚", "今天")):
        return now
    if text.startswith("昨天"):
        return (local_now - timedelta(days=1)).astimezone(timezone.utc)
    if text.startswith("前天"):
        return (local_now - timedelta(days=2)).astimezone(timezone.utc)
    if found := re.search(r"(\d{4})\s*[年\-/.]\s*(\d{1,2})\s*[月\-/.]\s*(\d{1,2})", text):
        try:
            dt = datetime(int(found[1]), int(found[2]), int(found[3]), 12, 0, tzinfo=_CST)
            return dt.astimezone(timezone.utc)
        except ValueError:
            return None
    if found := re.search(r"(\d{1,2})\s*月\s*(\d{1,2})\s*日", text):
        try:
            year = local_now.year
            dt = datetime(year, int(found[1]), int(found[2]), 12, 0, tzinfo=_CST)
            if dt > local_now + timedelta(days=2):
                dt = dt.replace(year=year - 1)
            return dt.astimezone(timezone.utc)
        except ValueError:
            return None
    return None


def yahoo_news(web, query, period):
    params = {"p": query} | ({"btf": period} if period else {})
    return yahoo_news_results(_open(web, "GET", "https://news.search.yahoo.com/search", params=params))


def baidu_news(web, query, period):
    params = {"tn": "news", "word": query}
    now = datetime.now(timezone.utc)
    cutoff = None
    if period:
        days = PERIOD_DAYS[period]
        start = int((now - timedelta(days=days)).timestamp())
        params |= {"gpc": f"stf={start},{int(now.timestamp())}|stftype=1", "tfflag": "1"}
        cutoff = now - timedelta(days=days, hours=12)
    items = baidu_news_results(_open(web, "GET", "https://www.baidu.com/s", params=params))
    if cutoff is None:
        return items
    filtered = []
    for item in items:
        when = _baidu_published_at(item.get("date", ""), now=now)
        if when is None or when >= cutoff:
            filtered.append(item)
    return filtered


def bing_news(web, query, period):
    params = {"q": query, "format": "rss"}
    if period:
        params["qft"] = f'interval="{BING_NEWS_INTERVAL[period]}"'
    reply = web.request("GET", "https://www.bing.com/news/search", params=params)
    web.title = "bing-news-rss"
    web.body_head = reply.text[:8192]
    if reply.status != 200:
        message, reason = _block_reason(reply.status, web.title, web.body_head)
        raise NoAnswer(message, reason=reason)
    return bing_news_results(reply.text)


def searxng_world(web, query, page):
    text = _open_json(
        web,
        "searxng-world",
        "GET",
        "https://searxng.world/search",
        params={"q": query, "format": "json", "pageno": str(page)},
        headers={"Accept": "application/json"},
    )
    return searxng_results(text)


SEARCH = {
    "yahoo": yahoo,
    "so360": so360,
    "baidu": baidu,
    "duckduckgo": duckduckgo,
    "searxng-world": searxng_world,
}
# DuckDuckGo gives broad, high-quality results where its network is reachable, so rank it higher when healthy.
ENGINE_WEIGHTS = {"duckduckgo": 1.25}
SEARCH_FALLBACK = {"wikipedia": wikipedia}
NEWS = {"bing-news": bing_news, "baidu-news": baidu_news, "yahoo-news": yahoo_news}


# How long the other engines still have once one has answered, and all of them together.
MORE_SECONDS = 6
ALL_SECONDS = 40
FALLBACK_SECONDS = 12
# A result far down one list still counts when others name it too.
RANK_OFFSET = 10


def same_page(url):
    """What two engines' addresses of one page have in common."""
    parts = urlsplit(url)
    host = (parts.hostname or "").removeprefix("www.")
    query = [pair for pair in parse_qsl(parts.query, keep_blank_values=True) if not re.match("utm_|guc|fbclid|gclid|spm$", pair[0])]
    return host, parts.path.rstrip("/"), urlencode(sorted(query))


_TIMEOUT_TEXT = re.compile(r"timed?\s*out|timeout", re.I)


def _timeout_failure(error, message):
    """Whether an engine failure should be reported as a request timeout."""
    seen = set()
    current = error
    while current is not None and id(current) not in seen:
        seen.add(id(current))
        if isinstance(current, (TimeoutError, socket.timeout)):
            return True
        if _TIMEOUT_TEXT.search(f"{current}"):
            return True
        current = getattr(current, "__cause__", None) or getattr(current, "__context__", None)
    return bool(_TIMEOUT_TEXT.search(message))


def _asked(name, engine, open_web, query, argument, answers):
    web = None
    try:
        with open_web() as web:
            found = [
                item | {"title": item["title"][:200], "snippet": item["snippet"][:300]}
                for item in engine(web, query, argument)
                if re.match("https?://", item["url"]) and item["title"] and len(item["url"]) <= 1000
            ]
        if found:
            answers.put((name, found, None, None))
        else:
            page_title = getattr(web, "title", "") or "no title"
            body_head = getattr(web, "body_head", "") or ""
            blocked, block_reason = _block_reason(200, page_title, body_head, query=query)
            why = blocked or f"its answer held no results (page title: {page_title})"
            answers.put((name, [], why, block_reason))
    except Exception as error:  # one engine refusing is normal; the others are asked too
        why = f"{error}"[:160] or type(error).__name__
        reason = getattr(error, "reason", None) or ("timeout" if _timeout_failure(error, why) else None)
        answers.put((name, [], why, reason))


def _engine_status_entry(found, why, reason=None):
    if why is None:
        return {"status": "ok", "hits": len(found), "detail": ""}
    if why == "it had not answered in time" or reason == "timeout":
        status = "timeout"
    elif reason == "captcha_blocked" or "captcha_blocked" in why:
        status = "captcha_blocked"
    elif reason == "http_403" or "http_403" in why:
        status = "http_403"
    elif "its answer held no results" in why:
        status = "no_results"
    else:
        status = "error"
    return {"status": status, "hits": len(found), "detail": why}


def _collect(engines, open_web, query, argument, total_seconds, more_seconds):
    answers, waiting = queue.Queue(), dict.fromkeys(engines)
    for name, engine in engines.items():
        threading.Thread(target=_asked, args=(name, engine, open_web, query, argument, answers), daemon=True).start()
    lists, failed, status = {}, {}, {}
    until = time.monotonic() + total_seconds
    while waiting:
        try:
            name, found, why, reason = answers.get(timeout=max(0, until - time.monotonic()))
        except queue.Empty:
            break
        del waiting[name]
        status[name] = _engine_status_entry(found, why, reason)
        if why:
            failed[name] = why
            continue
        if not lists:
            until = min(until, time.monotonic() + more_seconds)
        lists[name] = found
    for name in waiting:
        failed[name] = "it had not answered in time"
        status[name] = _engine_status_entry([], failed[name], "timeout")
    ordered_failed = {name: failed[name] for name in engines if name in failed}
    ordered_status = {name: status[name] for name in engines if name in status}
    return lists, ordered_failed, ordered_status


def _merge_into(merged, names, lists, weight=1.0, weights=None):
    for name in names:
        ranked = {}
        for item in lists.get(name, []):
            ranked.setdefault(same_page(item["url"]), item)
        engine_weight = (weights or {}).get(name, weight)
        for rank, (page_key, item) in enumerate(ranked.items()):
            kept = merged.setdefault(page_key, item | {"engines": [], "score": 0.0})
            if name not in kept["engines"]:
                kept["engines"].append(name)
            kept["score"] += engine_weight / (RANK_OFFSET + rank)
            if len(item["snippet"]) > len(kept["snippet"]):
                kept["snippet"] = item["snippet"]


def ask(engines, open_web, query, argument, count, *, fallback=None):
    """One list from every engine that answers in time, best first, or why none did."""
    lists, failed, status = _collect(engines, open_web, query, argument, ALL_SECONDS, MORE_SECONDS)
    merged = {}
    _merge_into(merged, engines, lists, weights=ENGINE_WEIGHTS)

    if fallback and (not merged or len(merged) < min(count, 3)):
        fb_lists, fb_failed, fb_status = _collect(fallback, open_web, query, argument, FALLBACK_SECONDS, MORE_SECONDS)
        failed |= fb_failed
        status |= fb_status
        _merge_into(merged, fallback, fb_lists, weight=0.25)

    if not merged:
        summary = "; ".join(f"{name}: {why}" for name, why in failed.items())
        primary_reasons = [failed[name] for name in engines if name in failed]
        all_blocked = bool(primary_reasons) and all(
            "captcha_blocked" in why or "http_403" in why for why in primary_reasons
        )
        if all_blocked:
            has_captcha = any("captcha_blocked" in why for why in primary_reasons)
            reason = "captcha_blocked" if has_captcha else "http_403"
            prefix = "captcha_blocked" if has_captcha else "http_403 (captcha_blocked / access denied)"
            raise NoAnswer(
                f"{prefix}: all search engines rejected the request ({summary}). "
                "The browser tool (Camoufox) or direct web.read on a known URL remains available as an alternative.",
                reason=reason,
                engines_that_failed=failed,
                engine_status=status,
            )
        raise NoAnswer(
            f"{summary}. No search engine answered this tool. "
            "Other terms, the browser tool (Camoufox), or direct web.read on a known URL may still work.",
            engines_that_failed=failed,
            engine_status=status,
        )

    best = sorted(merged.values(), key=lambda item: -item.pop("score"))
    return {"results": best[:count], "engines_that_failed": failed, "engine_status": status}
