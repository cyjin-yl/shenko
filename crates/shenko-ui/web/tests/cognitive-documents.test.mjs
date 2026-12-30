import test from "node:test";
import assert from "node:assert/strict";
import { build } from "esbuild";

const bundle = await build({
  entryPoints: ["src/cognitive-documents.tsx"], bundle: true, write: false, format: "esm", platform: "browser",
});
const { directory, highlight, fetchDocuments } = await import(
  `data:text/javascript;base64,${Buffer.from(bundle.outputFiles[0].text).toString("base64")}`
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
