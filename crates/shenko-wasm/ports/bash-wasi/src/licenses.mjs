// Print the licences of the sources of bash.wasm. just-bash ships its own
// dependencies already bundled, so every package it installs is listed.
//   node licenses.mjs <work-dir with package-lock.json and node_modules> <quickjs-source>
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

const [work, quickjs] = process.argv.slice(2);
function print(title, dir) {
  const files = readdirSync(dir).filter((name) => /^(licen[cs]e|notice|copying)/i.test(name)).sort();
  console.log(`==== ${title}`);
  for (const file of files) console.log(readFileSync(join(dir, file), "utf8").trim() + "\n");
  if (!files.length) console.log("(the package states its licence only in package.json)\n");
}
const { packages } = JSON.parse(readFileSync(join(work, "package-lock.json"), "utf8"));
for (const [path, entry] of Object.entries(packages).sort(([a], [b]) => (a < b ? -1 : 1))) {
  if (!path || entry.dev || entry.optional) continue;
  print(`${path.slice(path.lastIndexOf("node_modules/") + 13)} ${entry.version} (${entry.license})`, join(work, path));
}
print("QuickJS-NG (MIT)", quickjs);
console.log("==== wasi-libc from wasi-sdk 34 (Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT)");
console.log("https://github.com/WebAssembly/wasi-libc");
