// The shell library's file system interface over a real WASI directory.
// Paths arrive relative to the mounted directory, always starting with "/".
import * as host from "host";
import * as os from "qjs:os";
import { latin1 } from "./globals.js";

// WASI errno values, as wasi-libc reports them.
const ERRORS = {
  2: ["EACCES", "permission denied"], 20: ["EEXIST", "file already exists"],
  28: ["EINVAL", "invalid argument"], 31: ["EISDIR", "illegal operation on a directory"],
  32: ["ELOOP", "too many symbolic links encountered"], 44: ["ENOENT", "no such file or directory"],
  51: ["ENOSPC", "no space left on device"], 54: ["ENOTDIR", "not a directory"],
  55: ["ENOTEMPTY", "directory not empty"], 63: ["EPERM", "operation not permitted"],
  69: ["EROFS", "read-only file system"], 75: ["EXDEV", "cross-device link not permitted"],
  76: ["ENOTCAPABLE", "outside the sandbox"],
};

function check(result, call, path) {
  if (typeof result === "number" && result < 0) {
    const [code, text] = ERRORS[-result] ?? [`E${-result}`, "input/output error"];
    throw Object.assign(new Error(`${code}: ${text}, ${call} '${path}'`), { code });
  }
  return result;
}

const KIND = 0o170000;

function describe([mode, size, mtime, ino, dev]) {
  const kind = mode & KIND;
  const isDirectory = kind === 0o040000;
  const isSymbolicLink = kind === 0o120000;
  // WASI preview1 has no permission bits, so every file may run.
  const shown = isDirectory ? 0o755 : isSymbolicLink ? 0o777 : 0o755;
  return {
    isFile: kind === 0o100000, isDirectory, isSymbolicLink,
    mode: shown, size, mtime: new Date(mtime), ino, dev,
  };
}

function toBytes(content, options) {
  if (typeof content !== "string") return content;
  const encoding = typeof options === "string" ? options : options?.encoding;
  if (encoding === "binary" || encoding === "latin1" || encoding === "ascii") {
    return Uint8Array.from(content, (letter) => letter.charCodeAt(0));
  }
  if (encoding === "base64") return Uint8Array.from(atob(content), (letter) => letter.charCodeAt(0));
  if (encoding === "hex") return Uint8Array.from(content.match(/../g) ?? [], (pair) => parseInt(pair, 16));
  return host.utf8Encode(content);
}

export class RealFs {
  #root;
  constructor(root) { this.#root = root; }

  #real(path) { return path === "/" ? this.#root : this.#root + path; }

  #stat(path, follow, call) {
    return describe(check(host.stat(this.#real(path), follow), call, path));
  }

  #write(path, content, options, flags) {
    const bytes = toBytes(content, options);
    const fd = check(os.open(this.#real(path), flags, 0o666), "open", path);
    try {
      const buffer = bytes.buffer;
      for (let at = 0; at < bytes.length;) {
        at += check(os.write(fd, buffer, bytes.byteOffset + at, Math.min(bytes.length - at, 1 << 20)), "write", path);
      }
    } finally {
      os.close(fd);
    }
  }

  async readFileBuffer(path) {
    const info = this.#stat(path, true, "open");
    if (info.isDirectory) check(-31, "read", path);
    const fd = check(os.open(this.#real(path), os.O_RDONLY), "open", path);
    try {
      let bytes = new Uint8Array(info.size + 1);
      let length = 0;
      for (;;) {
        if (length === bytes.length) {
          const larger = new Uint8Array(bytes.length * 2);
          larger.set(bytes);
          bytes = larger;
        }
        const got = check(os.read(fd, bytes.buffer, length, Math.min(bytes.length - length, 1 << 20)), "read", path);
        if (got === 0) return bytes.subarray(0, length);
        length += got;
      }
    } finally {
      os.close(fd);
    }
  }
  async readFileBytes(path) { return latin1(await this.readFileBuffer(path)); }
  async readFile(path, options) {
    const encoding = typeof options === "string" ? options : options?.encoding;
    const bytes = await this.readFileBuffer(path);
    return encoding === "binary" || encoding === "latin1" || encoding === "ascii"
      ? latin1(bytes) : host.utf8Decode(bytes);
  }
  async writeFile(path, content, options) {
    this.#write(path, content, options, os.O_WRONLY | os.O_CREAT | os.O_TRUNC);
  }
  async appendFile(path, content, options) {
    this.#write(path, content, options, os.O_WRONLY | os.O_CREAT | os.O_APPEND);
  }
  async exists(path) { return typeof host.stat(this.#real(path), true) !== "number"; }
  async stat(path) { return this.#stat(path, true, "stat"); }
  async lstat(path) { return this.#stat(path, false, "lstat"); }

  async mkdir(path, { recursive = false } = {}) {
    if (!recursive) {
      check(os.mkdir(this.#real(path), 0o777), "mkdir", path);
      return;
    }
    let partial = "";
    for (const part of path.split("/").filter(Boolean)) {
      partial += `/${part}`;
      const result = os.mkdir(this.#real(partial), 0o777);
      if (result === -20 && this.#stat(partial, true, "mkdir").isDirectory) continue;
      check(result, "mkdir", partial);
    }
  }
  async createExclusive(path, { directory = false }) {
    if (directory) {
      check(os.mkdir(this.#real(path), 0o700), "mkdir", path);
    } else {
      os.close(check(os.open(this.#real(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "open", path));
    }
  }
  async readdir(path) {
    const [names, error] = os.readdir(this.#real(path));
    check(-error, "scandir", path);
    return names.filter((name) => name !== "." && name !== "..").sort();
  }
  async readdirWithFileTypes(path) {
    return (await this.readdir(path)).map((name) => {
      const { isFile, isDirectory, isSymbolicLink } =
        this.#stat(path === "/" ? `/${name}` : `${path}/${name}`, false, "lstat");
      return { name, isFile, isDirectory, isSymbolicLink };
    });
  }
  async rm(path, { recursive = false, force = false } = {}) {
    const found = host.stat(this.#real(path), false);
    if (found === -44 && force) return;
    if (!describe(check(found, "rm", path)).isDirectory) {
      check(host.unlink(this.#real(path)), "rm", path);
      return;
    }
    if (recursive) {
      for (const name of await this.readdir(path)) await this.rm(`${path}/${name}`, { recursive: true });
    }
    check(host.rmdir(this.#real(path)), "rm", path);
  }
  async cp(from, to, { recursive = false } = {}) {
    const info = this.#stat(from, false, "cp");
    if (info.isSymbolicLink) {
      await this.symlink(await this.readlink(from), to);
    } else if (info.isDirectory) {
      if (!recursive) check(-31, "cp", from);
      await this.mkdir(to, { recursive: true });
      for (const name of await this.readdir(from)) await this.cp(`${from}/${name}`, `${to}/${name}`, { recursive });
    } else {
      await this.writeFile(to, await this.readFileBuffer(from));
    }
  }
  async mv(from, to) { check(host.rename(this.#real(from), this.#real(to)), "rename", from); }
  resolvePath(base, path) {
    const parts = [];
    for (const part of (path.startsWith("/") ? path : `${base}/${path}`).split("/")) {
      if (part === "..") parts.pop();
      else if (part && part !== ".") parts.push(part);
    }
    return `/${parts.join("/")}`;
  }
  getAllPaths() { return []; }
  async chmod(path) {
    // Preview1 cannot store permission bits. The file must still exist.
    this.#stat(path, true, "chmod");
  }
  async symlink(target, path) { check(host.symlink(target, this.#real(path)), "symlink", path); }
  async link(from, to) { check(host.link(this.#real(from), this.#real(to)), "link", from); }
  async readlink(path) { return check(host.readlink(this.#real(path)), "readlink", path); }
  async realpath(path) {
    let left = path.split("/").filter(Boolean);
    let done = [];
    for (let links = 0; left.length;) {
      const part = left.shift();
      if (part === "..") { done.pop(); continue; }
      const here = `/${[...done, part].join("/")}`;
      if (!this.#stat(here, false, "realpath").isSymbolicLink) { done.push(part); continue; }
      if (++links > 40) check(-32, "realpath", path);
      const target = await this.readlink(here);
      if (target.startsWith("/")) check(-76, "realpath", path);
      left = [...target.split("/").filter((piece) => piece && piece !== "."), ...left];
    }
    return `/${done.join("/")}`;
  }
  async utimes(path, atime, mtime) {
    check(os.utimes(this.#real(path), atime.getTime(), mtime.getTime()), "utimes", path);
  }
}
