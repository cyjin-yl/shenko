# bash in WASI preview1

`bash.wasm` is the shell behind child kind `bash`. It is just-bash 3.6.5, a
bash interpreter with common text commands written in TypeScript, compiled to
QuickJS-NG bytecode and linked with the engine into one preview1 module. The
contract and the reason for this choice are in
[docs/specs/wasm-tools.md](../../../../docs/specs/wasm-tools.md#bash-child).

## Build

Inputs, all pinned:

- quickjs-ng/quickjs at commit `d7215b0ad3fc2c562e8317fd9bca058fd4863804`
- `wasi-sdk-34.0-x86_64-linux.tar.gz`, SHA-256
  `b761e3a0721dbae9c09a0059e5fdb2bf917d1b4a8a7b430fb3b5aafb0984b2c4`
- the npm packages in `package-lock.json`

```sh
QUICKJS_SOURCE=/path/to/quickjs WASI_SDK_PATH=/path/to/wasi-sdk-34.0-x86_64-linux \
  OUTPUT=/path/to/new-directory crates/shenko-wasm/ports/bash-wasi/build.sh
```

It needs node, npm, cmake and a C compiler, and writes `bash.wasm`,
`BUILD-RECEIPT.txt` and `LICENSES.txt`. The release workflow runs the same
script and puts the module into the archive.

`bash.wasm.sha256` names the module that belongs to this source tree. The program
is compiled with it, and the build fails when it produces another module. After a
change to the port, write the new digest there.

## Install and test

A released program installs the module on start. For a program you built
yourself, install it once and restart:

```sh
shenko tool install --name bash --version 1 --abi wasi_preview1 \
  --file /path/to/new-directory/bash.wasm --license "Apache-2.0 AND MIT"
SHENKO_BASH_WASM=/path/to/new-directory/bash.wasm \
  cargo test -p shenko-exec-host --lib bash_task -- --ignored
```

## Sources

- `src/main.js` reads one request from standard input, runs the command and
  writes the output.
- `src/files.js` connects just-bash to the mounted directories. `/tmp` and
  everything outside the mounts is in memory.
- `src/tools.js` turns granted tools into commands and talks to the host over
  the stream in `SHENKO_HOST_STREAM`.
- `src/patch-just-bash.mjs` changes seven places in the published just-bash
  bundle and fails if one of them no longer matches.
- `src/main.c`, `src/globals.js`, `src/zlib.js` supply what the bundle expects
  from its JavaScript host.
