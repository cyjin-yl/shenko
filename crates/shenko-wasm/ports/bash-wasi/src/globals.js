// Web globals the shell library expects and QuickJS does not have.
import * as host from "host";
import * as os from "qjs:os";
import { sha1 } from "@noble/hashes/legacy.js";
import { sha256, sha384, sha512 } from "@noble/hashes/sha2.js";

const bytesOf = (value) =>
  value === undefined ? new Uint8Array(0)
    : value instanceof Uint8Array ? value
      : ArrayBuffer.isView(value) ? new Uint8Array(value.buffer, value.byteOffset, value.byteLength)
        : new Uint8Array(value);

class TextEncoder {
  get encoding() { return "utf-8"; }
  encode(text = "") { return host.utf8Encode(String(text)); }
}

class TextDecoder {
  #label; #fatal; #ignoreBOM; #held = new Uint8Array(0);
  constructor(label = "utf-8", { fatal = false, ignoreBOM = false } = {}) {
    this.#label = String(label).toLowerCase();
    this.#fatal = fatal;
    this.#ignoreBOM = ignoreBOM;
  }
  get encoding() { return this.#label; }
  decode(input, { stream = false } = {}) {
    let bytes = bytesOf(input);
    if (this.#held.length) {
      const joined = new Uint8Array(this.#held.length + bytes.length);
      joined.set(this.#held);
      joined.set(bytes, this.#held.length);
      bytes = joined;
      this.#held = new Uint8Array(0);
    }
    if (this.#label !== "utf-8" && this.#label !== "utf8") return latin1(bytes);
    if (stream) {
      // Hold back a character that the next chunk completes.
      let start = bytes.length;
      while (start > 0 && bytes.length - start < 3 && (bytes[start - 1] & 0xc0) === 0x80) start--;
      const lead = start > 0 ? bytes[start - 1] : 0;
      const need = lead >= 0xf0 ? 4 : lead >= 0xe0 ? 3 : lead >= 0xc0 ? 2 : 1;
      if (need > bytes.length - start + 1) {
        this.#held = bytes.slice(start - 1);
        bytes = bytes.subarray(0, start - 1);
      }
    }
    const text = host.utf8Decode(bytes);
    if (this.#fatal && text.includes("\ufffd")) {
      const back = host.utf8Encode(text);
      if (back.length !== bytes.length || back.some((byte, at) => byte !== bytes[at])) {
        throw new TypeError("The encoded data was not valid for encoding utf-8");
      }
    }
    return !this.#ignoreBOM && text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
  }
}

export function latin1(bytes) {
  let text = "";
  for (let at = 0; at < bytes.length; at += 8192) {
    text += String.fromCharCode.apply(null, bytes.subarray(at, at + 8192));
  }
  return text;
}

class EventTarget {
  #listeners = new Map();
  addEventListener(type, listener, options) {
    if (!this.#listeners.has(type)) this.#listeners.set(type, new Map());
    this.#listeners.get(type).set(listener, options === true ? {} : options ?? {});
  }
  removeEventListener(type, listener) { this.#listeners.get(type)?.delete(listener); }
  dispatchEvent(event) {
    for (const [listener, options] of [...(this.#listeners.get(event.type) ?? [])]) {
      if (options.once) this.removeEventListener(event.type, listener);
      if (typeof listener === "function") listener.call(this, event); else listener.handleEvent(event);
    }
    return true;
  }
}

class AbortSignal extends EventTarget {
  aborted = false; reason = undefined; onabort = null;
  throwIfAborted() { if (this.aborted) throw this.reason; }
  static abort(reason) { const own = new AbortController(); own.abort(reason); return own.signal; }
  static any(signals) {
    const own = new AbortController();
    for (const signal of signals) {
      if (signal.aborted) { own.abort(signal.reason); break; }
      signal.addEventListener("abort", () => own.abort(signal.reason), { once: true });
    }
    return own.signal;
  }
}

class AbortController {
  signal = new AbortSignal();
  abort(reason = new DOMException("This operation was aborted", "AbortError")) {
    if (this.signal.aborted) return;
    this.signal.aborted = true;
    this.signal.reason = reason;
    const event = { type: "abort", target: this.signal };
    this.signal.onabort?.(event);
    this.signal.dispatchEvent(event);
  }
}

// The sandbox has no time zone data: dates are UTC.
class DateTimeFormat {
  #options;
  constructor(_locale, options = {}) {
    if (options.timeZone !== undefined && !/^(Etc\/)?(UTC|GMT|UCT|Zulu)$/i.test(options.timeZone)) {
      throw new RangeError(`Invalid time zone specified: ${options.timeZone}`);
    }
    this.#options = options;
  }
  resolvedOptions() { return { locale: "en-US", timeZone: "UTC" }; }
  formatToParts(when = new Date()) {
    const date = new Date(when);
    const two = (value) => String(value).padStart(2, "0");
    const name = (list, at, style) => style === "long" ? list[at] : list[at].slice(0, 3);
    const days = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const months = ["January", "February", "March", "April", "May", "June", "July", "August",
      "September", "October", "November", "December"];
    const o = this.#options;
    const parts = [];
    const add = (type, value) => parts.push({ type, value });
    if (o.weekday) add("weekday", name(days, date.getUTCDay(), o.weekday));
    if (o.year) add("year", String(date.getUTCFullYear()));
    if (o.month) {
      add("month", /digit|numeric/.test(o.month)
        ? two(date.getUTCMonth() + 1) : name(months, date.getUTCMonth(), o.month));
    }
    if (o.day) add("day", two(date.getUTCDate()));
    if (o.hour) add("hour", two(date.getUTCHours()));
    if (o.minute) add("minute", two(date.getUTCMinutes()));
    if (o.second) add("second", two(date.getUTCSeconds()));
    if (o.timeZoneName) add("timeZoneName", o.timeZoneName === "longOffset" ? "GMT" : "UTC");
    return parts;
  }
  format(when) { return this.formatToParts(when).map((part) => part.value).join(" "); }
}

const digests = { "SHA-1": sha1, "SHA-256": sha256, "SHA-384": sha384, "SHA-512": sha512 };

const define = (name, value) => {
  if (globalThis[name] === undefined) {
    Object.defineProperty(globalThis, name, { value, writable: true, configurable: true });
  }
};
define("TextEncoder", TextEncoder);
define("TextDecoder", TextDecoder);
define("EventTarget", EventTarget);
define("AbortSignal", AbortSignal);
define("AbortController", AbortController);
define("Intl", { DateTimeFormat });
define("setTimeout", (run, ms = 0, ...args) => os.setTimeout(() => run(...args), ms));
define("clearTimeout", (timer) => { if (timer != null) os.clearTimeout(timer); });
define("setInterval", (run, ms = 0, ...args) => os.setInterval(() => run(...args), ms));
define("clearInterval", (timer) => { if (timer != null) os.clearInterval(timer); });
define("crypto", {
  getRandomValues(array) { host.random(bytesOf(array)); return array; },
  subtle: {
    async digest(algorithm, data) {
      return digests[algorithm.name ?? algorithm](bytesOf(data)).buffer;
    },
  },
});
