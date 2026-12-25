# WASM 工具：真实工件、身份与安装合同

**内核定位。** 参考插件，建立在[内核合同](kernel.md)之上。工具就是安装单元（[内核 8](kernel.md#kernel-8)），经[内核 7](kernel.md#kernel-7)登记到能力架。

本文是 `crates/shenko-wasm` 工具层与 `shenko tool …` 安装面的功能合同，对应 [SPEC](../INDEX.md) [§8.2](wasm-tools.md#spec-8-2)、[§8.3](wasm-home.md#spec-8-3)、[§18.8](wasm-tools.md#spec-18-8)、[§35.8](self-update.md#spec-35-8)、[§44.2](plugins.md#spec-44-2) 与 [§44.7](plugins.md#spec-44-7)。它不替代 SPEC，也不放宽其中任何要求；文中区分“已经存在的接口”和“还没有运行证据的部分”。

## 一个权威，不另建工具登记表

已安装的工具就是 [shenko-node 的安装单元](../../crates/shenko-node/src/units.rs)：`UnitKind::Code`、一个 `unit_id`（`tool.<name>`）、一个版本号、一份被封口的工件、以及 `provides: ["tool:<name>"]`。节点已启用的 `provides` 进入节点能力公告，因此安装一个工具就是让它出现在能力目录里，不需要第二个注册表，也不存在“工具表”和“单元表”互相漂移的可能。

`crates/shenko-wasm/src/tool.rs` 的 `installed_tools` / `resolve_tool` 是对该权威的只读投影；`ToolRecord` 是投影而不是新的存储。`shenko tool list` 读的就是这个投影。目标中的 [`/tools`](../decisions/0015-unified-wasm-space-2026-12-23.md#shape) 是同一权威的另一个只读投影：文件存在不等于工具已授予，授予的工具同时是 [shell](../decisions/0015-unified-wasm-space-2026-12-23.md#shell) 里的命令。两者都尚未实现；宿主数据目录下的 `<data>/tools` 是工件物化目录，不是这棵树。

## 两种摘要：来源凭据与工件身份

| 摘要 | 含义 | 谁写 | 何时比较 |
| --- | --- | --- | --- |
| sha256 | 上游构建回执记录的**来源凭据**：收到的是哪一份上游字节 | 端口配方写 `BUILD-RECEIPT.txt`；工具集清单逐工件保存 | 安装前重算文件 sha256，与清单/回执比对；不符即 `TOOL_PROVENANCE_MISMATCH` |
| blake3 | **工件身份**：这些字节本身是什么 | 安装时由流式读取算出；清单在生成时也会钉住 | 单元的 `artifact_digest`、CAS 对象名、认知归档闭包都用它 |

两者描述同一批字节，但永远不互相替代、不互相比较。回执里的 sha256 不会被写成单元身份，单元身份也不会被拿去和回执比对。`ToolArtifactRef` 同时保存两者并分别命名：`digest`（blake3 身份）与 `sha256`（来源凭据）。

## 工件放在哪里：内联与分块两条真实路径

安装单元只能携带一份被封口的工件，且节点对内联工件有 1 MiB 上限（`shenko_node::MAX_ARTIFACT_BYTES`）。因此大工件不能进单元，也不能进任何 JSON 请求。

| 存储类 | 适用 | 单元的工件是什么 | 模块字节在哪里 |
| --- | --- | --- | --- |
| `node_inline` | 长度 ≤ 1 MiB | 模块字节本身 | 节点对象库（随单元复制） |
| `content_store` | 长度 > 1 MiB | **指针文档**（几百字节的 JSON：schema、kind、模块 blake3 身份、字节数、上游 sha256、分块清单 ObjectRef） | 安装 CAS（`<data>/cas`）中的 64 KiB 分块对象 + 一份分块清单对象 |

`ToolArtifactKind`（`node_inline` / `content_store`）写进单元的 `config.tool.artifact`，所以执行时能立刻知道去哪里取字节。

分块清单的字段是 `schema`、`artifact_digest`、`bytes`、`chunks`、`objects[]`、`sha256`。字段名**不是** `digest`：恢复归档的引用收集器（`crates/shenko-store/src/cognition.rs` 的 `collect_references`）遇到带 `digest` 键的映射会把它当作不透明别名而停止下降，清单内部的 `objects[]` 就不会被跟随，归档会声称一个自己没有的闭包。叫 `artifact_digest` 时分块列表是可达的，分块才会真的随安装一起走。

安装分块工件时，安装器另外写一条 task + 一条 operation（`kind = wasi.tool.install`，`EffectStatus::None`，不重放任何东西），其绑定对象以完整 ObjectRef 引用分块清单（`media_type = application/json`），因此认知归档的闭包会顺着清单走到每一个分块。归档导出时逐对象校验长度与摘要，缺一个就是阻塞性 `missing_object` 缺口，归档宁可拒绝声称可恢复。

模块字节在整个安装过程中只常驻内存一次：ABI 由模块的真实 import 决定，运行时编译的也是同一批字节。除此之外的每一步都是固定缓冲的流式读取（`ARTIFACT_STREAM_BUFFER` / `ARTIFACT_CHUNK_BYTES` 各 64 KiB）：算身份、算来源凭据、分块封口都是流式的。

## 工具集清单

一个“工具集”是同一个上游项目移植出来的一组工件（toybox 的 91 个 applet、一个 Git 客户端、一个 Gitea CLI）。清单是产品真正消费的东西：

- `source` 记上游项目、发行版、取得方式（`source_build:wasi-sdk-34`）与上游源码归档的 sha256；
- `license` 记 SPDX 标识与随端口分发的许可证文本文件；
- `build` 记工具链、产生回执与配方路径；
- `abi` 记工件真实的兼容类别；
- 每个 `tools[]` 条目记安装名、applet 名、文件名、真实字节数、上游 sha256（来源凭据）以及可选的 blake3 身份。

`shenko tool manifest --receipt <BUILD-RECEIPT.txt> --artifacts <dir> …` 从端口回执生成清单：回执的 `sha256  路径` 行变成逐工件的来源凭据，字节数与 blake3 身份在生成清单时从工件本身量出。`shenko tool install-set --manifest <file> --artifacts <dir>` 安装整个集合。

清单里已发布的 toybox 清单是 `crates/shenko-wasm/ports/toybox-wasi/toybox-wasi.manifest.json`：它由保留的 `build/c06-port-run-final-r1/BUILD-RECEIPT.txt` 与那 91 个真实工件生成，逐 applet 钉住上游 sha256 与真实字节数，并随端口分发上游 `LICENSE`（BSD-3-Clause）。该清单**没有**钉住 blake3 身份：本阶段不允许编译或运行任何东西，无法在不重新构建的前提下算出这 91 个工件的 blake3，而回执本身也只记录了 sha256。清单里缺身份不是占位——安装时身份由流式读取算出并被绑定，`shenko tool manifest` 重新生成的清单会带上它。

## 安装与执行合同

安装（`shenko tool install` / `shenko tool install-set`）的顺序与每一步的拒绝条件：

1. 名称通过 `validate_tool_name`；清单条目通过 `validate_manifest_name`。
2. 流式算出模块的 blake3 身份、sha256 来源凭据与字节数；若调用方给了来源凭据，重算值必须与它一致。
3. 从真实字节判定 ABI：只有全部 import 都能被本运行时的 preview1 linker 以完全相同的签名提供、且导出 `() -> ()` 的 `_start` 与 `memory` 的模块才算 `wasi_preview1` 可运行。声明的 ABI 与真实判定不一致即拒绝。
4. 存储类按长度选择：内联，或分块 + 指针文档 + 恢复闭包绑定。
5. 写入单元：`unit_id = tool.<name>`，版本即请求的版本，工件是模块字节（内联）或指针文档（分块）。
6. 同名同版本：字节完全相同则已存在（集合安装记为 `already_present`，不重复安装）；字节不同则是 `TOOL_INSTALL_CONFLICT`，绝不原地覆盖。

执行（`shenko tool exec` 与 `wasi.exec`）永远重新解析本安装的单元清单、重新校验工件身份、重新判定真实 ABI，从不信任物化出来的副本。从 [shell](#bash-child) 调用授予的工具使用同样的授权、身份校验和回执。`shenko_wasm::tool_module_with_store(&node, &record, &content_store)` 按记录里的存储类取字节：内联的从节点对象库取，分块的从 CAS 分块重组（逐块校验摘要，再校验整体身份）。`tool_module` 只处理内联工件，遇到分块工件以 `TOOL_ARTIFACT_OUT_OF_LINE` 拒绝——那是调用方用错解析器的信号，不是用户可读的拒绝理由。

## 具名目标的真实状态

[§8.2](wasm-tools.md#spec-8-2) 要求的是“真实差距”，不是把名字勾成完成。代码里的 `NAMED_TARGETS` 是这份差距表，`shenko tool list` 会同时打印每个目标的真实状态。

| 目标 | 上游 | 许可证 | 真实兼容类别 | 当前状态与理由 |
| --- | --- | --- | --- | --- |
| toybox | landley/toybox 0.8.15 | BSD-3-Clause | W0（标准组件） | 已有真实工件：91 个 WASI preview1 applet，保存在构建目录、不在仓库里，按 applet 逐个安装，安装后验收尚未执行；含 `grep`、`find`、`cat`、`ls`、`sed`，不含 `sh`；未被移植的 applet 不在其列（`uptime` 需要 `sysinfo()`/utmp，preview1 下无诚实实现，已从 `miniconfig.wasi` 移除而不是伪造） |
| shell | just-bash 3.6.5 + QuickJS-NG，`ports/bash-wasi` | Apache-2.0 与 MIT | W0 | 已实现，见[模型 child 的 shell](#bash-child)；`NAMED_TARGETS` 没有这一项 |
| gcc-wasm | wasi-sdk 34（clang/lld）与 GCC hosted/target 构建 | Apache-2.0 WITH LLVM-exception（clang）、GPL-3.0-or-later（gcc） | W0 | 待验证。保留的 wasi-sdk 是**宿主侧**工具链，它产出 wasm32-wasip1 模块；它是 [§8.2](wasm-tools.md#spec-8-2) 里“输出目标”那一侧，不是“编译器自身运行在 WASM 里”那一侧，两种含义不能互相顶替 |
| git | git/git | GPL-2.0-only | W2 | 未解决。运行时已提供按目标准入的 socket（`shenko_wasm::NetworkAdmission`，客体垫片在 `crates/shenko-wasm/ports/wasi-net/`），传输不再是缺口；缺的是移植本身：credential helper 与内建命令分派须在模块内实现，https 需要编译进 WASM 的加密后端。取得与构建说明在 `crates/shenko-wasm/ports/git-wasi/`，状态为 `unported` |
| gh | cli/cli | MIT | W2 | 未解决。Go 的 `GOOS=wasip1` 构建不带 socket，按原样构建无法调用 API；运行时的准入 socket 已存在，需要一个真正使用它的 wasip1 构建，并替代浏览器、钥匙串与编辑器等辅助功能。说明在 `crates/shenko-wasm/ports/gh-wasi/`，状态为 `unported` |
| tea | go-gitea/gitea tea | MIT | W2 | 未解决。同 gh，缺的是使用准入 socket 的 wasip1 构建，不再是运行时传输；说明在 `crates/shenko-wasm/ports/tea-wasi/`。不因 gh 有路线就勾选完成 |
| ssh | russh 0.65.0 / Shenko WASI preview1 客户端移植（`crates/shenko-wasm/ports/ssh-wasi/`） | Apache-2.0 | W1 | 已有真实移植与工件，密钥生成、固定主机密钥校验、公钥认证、远端执行与 SFTP 都在模块内完成，宿主只提供准入的 socket、熵与时钟；2026-11-16 的 CI 候选对本机回环上的真实 OpenSSH 走通（[回执](../evidence/ssh-wasi-ci-6782627-20261116/observation.json)，工件 2 552 689 字节），该回执不含 `tool install` 与真实远端设备。工件不随安装附带，安装前具名目标仍报告未安装；交互终端未覆盖。它不是 OpenSSH 本身的构建；仅在宿主起 native ssh 再转发 stdout 不算完成 |

每个未解决目标都保留了移植路线与独立验收条件，不写成“已支持”。执行位置也如实标注：真实 WASM、WASM + host imports、native/remote 三者不混用标签。

ssh、git、gh、tea、gcc-wasm 这五个具名目标都仍然是**未完成的产品目标**。shell 不是具名目标，它在上表单独列出。上表里的条目只记录当前真实状态，不是交付本身：ssh 已有配方、真实工件与一次真实 OpenSSH 旅程，仍缺安装后验收与未覆盖功能；git、gh、tea 只有取得说明与 `PORT-STATUS.json`，尚无移植与工件；gcc-wasm 尚无在 WASM 内运行的编译器工件。没有用目录条目、宿主同名命令或标签去替代它们。

### 已经查清的移植前提（来自保留的源码与工具链，不是转述）

保留的 wasi-sdk 34.0（`build/toolchains/wasi-sdk34-20261030/unpacked-09f37a47-v2/opt/wasi-sdk`，`VERSION` = 34.0，llvm 23.1.0，wasi-libc `2e6fb9d8ee0c`）的 `wasm32-wasip1` sysroot 给出的是硬事实：

- `include/wasm32-wasip1/unistd.h` 写着 `/* WASI has no fork/exec */`，`fork`/`execve`/`fexecve`/`vfork` 只在 `__wasilibc_unmodified_upstream` 分支里声明；
- `include/wasm32-wasip1/__header_sys_socket.h` 在 `__wasip1__` 分支只给出 `MSG_*`/`SHUT_*` 常量与 `wasi/api.h`，**不声明** `socket()`/`connect()`/`bind()`/`listen()`/`accept()`/`send()`/`recv()`；整个 wasip1 sysroot 里没有 `socket()` 声明；
- wasip1 sysroot 没有 `termios.h`，也没有 `netdb.h`（无解析器）。

toybox 端口自己已经在同一批前提上做过判定，`wasi-compat.h` 与 `patches/0010-lib-wasi-guards.patch` 把缺失设施逐条记为诚实的失败而不是假成功：`xnotify_*`（无 inotify/kqueue）、`xattr_*`（无 `sys/xattr.h`）、`xmmap`（无内存映射 I/O）、`xwaitpid`（无 waitpid）、`xgetpwuid`/`xgetgrgid`/`xgetpwnam`/`xgetgrnam`（无 passwd/group 库）、`xpopen*`/`xrun`/`xexec`/`xchroot`/`xsetuser`（无进程与权限边界）、`xbind`/`xconnect`/`xsendto`/`xrecvwait`（无 socket）、`dev_makedev`/`fs_type_name`（无 statfs）、`exit_signal` 里的 `sigprocmask`/`sigfillset`（无 POSIX 信号掩码）、`struct addrinfo` 只有形状没有解析器。

据此，每个未解决目标的下一步是具体的，而不是“以后再说”：

| 目标 | 下一步（尚未开始） | 完成判据 |
| --- | --- | --- |
| git | 基于 `crates/shenko-wasm/ports/wasi-net/` 的准入 socket 构建 wasip1 Git，把 credential helper 与内建命令分派改为进程内实现，并编入 https 所需的加密后端 | 私库 clone/pull/commit/push、认证过期、凭据清理端到端通过 |
| gh | 一个真正使用准入 socket 的 wasip1 构建，HTTP 与 TLS 在模块内执行；替代浏览器、钥匙串与编辑器等辅助功能 | 对真实 API 的读写成功，凭据不落进工件的明文 |
| tea | 同 gh | 独立于 gh 的验收，不因 gh 可用而勾选 |
| ssh | 非交互客户端已构建并走通一次真实 OpenSSH 旅程（`crates/shenko-wasm/ports/ssh-wasi/`）；剩余：经 `tool install` 的验收、真实远端设备，以及终端交互所需的 termios 之外的行规程方案 | 选定运行时里真实 keygen、认证、执行与文件传输；未支持的高级功能公开列出 |
| gcc-wasm | 区分两种含义：保留的 wasi-sdk 是宿主侧工具链（产出 wasm32-wasip1 模块，即“输出目标”那一侧）；要得到“编译器自身运行在 WASM 里”需要另一个工件 | 两条含义各自注明编译器运行位置与输出目标，GCC 条目保持待验证直到有真实工件 |

## 端口配方与验收

toybox 端口在 `crates/shenko-wasm/ports/toybox-wasi/`：上游归档与 wasi-sdk-34 的固定校验值（`ACQUISITION.md`）、保留生成物的补丁与 `retain-move.c`、只包含 preview1 下真能工作的 applet 的 `miniconfig.wasi`、一次性构建脚本 `build.sh`、以及经 `shenko tool exec` 做的验收清单 `SMOKE.md`。构建脚本写出 `BUILD-RECEIPT.txt`（工具链路径、上游归档与 sha256、逐 applet 的 sha256），清单由这份回执生成。

本切片**没有**重新构建这些 applet，也没有重新下载任何东西：91 个工件是保留运行的既有产物，被复用而不是重建。验收步骤仍需在受控环境里真实执行（`SMOKE.md`），本阶段不执行。

## 错误与恢复合同

| 错误 | 含义 | 恢复 |
| --- | --- | --- |
| `TOOL_PROVENANCE_MISMATCH` | 文件的 sha256 与回执/清单记录不符 | 上游字节不是记录的那一份；换用正确工件或修正来源记录，不自动接受 |
| `TOOL_ARTIFACT_DIGEST_MISMATCH` / `TOOL_ARTIFACT_SIZE_MISMATCH` | 工件字节与记录的身份/长度不符 | 工件在传输或落盘过程中变了；重新取得字节，不修补记录 |
| `TOOL_ABI_UNSUPPORTED` | 声明的 ABI 与真实判定不符，或模块不是可运行的 preview1 命令 | 换真实符合的工件；不改判定去迁就声明 |
| `TOOL_IMPORT_MISMATCH` | 记录的 import 清单与模块真实 import 不一致 | 记录描述的不是这些字节 |
| `TOOL_INSTALL_CONFLICT` | 同名同版本已存在但字节不同 | 换版本或换工件，绝不原地覆盖 |
| （无错误）同名同版本且字节相同 | 幂等：什么都不写，安装结果里 `already_present: true` | 已就绪，无需动作 |
| `TOOL_ARTIFACT_OUT_OF_LINE` | 用内联解析器解析分块工件 | 改用 `tool_module_with_store` |
| `TOOL_BINDING_UNAVAILABLE` | 安装还没有主体绑定，无法写入恢复闭包 | 工具在本地照常可用，等主体绑定存在后再绑定；不伪造绑定 |
| `TOOL_UNSUPPORTED` | 具名目标已声明但没有已安装工件 | 走该目标的移植路线，不以宿主同名命令顶替 |
| `TOOL_UNAVAILABLE` | 名字未知或只有别的版本 | 指定已安装的名字与版本 |

## 当前状态：哪些是源码，哪些还没有运行证据

- 源码已实现并接线：清单生成与校验、内联/分块两条安装路径、指针文档与分块清单格式、恢复闭包绑定、执行期的分块解析、集合安装的幂等与冲突规则、具名目标状态表、CLI 的 `tool install` / `tool inspect` / `tool manifest` / `tool install-set` / `tool exec`。
- 已有真实工件但未在本阶段运行：91 个 toybox applet 是保留运行的产物；本阶段没有重新构建、没有下载、没有执行任何工件。它们的 ABI 判定、逐个安装与 `SMOKE.md` 验收需要在受控环境里真实跑一遍。
- 保留工件的确切清单（只读核对，未重建、未下载）：`build/c06-port-run-final-r1/applets/` 91 个 WASI preview1 模块，共 52 989 131 字节，最大 `iconv` 730 826 字节、最小 `false` 553 228 字节，因此**全部**走内联路径；`build/c06-port-run-final-r1/BUILD-RECEIPT.txt` 98 行（7 行头 + 91 行工件），头含 `wasi_sdk`、`source_archive`、`source_sha256=52452b68…`、`CPUS=1`、`built=91`、`skipped_config_only=toybox_force_nommu test_glue`、`retirement_index`；同目录另有 `probe.c`/`probe.wasm`、105 个构建日志、`retired/INDEX.tsv`（457 行）与 92 个退役目录；上游归档 `build/c06-toybox-upstream-0.8.15/toybox-0.8.15.tar.gz` 的 sha256 与回执一致（已核对）；工具链 `build/toolchains/wasi-sdk34-20261030/unpacked-09f37a47-v2/opt/wasi-sdk`。
- 本阶段明确未做：编译、lint、测试、格式化、native 与模型运行。分块路径（> 1 MiB 工件）已有真实工件可跑：SSH 客户端模块为 2 552 689 字节，`bin/shenko/tests/ssh_wasi_client.rs` 经 `tool install` 安装它；保留的 CI 回执不含安装步骤，因此分块安装的运行证据仍待取得。首次运行分块路径应当用**真实的大工件**，不用填充伪造：CPython 的 WASI 模块是一个合适的候选（由 REPL 切片取得真实解释器工件），或未来移植的编译器模块。以 64 KiB 分块计，一个 30 MB 模块会产生约 480 个分块对象与一份分块清单。
- 身份与来源凭据是字节的纯函数：同一批字节无论被清单、回执还是安装读到，都得到同一个 blake3 身份与同一个 sha256 来源凭据。重新生成清单只会让清单自身的字段与字节不同，不会让任何 applet 的身份“变化”。
- 依赖的外部事实：`shenko_store::ContentStore::new` 返回 `Result`；本切片的代码不自己构造 `ContentStore`，只接收已打开的 `Store` 的 `cas`。

<a id="bash-child"></a>
## 主体与模型 child 的 shell：`bash`

`bash` 第 1 版是 native child kind（`crates/shenko-exec-host/src/bash_task.rs`），输入 `{"command":"…","timeout_secs"?}`。它在 WASM 沙箱里对受管工作区执行一行命令或一段脚本；授给同一个 model child 的其他工具在这个 shell 里也是命令。它是下面 §8.2 表里“sh 与基本 userland”一行的当前实现。主体也可以直接用它（2026-12-25 用户裁决，见[主体的工具边界](subject-runtime.md)）：这时 shell 里的命令是主体自己能直接调用的那些工具，没有子代理预算。既不来自主体的步骤、也没有 model child 祖先的 `bash` 任务在执行前拒绝。

### 引擎的选择与依据

模块是 just-bash 3.6.5（TypeScript 写的 bash 与常用文本命令）编译成 QuickJS-NG 字节码，和引擎一起用 wasi-sdk 34 链接成一个 WASI preview1 模块。端口在 [`ports/bash-wasi`](../../crates/shenko-wasm/ports/bash-wasi/README.md)。

| 候选 | 看到的事实 | 结论 |
| --- | --- | --- |
| just-bash + QuickJS-NG | 2.5 MB 一个模块，跑在现有 preview1 linker 上。管线、重定向、heredoc、循环、函数、数组、通配、`$(…)`，以及 awk、sed、jq、rg、sort、find、xargs、diff、gzip 都实际运行过。编译缓存后启动约 0.17 秒；5 万行的 seq、sort、grep、wc 管线约 1.5 秒；2 万次循环约 2.9 秒 | 采用 |
| brush（Rust） | 上游把 WASI 标为 experimental，目标是 preview3，说明里写有许多重大缺口；它的 WASM 进程层直接回答不能启动进程，文本命令只是可选附加。只读了源码，没有构建 | 需要另一套 WASI linker，仍缺文本命令 |
| 自己写解析器与执行器 | 没有尝试 | 新代码最多，语法兼容性最差 |

命令都是 shell 进程内的函数，所以不需要 preview1 没有的进程派生。

### 工具桥

宿主为每次执行建立一条已连接的本地流，把一端作为已打开的描述符交给 guest（环境变量 `SHENKO_HOST_STREAM`）。guest 不能自己打开连接。每次工具调用是一行 JSON `{id, kind, version, input}`，回答是一行 `{id, outcome, result}`，一次只有一个调用。

- 宿主从任务的所有者链找到最近的 model child，自己核对它的授权；没有 child 时用主体的直接工具表；guest 说什么都不能扩大授权。`bash` 与 `model.child` 不能从 shell 里调用。
- 每次调用是 `bash` 任务下一个普通的持久子任务，走同样的 T1、E1、T2。预算在创建子任务的同一事务里从最近的 model child 扣除，见[工具预算](model-children.md)。
- 子任务身份由 `bash` 的 operation 身份和调用序号推出，同一个调用不会执行两次。
- 取消、期限和 child 结束都会停止 shell，并等正在进行的调用收束。等工具的时间也算在期限内；期限到了，宿主先取消正在进行的调用，再让 shell 交回已经打印的内容。
- 工具在登记 operation 之前就拒绝输入时，这次调用是失败，不会挡住 `bash` 任务和 child 的收束。
- 认父任务的工具要认所有者链上最近的 model child（`Store::model_child_above`），因为经 shell 发起时直接父任务是 `bash`。`napcat.conversations` 与 `tmux.seat` 按此核对。
- 宿主崩溃后，中断的命令记为 `Interrupted`、作用 `Partial`，不再执行。它发起过的调用各自保留结果。

### 收到的文件与其他已存对象

命令里写到一个完整的 blake3 编号（64 位十六进制），且本安装的对象库有这个对象时，这条命令的沙盒里就有只读文件 `/objects/<编号>`。别人发来的附件就是这样的对象，编号写在消息里；插件工具的 `shenko-object` 参数用同一个编号。宿主自己的对象路径（消息里的 `file://` 路径去掉协议头）在命令里会换成 `/objects/<编号>`，所以照抄消息里的路径也能打开。没有写到的对象不出现；一条命令写到的对象合计上限 256 MB，超过时拒绝并说明大小。文件是 `shell-objects/` 下的副本，命令结束即删；宿主中途停止留下的副本由之后的命令清掉。

错误信息写出沙盒里的真实路径：那是调用者自己的路径，它需要知道是哪个文件。

### 工具怎样成为命令

表的类型是 `shenko_kernel::task::ShellTool`，由 `ChildToolRuntime::shell_tools` 从活动的 handler 投影，不另建登记。一个 `NativeTaskHandler`（内置或插件）用 `shell_command()` 给出 `ShellCommand { name, positional }`，用 `input_schema()` 给出字段。

- 命令名由 `ShellCommand::validate` 检查：小写字母、数字、`-`、`_`，不能是 shell 的关键字、内建命令、文本命令，也不能是 `tool` 或 `browser`。插件宿主在安装时用同一个检查拒绝；投影时不合格或已被同一 child 的前一个工具占用的名字不成为命令，工具仍可用 `tool <kind>` 调用。
- 位置参数按 `positional` 的顺序填字段；其余标量字段是 `--field 值`，布尔字段是 `--field`；数组与对象字段写 JSON，数组也可以用逗号分隔。
- 最后一个位置参数没有给出、而标准输入来自管线时，用管线内容。
- `tool` 列出全部可用工具，`tool <kind> '<json>'` 调用任何一个，没有短名的工具也可以。
- 成功的结果写到 stdout；失败写到 stderr，退出码非零。参数错误是 2，被拒绝或失败的调用是 1，未知命令是 127 并列出可用的工具命令。
- `browser open [--profile <name>|--ephemeral] <url|/home/…>`、`read`、`click [<selector>|--text …|--xy x,y]`、`hover [<selector>|--xy x,y]`、`drag <x1,y1> <x2,y2>`、`scroll <dy>`、`press <key>`、`type`、`wait`、`screenshot [--out /home/…]`、`downloads`、`close` 组合内置的 `browser.*` 工具。默认用持久化 `default` profile（或 `--profile <name>` 指定持久化 profile，跨关闭重开与进程重启保留 cookie/localStorage/IndexedDB/登录态，目录位于 `<data_dir>/browser/profiles/<name>`，不进 `/home`、记忆同步或 CAS 快照）；传 `--ephemeral` 打开独立临时/无痕会话，关闭即删除临时目录。会话、标签页和最近看到的页面写在 `/home/.shell/browser/<child>.json`（先写临时文件再改名）；文件缺失或损坏时，`open` 找到已经打开的会话并在其中新开标签页。`close` 关闭自己的标签页，没有别的 child 的标签页（或为无痕会话）时关闭会话。输入租约只在一行命令内沿用，child 轮流取得。工具调用次数：open 3，close 2，其余各 1，每行命令的第一次动作再加 1。页面字段依照[浏览器](browser.md)的结果形状（含 `viewport` 与目标边界框 `rect`）。动作还需要授予 `browser.control` 和 `browser.action`。

### 会保留的和不会保留的

| 会保留 | 不会保留 |
| --- | --- |
| 受管挂载里的文件，包括 `/home` | 变量、函数、`cd`、`/tmp`、后台作业 |

每次执行都是新的 shell，从 `/home` 开始。

### 限制

- 时间默认 120 秒，最多 600 秒；内存 512 MiB。回给 child 的 stdout 约 11 KiB、stderr 约 3 KiB，过长时保留首尾并说明。
- 退出码非零时任务记为 `Failed`，结果里有退出码和两个流。期限到了记为 `Interrupted`、作用 `Partial`，结果里有到那时为止打印的内容和已得到回答的工具调用数。shell 卡在单独一个步骤里（例如一次很长的正则匹配）时，期限后 5 秒强行停止；被取消或 shell 自己崩溃时也一样，打印的内容会丢失，结果会说明。崩溃记为 `Failed`、作用 `Partial`。
- 没有 python、tar、trap、作业控制和网络命令。`chmod` 不起作用，所有文件都可执行。
- 文件复制、管线、gzip 和 base64 保持原始字节；`printf '\xff'` 这样写出的单个字节会变成 UTF-8。文件会整个读进内存。没有 `/dev/zero`。

### 交付

二进制不进仓库。发布工作流用固定来源构建模块，放进压缩包的 `share/shenko/wasm/bash.wasm`，同时附回执和许可证。程序启动时把它作为普通工具 `bash` 装进单元清单并选入环境；之后它随安装数据保留。手工安装的 `bash` 不会被覆盖。安装里没有这个模块时，不登记 `bash` 这个 kind。

模块与程序是一对：模块里的 `browser` 命令读这个程序的浏览器结果。`ports/bash-wasi/bash.wasm.sha256` 记录程序所对应的模块，编译进程序；构建脚本得到别的摘要就失败，启动时只安装摘要相符的文件。**自更新只替换可执行文件，不带来模块。** 从没有模块的版本自更新上来的安装仍然没有 `bash`；模块改过以后，自更新的安装会继续用旧模块。两种情况启动日志都会警告并写明要做的事：从同版本的发布压缩包取出 `bash.wasm`，用 `shenko tool install --name bash --abi wasi_preview1 --version <release> --file bash.wasm` 安装后重启。

自己构建的程序没有压缩包，可以构建端口后执行 `shenko tool install --name bash …`，见端口说明。

<a id="spec-8-2"></a>
<!-- migrated-contract: SPEC:8.2 -->
## 8.2 工具清单与真实差距

| 工具目标 | 研究状态 | 发布验收 |
| --- | --- | --- |
| sh 与基本 userland | WASIX 生态有相关构建/移植线索 | 管线、重定向、进程退出、信号/取消、目录与文本工具组合可运行 |
| toybox | 保留用户点名目标；尚未核验满足全套需求的成品 | 指定 applets、ABI 与 smoke suite，不用有限内置命令冒充完整安装 |
| gcc-wasm / 编译工具链 | Clang/lld WASM 路线有现成线索；GCC hosted/target 两种含义需区分 | 既注明编译器自身运行在哪里，也注明输出目标；GCC 条目保持待验证 |
| git + gh WASM | 社区 wasi-gh 已存在，但依赖专用 host 模块；私有 Git credential helper 链路另有缺口 | 私库 clone/pull/commit/push、认证过期与凭据清理端到端通过 |
| Gitea CLI WASM | 本轮未核验可直接采用的 tea 成品 | 保留移植/适配路线与独立验收，不因 gh 可用就勾选完成 |
| SSH WASM | 社区 OpenSSH WASIX 移植有 ssh/keygen/scp/sftp；特定高级功能不完整 | 在选定 runtime 中真实 keygen、认证、执行和文件传输，公开未支持功能 |
| 任意 memory 系统 | 不能由“POSIX 兼容”推导自动可运行 | 发布 dependency profile；能 WASM 就本地运行，否则明确 adapter/native/remote 路线 |

已查到的 [wasi-gh](https://github.com/ai-ecoverse/homescoop/blob/main/packages/wasi-gh/package/README.md) 需要专用 HTTP/exec host 适配；[OpenSSH WASIX port](https://github.com/ai-ecoverse/homescoop/blob/main/packages/wasix-openssh/package/README.md) 不应被当成完整原生 OpenSSH 的等价物。相关 [slicc-kernel](https://github.com/ai-ecoverse/slicc-kernel) 生产路线以浏览器 worker/OPFS 为主，Node headless 入口不是已支持的生产 daemon；不能为了移植几件工具就悄悄给 Rust 产品增加必选浏览器内核。

“真实 SSH WASM”的判断是 SSH 客户端协议/认证逻辑在 WASM 模块执行，宿主提供 socket、熵、时钟、文件或受限签名能力。仅在宿主启动 native ssh，然后转发 stdout，不算该要求完成。

<!-- /migrated-contract: SPEC:8.2 -->

2026-12-23 补充：shell 的验收还包括：授予的工具可作为命令调用并各自留下回执，未授予的被拒绝；`grep -r` 可直接查 `/memory`、`/skills`、`/tools`、`/history`（[决定 0015](../decisions/0015-unified-wasm-space-2026-12-23.md)）。命令由 [`bash` 模块](#bash-child)自己分派；`/skills`、`/tools`、`/history` 尚未实现。

<a id="spec-18-8"></a>
<!-- migrated-contract: SPEC:18.8 -->
## 18.8 WASM 能力自主移植

WASM 兼容差距也是 Agent 可以处理的工作。执行 worker 可分析软件的系统调用、动态链接、原生扩展、线程/进程、网络与文件依赖，选择 WASI/WASIX target、专用 host import 或协议适配，生成构建配方并在本地或自有构建节点完成移植。是否采用替代实现由目标功能决定，结果必须注明“真实 WASM”“WASM + host imports”或“native/remote”，不能用标签掩盖执行位置。

移植前后都记录可用磁盘、临时构建峰值、下载/cache、运行内存与依赖闭包；空间不足时可以增量构建、复用缓存、清理未引用候选、使用远端构建或选择更小实现。保留当前可恢复 generation；构建 worker 不得把唯一记忆当临时缓存自行清理；原始记忆的迁移或真实删除按 [§12.4](memory.md#spec-12-4) 由主体决定并委派执行，当前恢复和未决动作所需状态不得由普通构建清理误删。适配器、工具链与策略本身均可继续演进。

安装验收以用户实际需要的功能为准：目标 runtime 的 imports/ABI、包/资源锁、私库认证或 SSH 等对应端到端流程、取消与恢复、自然任务中的选择和正确调用。验证后更新 capability registry 与 recipe，恢复被阻塞任务；失败则保留诊断并尝试其他路线。主体负责目标与委派，child 负责实际源码、构建、文件和安装。这个闭环保留 [§8](wasm-home.md#spec-8) 的真实 WASM 目标，也允许 [§34](desktop-runtime.md#spec-34) 的完整 Linux 环境承担构建和暂时执行。

<!-- /migrated-contract: SPEC:18.8 -->
