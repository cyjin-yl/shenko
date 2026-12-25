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

const BROWSER_USAGE = `usage: browser open <url>          open a page and show it
       browser read [--from <n>]   show the page again, its text from character n
       browser click <selector>    or: browser click --text <visible text>
       browser type <selector> <text> [--submit]
       browser screenshot          take a picture and print its digest
       browser close               close your tab
Selectors come from the page listing. You have your own tab. The browser, its cookies
and its logins are shared with the other children. Tool calls used: open 3, close 2,
read, screenshot, click and type 1; the first click or type of a command line 1 more.`;

// The group of tabs that no child asked for. They do not keep the browser open.
const POPUPS = "opened-elsewhere";

// A page as text: what it says, then what can be used on it.
function pageText(page) {
  const lines = [`${page.title}\n${page.url}`, "", page.text];
  if (page.text_next_offset != null) {
    lines.push(`(more text: browser read --from ${page.text_next_offset})`);
  }
  const targets = page.usable_targets.filter((target) => !target.hidden);
  if (targets.length) lines.push("");
  for (const { selector, name, href, type, role } of targets) {
    lines.push(`  ${selector}  ${name}` + (href ? `  -> ${href}` : ` (${type ?? role})`));
  }
  const left = page.usable_targets_total - page.usable_targets.length;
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
      await save({ ...tab(), observation_id: seen.observation_id });
      return seen;
    };
    // The open session of the default profile, which `open` would refuse to
    // open twice, whoever opened it.
    const live = () => send("browser.session", { op: "list" }).sessions
      .find((one) => one.profile_id === "default");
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
      await save({ ...where, observation_id: report.observation_id });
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
        const [url] = words;
        if (!url) throw new UsageError("open needs a URL");
        const session = live();
        const session_id = session?.session_id;
        let problem;
        if (!session) {
          const opened = send("browser.session", { op: "open", url });
          problem = opened.notes?.join("; ");
          await save({ session_id: opened.session_id, tab_id: opened.tabs[0].tab_id });
        } else if (session.tabs.some((one) => one.tab_id === state.tab_id)) {
          send("browser.page", { op: "navigate", ...tab(), url });
        } else {
          const opened = send("browser.page", { op: "open_tab", session_id, url });
          problem = opened.error_text;
          await save({ session_id, tab_id: opened.tab_id });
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
      case "click":
        if (words[0] === "--text" && words[1]) {
          return act({ kind: "click", text: words.slice(1).join(" ") });
        }
        if (!words[0]) throw new UsageError("click needs a selector");
        return act({ kind: "click", selector: words.join(" ") });
      case "type": {
        const submit = words.includes("--submit");
        const [selector, ...rest] = words.filter((word) => word !== "--submit");
        const value = rest.length ? rest.join(" ") : ctx.stdinProvided ? piped(ctx) : undefined;
        if (!selector || value === undefined) throw new UsageError("type needs a selector and text");
        return act({ kind: "fill", selector, value, submit });
      }
      case "screenshot": {
        const { screenshot_digest, screenshot_note } = await show({ screenshot: true });
        if (!screenshot_digest) throw new Error(screenshot_note ?? "no picture was taken");
        return ok(`${screenshot_digest}\n`);
      }
      case "close": {
        const where = tab();
        const session = live();
        if (session?.session_id === where.session_id) {
          if (session.tabs.some((one) => one.tab_id !== where.tab_id && one.group !== POPUPS)) {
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
