import test from "node:test";
import assert from "node:assert/strict";
import { build } from "esbuild";

const [docBundle, mdBundle] = await Promise.all([
  build({ entryPoints: ["src/cognitive-documents.tsx"], bundle: true, write: false, format: "esm", platform: "browser" }),
  build({ entryPoints: ["src/markdown.tsx"], bundle: true, write: false, format: "esm", platform: "browser" }),
]);
const { directory, highlight, fetchDocuments, chooseCompareBase, resolveDocumentLink, mergeRevisionPages, createNavigationGuard, readerInstanceKey, clearCancelledExtra } = await import(
  `data:text/javascript;base64,${Buffer.from(docBundle.outputFiles[0].text).toString("base64")}`
);
const { inlineText } = await import(
  `data:text/javascript;base64,${Buffer.from(mdBundle.outputFiles[0].text).toString("base64")}`
);

test("document directories preserve duplicate retired filenames and Chinese hit positions", () => {
  const entries = ["MEMORY.md", "主题/今日.md", "主题/今日.md", "主题/日志/记录.md", "主题二/今日.md"].map((path, i) => ({ path, document_id: String(i) }));
  assert.deepEqual(directory(entries, ""), { folders: ["主题/", "主题二/"], files: entries.slice(0, 1) });
  assert.deepEqual(directory(entries, "主题/"), { folders: ["日志/"], files: entries.slice(1, 3) });
  assert.deepEqual(highlight("🌿在这里找到旧记忆。", "旧记忆"), ["🌿在这里找到", "旧记忆", "。"]);
  assert.deepEqual(highlight("İ上文Alpha[%]末尾", "alpha[%]"), ["İ上文", "Alpha[%]", "末尾"]);
  assert.deepEqual(highlight("没有字面匹配", "缺失"), ["没有字面匹配", "", ""]);
});

test("the document reader uses only GET, preserves truncation, and distinguishes failed and absent projections", async context => {
  let status = 200;
  let answer = { available: true, entries: [], truncated: true, total: 42 };
  const calls = [];
  context.mock.method(globalThis, "fetch", async (url, options) => {
    const request = new Request(new URL(url, "https://example.org"), options);
    calls.push(request);
    return Response.json(answer, { status });
  });
  assert.deepEqual(await fetchDocuments("tree", "limit=1"), answer);
  const params = new URLSearchParams({ q: "中文 & ?", include_retired: "true" });
  assert.deepEqual(await fetchDocuments("search", params.toString()), answer);
  assert.equal(new URL(calls[1].url).searchParams.get("q"), "中文 & ?");
  answer = { available: false };
  await assert.rejects(fetchDocuments("read", "path=MEMORY.md"));
  answer = { available: true };
  await assert.rejects(fetchDocuments("revisions", "document_id=missing"));
  status = 503;
  await assert.rejects(fetchDocuments("diff", "from=1&to=2"), /503/);
  assert.deepEqual(calls.map(request => new URL(request.url).pathname), ["", "/search", "/read", "/revisions", "/diff"].map(s => `/api/memory/documents${s}`));
  assert.ok(calls.every(request => request.method === "GET" && request.cache === "no-store"));
});

test("compare base avoids self-diff, relative links open published targets, and offset pagination reaches truncated entries", async context => {
  const two = [{ revision: 1 }, { revision: 2 }];
  assert.equal(chooseCompareBase(two, 1), 2);
  assert.equal(chooseCompareBase(two, 2), 1);
  assert.equal(chooseCompareBase(two, 1, 1), 2);
  assert.equal(chooseCompareBase([{ revision: 1 }, { revision: 2 }, { revision: 3 }], 2, 2), 1);
  assert.equal(chooseCompareBase([{ revision: 1 }, { revision: 2 }, { revision: 3 }], 1, 3), 3);

  assert.equal(resolveDocumentLink("MEMORY.md", "projects/proto-ui.md"), "projects/proto-ui.md");
  assert.equal(resolveDocumentLink("projects/proto-ui.md", "../MEMORY.md#top"), "MEMORY.md");
  assert.equal(resolveDocumentLink("projects/proto-ui.md", "./sub%20note.md?x=1"), "projects/sub note.md");
  assert.equal(resolveDocumentLink("MEMORY.md", "../outside.md"), null);
  assert.equal(resolveDocumentLink("MEMORY.md", "https://example.org/x"), null);
  assert.equal(resolveDocumentLink("MEMORY.md", "javascript:alert(1)"), null);
  assert.equal(resolveDocumentLink("MEMORY.md", "/api/memory/documents"), null);

  const opened = [];
  const nodes = inlineText(
    "Read [Topic](projects/proto-ui.md) and [Site](https://example.org) and [Bad](../outside.md)",
    { resolve: href => resolveDocumentLink("MEMORY.md", href), open: target => opened.push(target) },
  );
  const linkButton = nodes.find(node => node && typeof node === "object" && node.type === "button");
  assert.ok(linkButton, "expected relative document link to render as an interactive button");
  linkButton.props.onClick();
  assert.deepEqual(opened, ["projects/proto-ui.md"]);
  const external = nodes.find(node => node && typeof node === "object" && node.type === "a");
  assert.equal(external?.props?.href, "https://example.org");
  assert.ok(nodes.some(node => node && typeof node === "object" && node.props?.children === "[Bad](../outside.md)"));

  const urls = [];
  context.mock.method(globalThis, "fetch", async url => {
    urls.push(String(url));
    if (String(url).includes("offset=200")) {
      return Response.json({ available: true, entries: [{ document_id: "d201", path: "notes/doc-201.md", revision: 1 }], truncated: false, total: 201 });
    }
    return Response.json({ available: true, document: { document_id: "d201", path: "notes/doc-201.md", revision: 1, body: "# 201", source_refs: [] } });
  });
  const page2 = await fetchDocuments("tree", "include_retired=false&offset=200&limit=200");
  assert.equal(page2.entries[0].path, "notes/doc-201.md");
  const direct = await fetchDocuments("read", "path=projects%2Fproto-ui.md");
  assert.equal(direct.document.body, "# 201");
  assert.ok(urls[0].includes("offset=200"));
  assert.ok(urls[1].includes("/api/memory/documents/read?path=projects%2Fproto-ui.md"));

  // Revision pagination merges older pages in ascending revision order without duplicates.
  const merged = mergeRevisionPages(
    [{ revision: 201 }, { revision: 202 }],
    [{ revision: 1 }, { revision: 2 }, { revision: 201 }],
  );
  assert.deepEqual(merged.map(v => v.revision), [1, 2, 201, 202]);

  // Newer navigation invalidates and aborts earlier in-flight path reads.
  const guard = createNavigationGuard();
  const first = guard.next();
  assert.equal(guard.isCurrent(first.token), true);
  assert.equal(first.signal.aborted, false);
  const second = guard.next();
  assert.equal(guard.isCurrent(first.token), false);
  assert.equal(first.signal.aborted, true);
  assert.equal(guard.isCurrent(second.token), true);
  guard.cancel();
  assert.equal(guard.isCurrent(second.token), false);
  assert.equal(second.signal.aborted, true);
  assert.notEqual(
    readerInstanceKey({ document_id: "doc-1", revision: 2 }, 1),
    readerInstanceKey({ document_id: "doc-1", revision: 3 }, 2),
  );
  assert.notEqual(
    readerInstanceKey({ document_id: "doc-1", revision: 2 }, 1),
    readerInstanceKey({ document_id: "doc-1", revision: 2 }, 2),
  );
  // Cancelling a listing clears its in-flight pagination state without clobbering a newer listing key.
  assert.equal(clearCancelledExtra({ key: "tree:false::0", loading: true }, "tree:false::0"), undefined);
  assert.deepEqual(
    clearCancelledExtra({ key: "tree:true::0", loading: true }, "tree:false::0"),
    { key: "tree:true::0", loading: true },
  );
  assert.equal(clearCancelledExtra(undefined, "tree:false::0"), undefined);
});
