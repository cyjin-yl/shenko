// Shell commands for the tools the host offers. Every call is one JSON line to
// the host and one JSON line back; the host checks the grant and records it.
import * as host from "host";
import * as os from "qjs:os";
import * as std from "qjs:std";
import { defineCommand } from "just-bash/browser";
import { latin1 } from "./globals.js";

const ok = (stdout) => ({ stdout, stderr: "", exitCode: 0 });
const failed = (stderr, exitCode = 1) => ({ stdout: "", stderr: `${stderr}\n`, exitCode });
const LOCAL_BIN_PREFIX = "/home/.local/bin/";

class UsageError extends Error {}

function connectStream() {
  const fd = Number(std.getenv("SHENKO_HOST_STREAM"));
  let sequence = 0;
  let rest = new Uint8Array(0);
  return function send(payload) {
    const id = ++sequence;
    const line = host.utf8Encode(`${JSON.stringify({ id, ...payload })}\n`);
    for (let at = 0; at < line.length;) {
      const sent = os.write(fd, line.buffer, at, line.length - at);
      if (sent <= 0) throw new Error("the host closed the tool stream");
      at += sent;
    }
    const chunks = [rest];
    for (;;) {
      const last = chunks[chunks.length - 1];
      const end = last.indexOf(10);
      if (end >= 0) {
        rest = last.slice(end + 1);
        chunks[chunks.length - 1] = last.subarray(0, end);
        break;
      }
      const buffer = new Uint8Array(65536);
      const got = os.read(fd, buffer.buffer, 0, buffer.length);
      if (got <= 0) throw new Error("the host closed the tool stream");
      chunks.push(buffer.subarray(0, got));
    }
    const whole = new Uint8Array(chunks.reduce((size, chunk) => size + chunk.length, 0));
    let at = 0;
    for (const chunk of chunks) { whole.set(chunk, at); at += chunk.length; }
    const answer = JSON.parse(host.utf8Decode(whole));
    if (answer.id !== id) throw new Error("the host answered another call");
    return answer;
  };
}

function stdinToBytes(stdin) {
  if (!stdin) return new Uint8Array(0);
  for (let i = 0; i < stdin.length; i++) {
    if (stdin.charCodeAt(i) > 255) return host.utf8Encode(stdin);
  }
  return Uint8Array.from(stdin, (ch) => ch.charCodeAt(0));
}

function base64ToBytes(encoded) {
  if (!encoded) return new Uint8Array(0);
  return Uint8Array.from(atob(encoded), (ch) => ch.charCodeAt(0));
}

function createLocalWasmRunner(send) {
  return async function runLocalWasm(ctx, path, args, stdin) {
    if (!path.startsWith(LOCAL_BIN_PREFIX)) return null;
    const name = path.slice(LOCAL_BIN_PREFIX.length);
    if (!name || name.includes("/") || name === "." || name === "..") return null;
    let bytes;
    try {
      bytes = await ctx.fs.readFileBuffer(path);
    } catch {
      return null;
    }
    // Only intercept WebAssembly binaries (\0asm); plain scripts run as bash.
    if (bytes.length < 4 || bytes[0] !== 0x00 || bytes[1] !== 0x61 || bytes[2] !== 0x73 || bytes[3] !== 0x6d) {
      return null;
    }
    const stdinBytes = stdinToBytes(stdin);
    const stdin_b64 = stdinBytes.length ? btoa(latin1(stdinBytes)) : "";
    const answer = send({ wasm_bin: name, args, stdin_b64 });
    const result = answer.result ?? {};
    const stdout = result.stdout_b64 ? atob(result.stdout_b64) : "";
    let stderr = result.stderr_b64 ? host.utf8Decode(base64ToBytes(result.stderr_b64)) : "";
    if (result.stdout_truncated) stderr += `${name}: stdout exceeded capture limit and was truncated\n`;
    if (result.stderr_truncated) stderr += `${name}: stderr exceeded capture limit and was truncated\n`;
    if (answer.outcome !== "succeeded") {
      const reason = result.reason ?? explain(answer);
      stderr += `${name}: ${reason}\n`;
      return { stdout, stderr, exitCode: result.exit_code ?? 126, stdoutKind: "bytes" };
    }
    if (result.timed_out && !stderr) {
      stderr += `${name}: stopped at time limit\n`;
    }
    return { stdout, stderr, exitCode: result.exit_code ?? 0, stdoutKind: "bytes" };
  };
}

function explain({ outcome, result }) {
  const body = unwrap(result);
  const said = [body?.reason ?? body?.error, body?.detail].filter(Boolean)
    .map((part) => typeof part === "string" ? part : JSON.stringify(part)).join(": ");
  const detail = said || (body == null ? "" : text(body).trim());
  const note = outcome === "unknown"
    ? "outcome unknown: the call may have taken effect, so check before repeating it" : outcome;
  return detail ? `${note}: ${detail}` : note;
}

// Recorded tools wrap what they saw with receipts. The shell shows what they saw.
const unwrap = (result) => result?.source_receipt && "observation" in result ? result.observation : result;

function text(result) {
  const body = unwrap(result);
  if (body == null) return "";
  const parts = body.content ?? body.result?.content;
  const shown = typeof body === "string" ? body
    : Array.isArray(parts) && parts.every((part) => part?.type === "text")
      ? parts.map((part) => part.text).join("\n")
      : JSON.stringify(body, null, 2);
  return shown.endsWith("\n") ? shown : `${shown}\n`;
}

function schemaVariant(schema) {
  if (!schema) return { type: "string" };
  if (schema.type) {
    const type = [].concat(schema.type).find((one) => one !== "null") ?? "string";
    return { ...schema, type };
  }
  const branches = schema.anyOf ?? schema.oneOf;
  if (Array.isArray(branches)) {
    const branch = branches.find((one) => one && one.type !== "null");
    if (branch) return schemaVariant(branch);
  }
  return { ...schema, type: "string" };
}

function convert(name, value, schema) {
  const resolved = schemaVariant(schema);
  const type = resolved.type;
  if (type === "integer" || type === "number") {
    const number = Number(value);
    if (value === "" || Number.isNaN(number)) throw new UsageError(`--${name} needs a number`);
    return number;
  }
  if (type === "boolean") {
    if (value !== "true" && value !== "false") throw new UsageError(`--${name} needs true or false`);
    return value === "true";
  }
  if (type === "array" || type === "object") {
    try {
      return JSON.parse(value);
    } catch {
      if (type === "array") return value.split(",").map((item) => convert(name, item, resolved.items));
      throw new UsageError(`--${name} needs JSON`);
    }
  }
  return value;
}

// Turns `name a b --flag value` and piped input into the tool's JSON input.
function readArguments(command, args, ctx) {
  const properties = command.input_schema?.properties ?? {};
  const known = new Map(Object.keys(properties).map((name) => [name.replaceAll("_", "-"), name]));
  const input = {};
  const words = [];
  for (let at = 0; at < args.length; at++) {
    if (args[at] === "--") { words.push(...args.slice(at + 1)); break; }
    if (!args[at].startsWith("--")) { words.push(args[at]); continue; }
    const [, flag, , inline] = /^--([^=]*)(=([\s\S]*))?$/.exec(args[at]);
    const name = known.get(flag.replaceAll("_", "-"));
    if (!name) throw new UsageError(`unknown option --${flag}`);
    let value = inline;
    if (value === undefined) {
      const next = args[at + 1];
      if (schemaVariant(properties[name]).type === "boolean" && next !== "true" && next !== "false") value = "true";
      else if (next === undefined) throw new UsageError(`--${flag} needs a value`);
      else { value = next; at++; }
    }
    input[name] = convert(flag, value, properties[name]);
  }
  const names = command.positional;
  names.forEach((name, at) => {
    const last = at === names.length - 1;
    if (at < words.length) {
      input[name] = convert(name, last ? words.slice(at).join(" ") : words[at], properties[name]);
    } else if (last && ctx.stdinProvided && input[name] === undefined) {
      input[name] = convert(name, piped(ctx).replace(/\n+$/, ""), properties[name]);
    }
  });
  if (!names.length && words.length) throw new UsageError(`unexpected argument ${words[0]}`);
  for (const name of command.input_schema?.required ?? []) {
    if (input[name] === undefined) throw new UsageError(`${name} is missing`);
  }
  return input;
}

function usage(command) {
  const properties = command.input_schema?.properties ?? {};
  const options = Object.entries(properties).filter(([name]) => !command.positional.includes(name));
  return `usage: ${[command.name, ...command.positional.map((name) => `<${name}>`)].join(" ")}` +
    options.map(([name, schema]) =>
      `\n  --${name.replaceAll("_", "-")} ${schemaVariant(schema).type}` +
      (schema.description ? `  ${schema.description}` : "")).join("");
}

function command(name, usageText, run) {
  return defineCommand(name, async (args, ctx) => {
    if (args[0] === "--help") return ok(`${usageText}\n`);
    try {
      return await run(args, ctx);
    } catch (error) {
      if (error instanceof UsageError) return failed(`${name}: ${error.message}\n${usageText}`, 2);
      return failed(`${name}: ${error.message}`);
    }
  });
}

const piped = (ctx) =>
  host.utf8Decode(Uint8Array.from(ctx.stdin, (letter) => letter.charCodeAt(0)));

const BROWSER_USAGE = `usage: browser open [--profile <name>|--ephemeral] <url|/home/…>
                                    open a web URL or local /home/ file (persistent "default" profile by default)
       browser read [--from <n>]    show the page again, its text from character n
       browser click <selector>     or: --text <visible text> | --xy <x>,<y> [--button left|right|middle] [--count 1|2]
       browser hover <selector>     or: browser hover --xy <x>,<y>
       browser drag <x1>,<y1> <x2>,<y2>
       browser scroll <dy> [--dx <n>] [--x <n>] [--y <n>]
       browser press <key> [--mod Control,Shift]
       browser type <selector> <text> [--submit]
       browser wait <selector> [--timeout <ms>]
       browser screenshot [--out /home/…]
       browser downloads            list managed downloads for this session
       browser close                close your tab
Selectors and bounding boxes [x,y wxh] come from the page listing. You have your own tab.
Persistent profiles save cookies/storage/logins locally across restarts (default: "default");
pass --ephemeral for a clean temporary session discarded on close. Tool calls used:
open 3, close 2, read, screenshot, downloads and actions 1; the first action of a command line 1 more.`;

// The group of tabs that no child asked for. They do not keep the browser open.
const POPUPS = "opened-elsewhere";

function parsePair(raw, label) {
  const parts = String(raw ?? "").split(",");
  if (parts.length !== 2) throw new UsageError(`${label} needs <x>,<y>`);
  const x = Number(parts[0]);
  const y = Number(parts[1]);
  if (!Number.isFinite(x) || !Number.isFinite(y)) throw new UsageError(`${label} needs numeric <x>,<y>`);
  return [x, y];
}

function parseFinite(raw, label) {
  const n = Number(raw);
  if (raw === undefined || raw === "" || !Number.isFinite(n)) throw new UsageError(`${label} needs a number`);
  return n;
}

// A page as text: what it says, then what can be used on it.
function pageText(page) {
  const header = page.viewport
    ? `${page.title}\n${page.url} (viewport ${page.viewport.width}x${page.viewport.height})`
    : `${page.title}\n${page.url}`;
  const lines = [header, "", page.text];
  if (page.text_next_offset != null) {
    lines.push(`(more text: browser read --from ${page.text_next_offset})`);
  }
  if (page.notices) {
    lines.push(`notices: ${page.notices}`);
  }
  const targets = (page.usable_targets ?? []).filter((target) => !target.hidden);
  if (targets.length) lines.push("");
  for (const { selector, name, href, type, role, rect } of targets) {
    const box = rect ? ` [${rect.x},${rect.y} ${rect.w}x${rect.h}]` : "";
    lines.push(`  ${selector}${box}  ${name}` + (href ? `  -> ${href}` : ` (${type ?? role})`));
  }
  const left = (page.usable_targets_total ?? targets.length) - (page.usable_targets?.length ?? 0);
  if (left > 0 && !page.text_offset) lines.push(`  (${left} more targets are not shown)`);
  return `${lines.join("\n")}\n`;
}

// One `browser` command over the browser kinds. The children share one browser,
// because a profile has one session. Each child has its own tab and its own
// state file with the session, the tab and the last page it was shown. A click
// names that page, so it is refused when the page has changed since.
function browserCommand(call, versions, { cwd, child }, files) {
  const directory = `${cwd}/.shell/browser`;
  const path = `${directory}/${child}.json`;
  const send = (kind, input) => {
    if (!versions[kind]) throw new Error(`this child was not granted ${kind}`);
    return unwrap(call(kind, versions[kind], input));
  };
  // Input control lasts for one command line, so children take turns.
  let lease_token;
  return command("browser", BROWSER_USAGE, async ([action, ...words], ctx) => {
    let state = {};
    try {
      state = JSON.parse(await files.readFile(path)) ?? {};
    } catch {
      // No page was opened, or the file is damaged. `open` starts again.
    }
    const save = async (next) => {
      state = next;
      await files.mkdir(directory, { recursive: true });
      await files.writeFile(`${path}.new`, JSON.stringify(state));
      await files.mv(`${path}.new`, path);
    };
    const tab = () => {
      if (!state.tab_id) throw new Error("no page is open; run `browser open <url>` first");
      return { session_id: state.session_id, tab_id: state.tab_id };
    };
    const show = async (more) => {
      const seen = send("browser.page", { op: "observe", ...tab(), ...more });
      await save({ ...state, ...tab(), observation_id: seen.observation_id });
      return seen;
    };
    // Find an open session by profile id (or by saved session id).
    const sessions = () => send("browser.session", { op: "list" }).sessions ?? [];
    const liveProfile = (profile_id) =>
      sessions().find((one) => !one.ephemeral && one.profile_id === profile_id);
    const liveCurrent = () =>
      sessions().find((one) => one.session_id === state.session_id)
      ?? liveProfile(state.profile_id ?? "default");
    const act = async (step) => {
      const where = tab();
      if (!state.observation_id) throw new Error("run `browser read` first");
      lease_token ??= send("browser.control", { op: "acquire", session_id: where.session_id }).lease_token;
      let report;
      try {
        report = send("browser.action", {
          ...where, observation_id: state.observation_id, lease_token, actions: [step],
        });
      } catch (error) {
        lease_token = undefined;
        throw error;
      }
      // The report ends with the page, unless that could not be read.
      await save({ ...state, ...where, observation_id: report.observation_id });
      const [receipt] = report.receipts;
      if (receipt.transport !== "acked" || receipt.effect === "none") {
        throw new Error(`${receipt.kind} had effect ${receipt.effect}: ${receipt.detail ?? receipt.transport}`);
      }
      return {
        stdout: report.observation_id ? pageText(report) : "",
        stderr: receipt.effect === "complete" ? ""
          : `browser: sent, effect ${receipt.effect}: ${receipt.detail ?? "look at the page"}\n`,
        exitCode: 0,
      };
    };
    switch (action) {
      case "open": {
        let profile_id;
        let ephemeral = false;
        const pos = [];
        for (let i = 0; i < words.length; i++) {
          if (words[i] === "--profile") {
            profile_id = words[++i];
            if (!profile_id) throw new UsageError("--profile needs a profile name");
          } else if (words[i] === "--ephemeral") {
            ephemeral = true;
          } else {
            pos.push(words[i]);
          }
        }
        if (ephemeral && profile_id) throw new UsageError("use either --profile or --ephemeral, not both");
        const [url] = pos;
        if (!url) throw new UsageError("open needs a URL");
        let problem;
        if (ephemeral) {
          const opened = send("browser.session", { op: "open", ephemeral: true, url });
          problem = opened.notes?.join("; ");
          await save({
            session_id: opened.session_id, tab_id: opened.tabs[0].tab_id,
            profile_id: opened.profile_id, ephemeral: true,
          });
        } else {
          const wantedProfile = profile_id ?? state.profile_id ?? "default";
          const session = liveProfile(wantedProfile);
          const session_id = session?.session_id;
          if (!session) {
            const opened = send("browser.session", { op: "open", profile_id: wantedProfile, url });
            problem = opened.notes?.join("; ");
            await save({
              session_id: opened.session_id, tab_id: opened.tabs[0].tab_id,
              profile_id: opened.profile_id, ephemeral: false,
            });
          } else if (state.session_id === session_id && session.tabs.some((one) => one.tab_id === state.tab_id)) {
            send("browser.page", { op: "navigate", ...tab(), url });
          } else {
            const opened = send("browser.page", { op: "open_tab", session_id, url });
            problem = opened.error_text;
            await save({
              session_id, tab_id: opened.tab_id,
              profile_id: wantedProfile, ephemeral: false,
            });
          }
        }
        return {
          stdout: pageText(await show()), stderr: problem ? `browser: ${problem}\n` : "", exitCode: 0,
        };
      }
      case "read": {
        if (!words.length) return ok(pageText(await show()));
        const from = Number(words[1]);
        if (words[0] !== "--from" || !Number.isInteger(from) || from < 0) {
          throw new UsageError("read takes only --from <number>");
        }
        return ok(pageText(await show({ text_offset: from })));
      }
      case "click": {
        if (words[0] === "--text" && words[1]) {
          return act({ kind: "click", text: words.slice(1).join(" ") });
        }
        if (words.includes("--xy")) {
          let xy;
          let button;
          let count;
          for (let i = 0; i < words.length; i++) {
            if (words[i] === "--xy") xy = parsePair(words[++i], "--xy");
            else if (words[i] === "--button") button = words[++i];
            else if (words[i] === "--count") count = parseFinite(words[++i], "--count");
            else throw new UsageError(`unknown click option ${words[i]}`);
          }
          if (!xy) throw new UsageError("click --xy needs <x>,<y>");
          const step = { kind: "click_at", x: xy[0], y: xy[1] };
          if (button) step.button = button;
          if (count !== undefined) step.count = count;
          return act(step);
        }
        if (!words[0]) throw new UsageError("click needs a selector, --text <text>, or --xy <x>,<y>");
        return act({ kind: "click", selector: words.join(" ") });
      }
      case "hover": {
        if (words[0] === "--xy") {
          const [x, y] = parsePair(words[1], "--xy");
          return act({ kind: "hover", x, y });
        }
        if (!words[0]) throw new UsageError("hover needs a selector or --xy <x>,<y>");
        return act({ kind: "hover", selector: words.join(" ") });
      }
      case "drag": {
        let from;
        let to;
        if (words.length === 2) {
          from = parsePair(words[0], "drag start");
          to = parsePair(words[1], "drag end");
        } else if (words.length === 4) {
          from = [parseFinite(words[0], "from_x"), parseFinite(words[1], "from_y")];
          to = [parseFinite(words[2], "to_x"), parseFinite(words[3], "to_y")];
        } else {
          throw new UsageError("drag needs <x1>,<y1> <x2>,<y2>");
        }
        return act({ kind: "drag", from_x: from[0], from_y: from[1], to_x: to[0], to_y: to[1] });
      }
      case "scroll": {
        let dx;
        let x;
        let y;
        const pos = [];
        for (let i = 0; i < words.length; i++) {
          if (words[i] === "--dx") dx = parseFinite(words[++i], "--dx");
          else if (words[i] === "--x") x = parseFinite(words[++i], "--x");
          else if (words[i] === "--y") y = parseFinite(words[++i], "--y");
          else pos.push(words[i]);
        }
        if (pos.length !== 1) throw new UsageError("scroll needs <dy> [--dx <n>] [--x <n>] [--y <n>]");
        const step = { kind: "scroll", dy: parseFinite(pos[0], "dy") };
        if (dx !== undefined) step.dx = dx;
        if (x !== undefined) step.x = x;
        if (y !== undefined) step.y = y;
        return act(step);
      }
      case "press": {
        let modifiers = [];
        const pos = [];
        for (let i = 0; i < words.length; i++) {
          if (words[i] === "--mod" || words[i] === "--modifiers") {
            const raw = words[++i];
            if (!raw) throw new UsageError("--mod needs modifier names");
            modifiers = raw.split(",").map((m) => m.trim()).filter(Boolean);
          } else {
            pos.push(words[i]);
          }
        }
        if (pos.length !== 1) throw new UsageError("press needs <key> [--mod Control,Shift]");
        const step = { kind: "press", key: pos[0] };
        if (modifiers.length) step.modifiers = modifiers;
        return act(step);
      }
      case "type": {
        const submit = words.includes("--submit");
        const [selector, ...rest] = words.filter((word) => word !== "--submit");
        const value = rest.length ? rest.join(" ") : ctx.stdinProvided ? piped(ctx) : undefined;
        if (!selector || value === undefined) throw new UsageError("type needs a selector and text");
        return act({ kind: "fill", selector, value, submit });
      }
      case "wait": {
        let timeout_ms;
        const pos = [];
        for (let i = 0; i < words.length; i++) {
          if (words[i] === "--timeout") timeout_ms = parseFinite(words[++i], "--timeout");
          else pos.push(words[i]);
        }
        if (!pos.length) throw new UsageError("wait needs <selector> [--timeout <ms>]");
        const step = { kind: "wait_for", selector: pos.join(" ") };
        if (timeout_ms !== undefined) step.timeout_ms = timeout_ms;
        return act(step);
      }
      case "screenshot": {
        let save_to;
        if (words.length) {
          if (words[0] === "--out" && words[1] && words.length === 2) {
            save_to = words[1];
          } else {
            throw new UsageError("screenshot takes only --out </home/...>");
          }
        }
        const seen = await show({ screenshot: true, ...(save_to ? { save_to } : {}) });
        if (!seen.screenshot_digest) throw new Error(seen.screenshot_note ?? "no picture was taken");
        const line = seen.sandbox_path
          ? `${seen.screenshot_digest} ${seen.sandbox_path}\n`
          : `${seen.screenshot_digest}\n`;
        return {
          stdout: line,
          stderr: seen.screenshot_note ? `browser: ${seen.screenshot_note}\n` : "",
          exitCode: 0,
        };
      }
      case "downloads": {
        const session_id = state.session_id ?? liveCurrent()?.session_id;
        if (!session_id) throw new Error("no browser session is open");
        const res = send("browser.page", { op: "downloads", session_id });
        const list = res.downloads ?? [];
        if (!list.length) return ok("no downloads\n");
        const lines = list.map((d) =>
          [d.status, d.filename, `${d.bytes}B`, d.mime, d.digest ?? "-", d.sandbox_path ?? "-"].join("\t"));
        return ok(`${lines.join("\n")}\n`);
      }
      case "close": {
        const where = tab();
        const session = liveCurrent();
        if (session?.session_id === where.session_id) {
          if (!state.ephemeral && session.tabs.some((one) => one.tab_id !== where.tab_id && one.group !== POPUPS)) {
            send("browser.page", { op: "close_tab", ...where });
          } else {
            send("browser.session", { op: "close", session_id: where.session_id });
          }
        }
        await files.rm(path, { force: true });
        return ok("closed\n");
      }
      default: throw new UsageError(action ? `unknown action ${action}` : "an action is missing");
    }
  });
}

export function delegationHints(stderr, available = []) {
  if (!stderr || !Array.isArray(available) || !available.length) return "";
  const byName = new Map(available.map((entry) => [entry.name, entry]));
  const seen = new Set();
  const lines = [];
  const pattern = /^(?:bash: (?:line \d+: )?)?([A-Za-z0-9._-]+): command not found$/gm;
  let match;
  while ((match = pattern.exec(stderr)) !== null) {
    const name = match[1];
    if (seen.has(name)) continue;
    const entry = byName.get(name);
    if (!entry) continue;
    seen.add(name);
    const kinds = Array.isArray(entry.kinds) ? entry.kinds : [];
    const label = name === "browser"
      ? (kinds.length ? `browser.*: ${kinds.join(", ")}` : "browser.*")
      : kinds.join(", ");
    const target = name === "browser" || kinds.length > 1 ? "those tools" : "it";
    lines.push(`${name} is installed on this node (${label}) but not granted to this shell; grant ${target} to a model child to use it.`);
  }
  return lines.length ? `${lines.join("\n")}\n` : "";
}

export function toolCommands(request, files) {
  const send = connectStream();
  const call = (kind, version, input) => {
    const answer = send({ kind, version, input });
    if (answer.outcome !== "succeeded") throw new Error(explain(answer));
    return answer.result;
  };
  const versions = request.kinds;
  const available = Array.isArray(request.available_via_delegation) ? request.available_via_delegation : [];
  const commands = request.commands.map((entry) =>
    command(entry.name, usage(entry), async (args, ctx) =>
      ok(text(call(entry.kind, entry.version, readArguments(entry, args, ctx))))));
  const kinds = Object.keys(versions);
  const listedParts = [
    "usage: tool <kind> '<json input>'",
    `kinds: ${kinds.join(", ") || "none"}`,
    ...request.commands.map((entry) => usage(entry).replace("usage: ", "")),
  ];
  if (available.length) {
    listedParts.push(
      `installed on this node (not granted here; grant to a model child): ${available.map((entry) =>
        `${entry.name} (${entry.name === "browser" ? "browser.*" : (entry.kinds ?? []).join(", ")})`
      ).join(", ")}`
    );
  }
  const listed = listedParts.join("\n");
  commands.push(command("tool", listed,
    async ([kind, ...words], ctx) => {
      if (!kind) return ok(`${listed}\n`);
      const source = words.length ? words.join(" ")
        : ctx.stdinProvided ? piped(ctx) : "{}";
      let input;
      try {
        input = JSON.parse(source);
      } catch (error) {
        throw new UsageError(`the input is not JSON: ${error.message}`);
      }
      return ok(`${JSON.stringify(unwrap(call(kind, versions[kind] ?? 1, input)))}\n`);
    }));
  if (kinds.some((kind) => kind.startsWith("browser."))) {
    commands.push(browserCommand(call, versions, request, files));
  }
  return { commands, runLocalWasm: createLocalWasmRunner(send) };
}
