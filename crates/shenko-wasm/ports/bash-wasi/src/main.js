// Reads one request from stdin, runs its command line and exits with its status.
import "./globals.js";
import * as host from "host";
import * as std from "qjs:std";
import { Bash, InMemoryFs, MountableFs } from "just-bash/browser";
import { RealFs } from "./files.js";
import { delegationHints, toolCommands } from "./tools.js";

// The host stops a run on time, memory and output, so loops need no low count.
const MANY = 1e9;
const limits = {
  maxOutputSize: 8 * 1024 * 1024,
  maxCommandCount: MANY, maxLoopIterations: MANY, maxAwkIterations: MANY, maxSedIterations: MANY,
  maxJqIterations: MANY, maxWorkUnits: MANY, maxTraversalWork: MANY, maxArrayElements: 1e7,
};

function print(file, text, kind) {
  const bytes = kind === "bytes"
    ? Uint8Array.from(text, (letter) => letter.charCodeAt(0)) : host.utf8Encode(text);
  file.write(bytes.buffer, bytes.byteOffset, bytes.length);
  file.flush();
}

const request = JSON.parse(std.in.readAsString());
// A nested WASI preopen is reached through its parent directory's path.
const roots = request.roots.filter((root) =>
  !request.roots.some((other) => other !== root && root.startsWith(`${other}/`)));
const files = new MountableFs({
  base: new InMemoryFs(),
  mounts: roots.map((root) => ({ mountPoint: root, filesystem: new RealFs(root) })),
});
const { commands: tools, runLocalWasm } = toolCommands(request, files);
globalThis.__shenkoRunWasm = runLocalWasm;
const shell = new Bash({
  fs: files,
  cwd: request.cwd,
  env: {
    HOME: request.cwd,
    PATH: `/usr/bin:/bin:${request.cwd}/.local/bin`,
    TMPDIR: "/tmp",
    TZ: "UTC",
  },
  defenseInDepth: false,
  executionLimits: { ...limits, maxExecutionTimeMs: request.timeout_ms },
  customCommands: tools,
});

// Not a top-level await: quickjs-libc sleeps until the next timer between the
// steps of one.
async function run() {
  let status = 1;
  try {
    await files.mkdir("/tmp", { recursive: true });
    const result = await shell.exec(request.command, { rawScript: true });
    status = result.exitCode;
    print(std.out, result.stdout, result.stdoutKind);
    print(std.err, result.stderr, "text");
    if (status === 127 || result.stderr.includes("command not found")) {
      const hints = delegationHints(result.stderr, request.available_via_delegation);
      if (hints) print(std.err, hints, "text");
      print(std.err, `Tool commands here: ${tools.map((tool) => tool.name).join(", ")}. ` +
        "Ordinary commands: run `help`.\n", "text");
    }
  } catch (error) {
    print(std.err, `bash: ${error?.message ?? error}\n`, "text");
  }
  std.exit(status);
}
run();
