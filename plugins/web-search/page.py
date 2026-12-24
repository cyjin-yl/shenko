"""A small HTML tree: enough to find search results and to write a page as Markdown."""

import re
from html.parser import HTMLParser
from urllib.parse import urljoin

VOID = set("area base br col embed hr img input link meta source track wbr".split())
BLOCK = set(
    "address article aside blockquote body br dd div dl dt fieldset figcaption figure footer form "
    "h1 h2 h3 h4 h5 h6 header hr li main nav ol p pre section table tbody thead tr ul".split()
)
UNSEEN = set("title script style noscript template svg iframe select".split())
MAX_DEPTH = 200


class Node:
    def __init__(self, tag, attributes=(), parent=None):
        self.tag, self.parent, self.children = tag, parent, []
        self.attributes = {name: value or "" for name, value in attributes}

    def get(self, name):
        return self.attributes.get(name, "")

    def all(self, *tags, **wanted):
        """Descendants in page order. `wanted` maps an attribute to a part of its value;
        `class_` stands for class and `aria_label` for aria-label."""
        wanted = {name.rstrip("_").replace("_", "-"): value for name, value in wanted.items()}
        for child in self.children:
            if isinstance(child, Node):
                if (not tags or child.tag in tags) and all(
                    value in child.attributes.get(name, "") and name in child.attributes
                    for name, value in wanted.items()
                ):
                    yield child
                yield from child.all(*tags, **wanted)

    def first(self, *tags, **wanted):
        return next(self.all(*tags, **wanted), None)

    def text(self, without=()):
        parts = []

        def walk(node):
            for child in node.children:
                if isinstance(child, str):
                    parts.append(child)
                elif child.tag not in UNSEEN and child.tag not in without:
                    apart = " " if child.tag in BLOCK else ""
                    parts.append(apart)
                    walk(child)
                    parts.append(apart)

        walk(self)
        return " ".join("".join(parts).split())

    def lines(self):
        """The text as it is written, for preformatted parts."""
        return "".join(child if isinstance(child, str) else "\n" if child.tag == "br" else child.lines() for child in self.children)


class _Builder(HTMLParser):
    def __init__(self):
        super().__init__()
        self.root = self.at = Node("")
        self.depth = 0

    def handle_starttag(self, tag, attributes):
        if tag in BLOCK and self.at.tag == "p":
            self.handle_endtag("p")
        if tag in ("li", "tr", "td", "th", "dt", "dd", "option") and self.at.tag == tag:
            self.handle_endtag(tag)
        node = Node(tag, attributes, self.at)
        self.at.children.append(node)
        # Below the limit the tree stays flat, so a page cannot exhaust the stack.
        if tag not in VOID and self.depth < MAX_DEPTH:
            self.at = node
            self.depth += 1

    def handle_startendtag(self, tag, attributes):
        self.at.children.append(Node(tag, attributes, self.at))

    def handle_endtag(self, tag):
        node, up = self.at, 1
        while node and node.tag != tag:
            node, up = node.parent, up + 1
        if node and node.parent:
            self.at = node.parent
            self.depth -= up

    def handle_data(self, data):
        self.at.children.append(data)


def parse(html: str) -> Node:
    builder = _Builder()
    builder.feed(html)
    builder.close()
    return builder.root


def title(root: Node) -> str:
    found = root.first("title")
    return found.text() if found else ""


def markdown(root: Node, base: str) -> str:
    """The visible text of a page, with headings, lists, code and absolute links."""
    parts, code = [], []

    def walk(node):
        for child in node.children:
            if isinstance(child, str):
                parts.append(re.sub(r"[\s\0]+", " ", child))
                continue
            tag = child.tag
            if tag in UNSEEN:
                continue
            if tag == "a" and (label := child.text()):
                target = urljoin(base, child.get("href"))
                linked = child.get("href") and target.startswith("http")
                parts.append(f"[{label}]({target})" if linked else label)
                continue
            if tag == "pre":
                parts.append(f"\n\n\0{len(code)}\0\n\n")
                code.append("```\n" + child.lines().strip("\n") + "\n```")
                continue
            around = "" if tag not in BLOCK else "\n" if tag in ("br", "li", "tr", "div", "dt", "dd") else "\n\n"
            parts.append(around)
            if re.fullmatch("h[1-6]", tag):
                parts.append("#" * int(tag[1]) + " ")
            elif tag == "li":
                parts.append("* ")
            elif tag in ("td", "th"):
                parts.append(" | ")
            walk(child)
            parts.append(around)

    walk(root)
    text = re.sub(r" +", " ", "".join(parts))
    text = re.sub(r"\n{3,}", "\n\n", re.sub(r" ?\n ?", "\n", text)).strip()
    return re.sub(r"\0(\d+)\0", lambda found: code[int(found[1])], text)


def _terms(text):
    """Words, and pairs of characters where a script writes no spaces."""
    found = set(re.findall(r"[a-z0-9][a-z0-9_.+#-]*[a-z0-9+#]|[a-z0-9]", text.lower()))
    for run in re.findall(r"[\u3040-\u30ff\u3400-\u9fff\uac00-\ud7af]+", text):
        found |= {run[at : at + 2] for at in range(max(1, len(run) - 1))}
    return found


def passages(text, query, limit):
    """The parts of a page that say most about the query, in page order, within `limit` characters."""
    wanted = _terms(query)
    pieces, piece = [], ""
    for line in re.sub(r"\]\(https?://[^)\s]*\)", "]", text).split("\n"):
        for start in range(0, len(line), 400):
            if len(piece) + len(line[start : start + 400]) > 400:
                pieces.append(piece)
                piece = ""
            piece += line[start : start + 400] + "\n"
    pieces = [piece.strip() for piece in [*pieces, piece] if piece.strip()]
    held = [wanted & _terms(piece) for piece in pieces]
    rarity = {term: 1 / sum(term in terms for terms in held) for term in wanted if any(term in terms for terms in held)}
    chosen, used = [], 0
    for at in sorted(range(len(pieces)), key=lambda at: -sum(rarity[term] for term in held[at])):
        if not held[at] or used + len(pieces[at]) > limit:
            break
        chosen.append(at)
        used += len(pieces[at])
    return "\n…\n".join(pieces[at] for at in sorted(chosen))
