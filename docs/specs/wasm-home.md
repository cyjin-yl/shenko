# WASM 家园、挂载与恢复合同

**内核定位。** 参考插件，建立在[内核合同](kernel.md)之上。家园里的执行是带回执的效果（[内核 5](kernel.md#kernel-5)），经[内核 7](kernel.md#kernel-7)登记，工件以单元的形式安装（[内核 8](kernel.md#kernel-8)）。


<a id="why-4"></a>
<!-- migrated-contract: WHY:4 -->
## 为什么坚持 WASM 家园，又接入真实操作系统

可移植、持续存在的 WASM 家园让主体拥有统一的工具与文件视图。但 WASI 不自动提供 Linux ELF、原生扩展、完整进程或任意 npm 包。兼容性必须具体到目标、ABI、依赖和执行路径。具名 WASM 目标应真实移植；宿主代理可以帮助开发，不能在最终验收中冒充。见 [§8](wasm-home.md#spec-8)、[§11](remote-seats.md#spec-11)、[§19](repl.md#spec-19)。

完整 Linux VM、BoxLite、SSH、Windows/macOS/Linux computer use 是可安装的执行环境。LayerFS 原版放在适合它的真实 Linux 环境里；WASM 状态层按自己的持久合同实现。这样保留各环境真实能力，避免为了一个抽象接口虚构不存在的共同保证。见 [§10](durable-state.md#spec-10)、[§22](nodes.md#spec-22)、[§24](desktop-runtime.md#spec-24)、[§34](desktop-runtime.md#spec-34)。

<!-- /migrated-contract: WHY:4 -->

本文对应 [SPEC](../INDEX.md) [§8](wasm-home.md#spec-8)–[§10](durable-state.md#spec-10)、[§41.3](durable-state.md#spec-41-3)、[§44](plugins.md#spec-44) 与 C05。家园是主体实际使用、可持久保存与恢复的运行环境，不是把宿主目录或宿主命令重新标成 WASM。本文规定功能与接口边界，不宣称某个候选已经通过运行验收。

## 组成与权威

- [`shenko-seed`](../../crates/shenko-seed/src/bootstrap.rs) 定义 `Bootstrap`、`HomeManifest`、`HomeState`、`HomeCheckpoint` 与首启输入；`validate_home_for_exec` 只读检查一个现存安装的家园绑定。
- [`shenko-wasm::mount`](../../crates/shenko-wasm/src/mount.rs) 定义 `MountSpec`、`MountMode` 与 `OwnedDir`。挂载声明、已经取得的目录句柄、客体可执行的操作是不同层次。
- [`shenko-wasm::cow`](../../crates/shenko-wasm/src/cow.rs) 定义 `BranchStore`、`CowMountStore`、`CommitRecord`、`CowDiff` 与删除标记。分支身份不能由一个可变的宿主路径替代。
- [`shenko-wasm::runtime`](../../crates/shenko-wasm/src/runtime.rs) 承担真实 WASM 实例、导入接口和调用生命周期。工具工件与安装单元的关系见 [WASM 工具合同](wasm-tools.md)，交互会话状态见 [REPL 合同](repl.md)。
- [`LaunchService`](../../crates/shenko-seed/src/launch.rs) 把进程启动绑定到已提交的 activation selector；选定代际、slot、home 与 memory 必须一致。完整交接合同见 [自升级](self-update.md)。
- **一条版本链（目标，尚未实现）。** 整个空间的受管可写挂载共用[一条只增不减、可回溯的版本链](../decisions/0015-unified-wasm-space-2026-12-23.md#one-chain)；分支与合并、恢复、不在链内的内容、密钥排除和擦除都按决定 0015。今天仍是几套各自的历史：`shenko-wasm::cow` 的分支提交、`shenko-wasm::checkpoint` 的家园检查点、`shenko-wasm::state` 的运行状态记录（尚无运行时调用者）、`shenko-repl` 的会话日志与检查点，以及 `shenko-store::cognitive_root` 中引用家园的根节点和 `shenko-memory` 的文档提交。

`/home` 是运行时声明的持久家园，`/memory` 是记忆边界；目标中的 `/skills`、`/tools`、`/history` 与 `/memory` [形状相同](../decisions/0015-unified-wasm-space-2026-12-23.md#shape)，但只读，由数据库在 WASI 调用处应答，不另设专用查找命令。首启今天只声明 `/home` 与 `/memory`。这两处不能因重新打开数据库、改变 writer ledger 身份或复制目录而指向另一安装。安装、主体、分支、软件代际、写入者与一次调用各有自己的身份，不能互相代替。

本地 home 准备与读回成功后，seed 把完整 manifest 封入 CAS，并由 Store 的
`local_installation_provisioning` 保存初次安装 ID、对象引用和本地提交收据。
接收 peer 的主体 genesis 保留源安装身份；只有精确匹配源 genesis/ledger 的
导入来源，才能把该主体的安装元数据投影到本机已验证的 provisioning。该记录
不进入 peer archive 或 canonical Store 行转换，不赋予主体选择、主节点或执行权限。
同安装的 SQLite 槽位备份保留它，后续兼容的能力声明升级保留初始证据。

`tool exec` 在同一个只读数据库快照中取得本地主体绑定和稳定安装 ID，并通过
已有 CAS 校验 provisioning 或旧 bootstrap 证据；不会为 inspection 初始化 CAS、
迁移数据库或准备 home。当前 manifest 仍必须通过原挂载路径、ready marker、
运行时与能力声明检查。这个稳定 ID 修复不扩展该命令现有固定根数据库的 slot
路由范围，不能替代 active selector/route 的完整验证。

## 挂载声明与实际能力

`MountSpec` 明确记录宿主 `source`、客体 `guest_path`、模式、持久性、版本化属性，以及 COW 的 `workspace`、`branch` 和独立写权限 `writable`。

| 模式 | 客体读取 | 客体写入 | 不得发生的替代 |
| --- | --- | --- | --- |
| `ReadOnly` | 已准入的源目录 | 不提供写能力 | 先写入再回滚，或只靠应用层约定不写 |
| `ReadWrite` | 已准入的源目录 | 直接修改声明的源目录 | 把直接修改声称为版本化分支提交 |
| `CopyOnWrite` | 只读基底与本分支覆盖层的合成视图 | 只修改覆盖层与删除标记 | 把 COW 重标为 RW，或把工作副本当作不可变基底 |
| 数据库视图（目标，尚未实现） | 由数据库应答的只读树：`/skills`、`/tools`、`/history`、`/versions` | 不提供写能力 | 在磁盘上另存一份副本，或把视图当成安装、授权或历史的权威 |

目标上，对 `/home` 与其他受管可写挂载的写入都进入版本链；显式挂入的真实宿主目录直接读写，在链外。今天首启把 `/home` 与 `/memory` 声明为未版本化的 `ReadWrite`。

撤回 `writable` 只撤回写能力，不改变模式和可见分支。只读 COW 仍须看见该分支已有的覆盖内容，不能突然退回基底。

每次执行必须恰有一个 `/home` preopen，并与所选安装绑定；同时挂入的 `/memory` 等属于同一安装，不得指向另一安装。客体路径必须规范、绝对且无重复。不同挂载的内部存储身份也必须不同：仅拒绝重复 `guest_path` 不足以防止 `/a/b` 与 `/a_b` 等不同路径在一个有损编码中相撞。

内部挂载键使用 `mount-` 加规范 `guest_path` 原始 UTF-8 字节的 BLAKE3 摘要；覆盖目录与删除标记使用同一键。不折叠路径分隔符、反斜杠或下划线。旧有损键若曾被用于存储，迁移必须另有原挂载绑定，不能从一个已经相撞的目录名猜测归属。

## 目录句柄边界

挂载准入与执行使用同一份实际打开的目录能力。客体路径解析以该句柄为根；校验过的字符串不是目录能力。

解析到子目录后的最终文件名相对于该父目录句柄打开，不重新相对于挂载根打开。COW 的基底读取、复制到覆盖层和最终打开也遵守这条规则。创建目录时只先准备其父目录链，目标目录由实际创建操作产生；不能先把目标也创建出来，再误报它已存在。

必须拒绝或隔离以下情况，而不是先读取外部字节再发现错误：

- 校验与 preopen 之间，源路径或祖先被替换；
- 客体相对路径越过已准入的目录根；
- 符号链接或重命名把一次读写引向未声明的目录；
- 一个安装的 home/memory 声明别名到另一个安装的可写状态。

`canonicalize`、操作后的路径比对、文件名白名单都不能单独证明这个边界。平台没有可用的等价目录能力时，应如实报告该执行方式不可用，不退回失去约束的路径打开。

## COW 分支与提交

本节描述现有实现：受管分支位于家园的 workspace store，区分 workspace、branch、mount 和 commit，只覆盖声明为 COW 的挂载。目标是由[版本链上的分支与合并](../decisions/0015-unified-wasm-space-2026-12-23.md#branches)取代它，不与它并列。有效视图是覆盖层优先的“覆盖层与基底的并集，扣除删除标记”。

- 首次修改基底文件时复制其实际内容到本分支；不修改基底。
- 删除基底项须留下本分支的持久删除事实；仅从覆盖目录移除文件不能让基底内容重新出现。
- 路径重命名、目录删除与覆盖需要保持整个有效视图的语义，而不只是更新一个路径字符串。
- `CommitRecord` 绑定有效视图及其内容身份；分支 head 是该记录的引用，不是成功日志的替代品。
- commit、diff、discard 与客体执行要遵守相同的分支所有权和生命周期。不能在仍有写入者时把一个不稳定视图宣布为已提交快照。
- 原子发布与持久化是不同义务：崩溃后必须能辨别完整提交、尚未发布的准备结果与不完整对象闭包，不能把半份清单当成可恢复提交。

不同分支、挂载、安装及软件代际不得因为共享路径编码或默认名称而共用覆盖层。COW 并不自动提供 REPL 内存、解释器词法环境或外部进程的回滚。

`diff_abs` 中，没有覆盖项且没有删除标记的基底项保持不变。覆盖文件或符号链接替换基底目录时，原目录的后代从有效视图移除；覆盖目录替换基底文件时，其新后代计为新增。二进制内容按固定大小缓冲区比较，读取失败须返回错误，不能把两次失败当成内容相等。

分支重新准入仅允许把未找到的删除标记文件解释为空集合；其他打开、读取和解析错误都拒绝准入。生命周期扫描要求基底和覆盖目录实际存在，丢失任一所需根或遇到读取错误时，commit 必须在追加历史和发布 head 前失败并保留原状态。这些局部检查不代替不可变检查点闭包、分支写入者互斥、运行中撤回和根感知 GC 的完整验收。

**版本服务（2026-12-08）。** `BranchStore` 新增 `fork_abs`、`merge_abs`、`merge_candidate_abs` 与 `promote_abs`。fork 只改写新分支的身份和父链接，复用不可变对象；merge 按累积覆盖层做三方合并，双侧不同修改保留为带双方 Exact entry 的 candidate，不移动 head；无冲突 candidate 显式 promote 后才追加新节点。candidate 引用的对象进入 GC roots，discard 不删除 candidate。有限 child 通过 `workspace.version` 调用 fork/checkpoint/diff/merge/promote/discard；处理器只在家园清单含可写的版本化 COW 挂载时注册，首启没有这种挂载，所以默认安装今天没有这项能力；分支、挂载基底与 checkpoint mount 来自宿主配置，child 不能传绝对路径，越权分支、缺理由或超预算调用被拒绝，armed mutation 恢复时不重放。

## 工件、调用与资源生命周期

执行依据真实模块字节、实际 imports/exports 和运行时提供的 ABI。清单声明不能使一个不支持的 import 成为已实现能力；宿主同名程序、native 子进程或远程工具不能冒充模块内执行。

每次调用绑定模块身份、ABI、参数、环境、挂载、安装及分支。内存、fuel、输出与取消的约束属于真实调用，不是只写在清单中的数字。错误、trap、deadline 和取消都必须留下可区分的结果。

受管网络的名字解析、连接与 `poll_oneoff` 的时钟等待使用调用自身的停止状态。DNS 仅在目标显式允许解析后使用系统 DNS 配置；实际异步查询拥有独立、调用结束前必须回收的执行器，不遗留同步 `getaddrinfo` 工作。IP 字面量不触发 DNS。不支持受管系统解析的平台明确返回 unsupported。DNS 与连接等待受准入预算、调用 deadline 和取消共同约束；每次连接持续轮询同一个异步操作，停止时关闭该操作拥有的 socket，不为检查取消而重复连接目标。时钟等待也按短片段检查同一停止状态，未安装网络能力的 guest 同样适用。该实现不把任意标准输入适配器的阻塞读声明为已可取消。

调用结束的证据必须覆盖该调用实际拥有的 worker、子进程、文件描述符和写入者。仍有未确认终止的工作时，不能提前释放相应占用或宣布取消完成；共享引擎线程池也不能仅因线程名相似就归咎为某次调用泄漏。

确定性输入录制把事件顺序、请求摘要、结果字节与前序链绑定，并在字节返回 guest 前持久化。供给输入期间可以查询不可变的录制/重放模式，但不能再次取得已持有的事件顺序锁。重放只读原事件，不调用新输入供给者；stdout/stderr 的已核验写入可以生成本次调用独占的新输出工件，这不等于重放原文件系统写入或任意外部效果。

## 首启、检查点与恢复

首启使用被封口的 seed、profile、home manifest 与真实 guest 探针，绑定主体的 genesis 和初始运行代际。标记文件、目录存在或宿主可写，都不等于 guest 能在声明的 preopen 中读写。

seed 的 `copy_on_write_mounts` 能力声明对应已有的受管 COW 实现，状态为 `Available`。它只表示运行时支持 COW 挂载，不表示默认的 `/home` 或 `/memory` 已有版本历史。
旧家园若完整能力表仅保留此前的 COW `Unsupported` 声明，`prepare` 在 guest 探针与宿主回读
成功后持久更新该声明，保留安装身份、挂载、创建时间与已有文件。其他能力表差异仍须显式迁移，
拒绝时保留原 manifest 和数据；能力声明本身不代替具体分支的运行验证。

`HomeCheckpoint::FilesAndMetadata` 表示今天已经做到的文件与元数据层恢复，不承诺 WASM 线性内存、执行栈、解释器对象图或进程恢复。更高恢复等级必须由对应运行时及 [REPL 合同](repl.md) 的实际机制和证据支持。现行目标见 [51.4 可学习](cognition-units.md#spec-51-4)：这三项仍要纳入版本历史。`shenko-wasm::state` 已有捕获与恢复的源码，但没有运行时调用者，本检查点也不保存它们，这是实现缺口，不是把它们留在回滚目标之外。[决定 0015](../decisions/0015-unified-wasm-space-2026-12-23.md) 的版本链保存文件，解释器内存今天不能恢复，回执须如实说明。回滚是在链尾追加一个内容相同的新节点，日志只增不减，不把 `head` 倒回去并删掉 `commits.jsonl`。外部效果仍不撤回。`agent_id` 保持切换前的值。

恢复要保持以下区分：

1. **已有可用家园**：验证安装、挂载、检查点、工件与代际绑定，不能悄悄重建成空环境。
2. **候选损坏或闭包缺失**：保留原因与原件，依据实际存在的 LKG/factory 闭包恢复；不得把“尝试过”记为已恢复。
3. **代际切换**：只使用被选中的 slot 及其受管根；旧代际释放所有权后，新代际才能取得独占运行权。今天家园与记忆随 slot 复制；目标是 slot 不再包含 WASM 空间，切换或回滚软件不使其文件倒退（[决定 0015](../decisions/0015-unified-wasm-space-2026-12-23.md#past)）。
4. **外部效果**：恢复文件或解释器状态不撤销已发送的消息、网络请求或其他外部操作。未知结果仍是需要核对的事实，不能自动重放。

没有模型或 provider 不得使已有离线恢复能力失效；恢复也不能捏造模型判断、安装成功或缺失工件。

## 错误与可观察性

`DATA_PATH_CONFLICT` 表示路径或安装绑定冲突，`WASM_PROFILE_UNAVAILABLE` 表示当前挂载/运行配置不能提供所声明的执行环境。工件身份、ABI、安装与执行错误见 [WASM 工具合同](wasm-tools.md)。错误必须保留原始原因、对应调用及可读事实，不以空输出、空目录或默认成功掩盖。

能力目录应区分声明、已安装工件、可运行 ABI、当前可达资源与实际验证记录。缺少一个具名工具、一个 import 或一种恢复能力，不允许由目录条目或源码存在来抵销。

## 验收边界

以 [验证与证据合同](verification.md) 的候选绑定为准，至少覆盖真实 guest 持久写入与重启读取、只读拒绝、COW 基底不变与分支隔离、不同挂载不别名、目录祖先交换、取消后 owned worker 退出、损坏/缺失闭包下的恢复，以及代际切换后的实际 home/memory 绑定。

单元测试可以约束局部规则；编译成功、manifest 能解析、探针模块存在、宿主目录检查或旧候选的成功记录，都不能代替这些真实场景。本文保留完整功能要求；缺失实现或证据仍是未达验收，不因文档已经登记而完成。

<a id="spec-8"></a>
<!-- migrated-contract: SPEC:8 -->
# 8 WASM 家园与工具兼容

<!-- /migrated-contract: SPEC:8 -->

<a id="spec-8-1"></a>
<!-- migrated-contract: SPEC:8.1 -->
## 8.1 Runtime 选择与兼容等级

截至研究日，候选包括 Wasmtime 50.0.0、Wasmer 7.5.0、WAMR 2.4.5。Wasmtime 已提供 aarch64-android 产物；Wasmer/WASIX 更值得验证 shell/process 工具环境；WAMR 值得评估受限设备 profile。不能把某 runtime 的最小 VM 数字当作完整 Bot 的内存占用，也不预先假设同一份包可跨不同 WASI/WASIX import 集运行。[Wasmtime release](https://github.com/bytecodealliance/wasmtime/releases/tag/v50.0.0)、[Wasmer release](https://github.com/wasmerio/wasmer/releases/tag/v7.5.0)、[WAMR](https://github.com/wasm-micro-runtime/wasm-micro-runtime)、[WASIX 功能](https://www.wasix.org/docs/explanation/features/)

BoxLite 作为完整 Linux microVM 的可选 RuntimeProvider 候选列入 [§34](desktop-runtime.md#spec-34)。它可在具备 KVM/HVF 的本机或自有节点承载 native 工具、REPL、构建与桌面；其本地/远端挂载、磁盘快照和资源要求分别协商，不替代本节 WASM 兼容目标。

建议以 RuntimeProvider 隔离引擎选择：正式工具执行 profile 必须经过组合验收再选主引擎；标准 component 插件和 POSIX userland 可有不同 adapter，但共享资源必须通过正式 VFS/服务协议，不假装不同 runtime 自动共享进程命名空间。最小硬件 profile 可裁剪功能，UI 与包解析器必须说明不兼容项。

| 等级 | 含义 | 能否算作真实 WASM 工具 |
| --- | --- | --- |
| W0 标准组件 | 使用明确版本的 WASI/WIT 导入 | 可以，按声明接口运行 |
| W1 扩展 POSIX userland | 使用固定 WASIX/兼容 sysroot、进程/网络等扩展 | 可以，需标注 runtime profile |
| W2 专用 host imports | 主要工具逻辑在 WASM，宿主提供所需系统能力 | 可以，但必须公开 import 与宿主依赖 |
| H 宿主适配 | 通过 API 调用 native SSH、Git 或其他程序 | 仅为可选适配，不称为对应 CLI 的 WASM 移植 |
| R 远端环境 | 通过 SSH/节点/容器运行不兼容的软件 | 完整能力的补足路径，不称为本地 WASM 兼容 |

<!-- /migrated-contract: SPEC:8.1 -->

<a id="spec-8-3"></a>
<!-- migrated-contract: SPEC:8.3 -->
## 8.3 执行和挂载合同

每个 worker 可拥有独立 cwd、环境变量、stdin/stdout/stderr、argv、退出状态、资源限制与取消句柄。结构化 argv 执行和显式 shell 字符串分开，不能依赖 JSON 字符串转义作为 shell escaping。长输出保留完整对象并返回有限预览及读取 URI。

支持任意宿主可访问路径映射到任意合理 guest 路径，不限制为固定 workspace。每项 mount 明确：来源路径、guest 路径、读写模式、是否持久、是否受版本管理、可见 worker 和撤销行为。路径解析抵御 symlink/rename 越界；不会绕过宿主 OS 权限。特殊文件、设备、proc/socket 等应单独声明兼容能力，不承诺 Linux 特殊文件语义全部可用。

挂载模式必须同时存在：只读；直接读写；受管理 COW。直接读写用于显式挂入的真实宿主目录，它们在版本链之外；空间内的受管写入目标上都进入[一条版本链](../decisions/0015-unified-wasm-space-2026-12-23.md#one-chain)，分支按写时复制；今天只有 COW 挂载有分支。解除挂载后的已有 handle 行为有明确规则；撤销后新操作被拒，进行中的 IO 尽力终止并记录结果。Agent 能否自主增加新 host mount 由已授能力决定，不能通过初始任意挂载支持自动获得整个主机。

<!-- /migrated-contract: SPEC:8.3 -->

WASM 空间里还要有[一个真正的 shell](../decisions/0015-unified-wasm-space-2026-12-23.md#shell)，授予本次有限 child 的工具就是其中的命令。目标，尚未实现：`wasi.exec` 今天每次只运行一个模块，运行时没有进程创建导入。

<a id="spec-35-2"></a>
<!-- migrated-contract: SPEC:35.2 -->
## 35.2 开发者机器与 WASM 家园的关系

首版采用真正运行、可恢复的 WASM 家园和其中的 `/memory` 文档树（今天是宿主挂载的 Git 目录）。目标是家园、工作区与记忆的工作副本共用[一条版本链](../decisions/0015-unified-wasm-space-2026-12-23.md#one-chain)；已发布的记忆、原始 session、任务与事实账本按 [§10](durable-state.md#spec-10) 分域，恢复空间不使它们倒退。开发机已有的 Claude Code、OMP、tmux、Rust 工具链与其他编译器可以经 HostExecution／BuildProvider／AgentSeat 插件使用，也可以连接已授权 SSH 节点。无需把全部宿主 CLI 先移植到 WASM 才允许自开发。

“使用宿主能力”必须展示实际执行位置与 [§36](durable-state.md#spec-36) 恢复边界，不能把 host wrapper 标成 WASM 原生实现。真实 WASM SSH、认证 Git、包管理与 REPL 目标继续推进；是否已移植、可运行或已实测分别记录。路由器可委派其他节点构建；开发者发行不要求每台最小设备都安装 LLVM。

首个完整闭环建议在具备 tmux 与构建工具的 64 位 Linux 开发环境验证。macOS、Windows／WSL、Android 与路由器使用各自 profile，不因同一接口存在而宣称同时通过。QQ 账户登录和机器权限按实际已有配置接入；本规格不授权本轮连接、安装或修改开发者机器。

<!-- /migrated-contract: SPEC:35.2 -->

### 恢复阶梯的实现回执

家园损坏继续使用 `HomeDamageKind` 的结构分类。检查点恢复另记录 `CheckpointMissing`、`CheckpointJournalUnreadable`、`CheckpointInvalid`、`RestoreInterrupted`、`RestoreFailed` 与 `CheckpointPublishFailed`，失败阶段不会被改写成成功恢复。

`SeedConfig.recovery_max_closure_attempts` 限制一次恢复最多尝试的检查点数量，默认 2，允许 1..=8。存在有效未完成 restore intent 时先续用同一闭包；否则从发布日志最新条目向前尝试，校验失败才选择更早的 last-known-good。发布日志今天是 `home-checkpoints/journal.jsonl`；`/home` 与 `/memory` 进入版本链后，改为沿链选择最近的完整提交，尝试上限、阶段回执与原件保留规则不变。每次成功回执记录实际选择 `Latest`、`LastKnownGood` 或 `Resumed`、checkpoint、safety、head 与写入数量。

没有可用闭包或达到尝试上限时进入 factory：原 manifest、`home` 与 `memory` 被重命名保留到 `home-checkpoints/factory-backups/<id>/`，随后真实 seed 重新生成可启动家园并发布新闭包。不可用或无法解析的未完成 intent 被保留到 `home-checkpoints/abandoned-restores/` 并附原因。每次 checkpoint/factory 恢复追加到 `home-checkpoints/recovery-receipts.jsonl`，记录实际选择与失败阶段；factory 回执保留备份路径。任何无法读取的原始事实仍是不可读，不因新家园存在而伪造恢复。

<a id="cognitive-home-20261214"></a>
## 默认认知文件工作面（2026-12-14）

`/memory` 继续与实际安装绑定，默认提供 [主体维护的文档树](memory.md#document-first-memory-20261214)。身份文件（如 `/home/SOUL.md`，若安装提供）与普通工作区在 `/home` 下；`/memory` 与目标中的 `/skills`、`/tools`、`/history` 是[形状相同的文件树](../decisions/0015-unified-wasm-space-2026-12-23.md#shape)。安装、历史与记忆的事实权威仍各归原来的账本，这些树不是第二份可写事实，也不虚构宿主根。目录树和名称由主体组织，首启种子不强制固定分类。

主体编辑使用已有受管目录/文件能力和记忆提交边界，候选工作副本的普通写入不是正式认知发布。`/memory` 今天仍以直接 RW 挂入。版本化文档提交已经存在，但常驻记忆 worker 会把在该目录观察到的改动当作主体的改动发布，与[决定 0015](../decisions/0015-unified-wasm-space-2026-12-23.md#publication)不符，是待修缺口；迁移必须隔离直接可写副本与已提交版本，验证 preopen、目录句柄、COW 或等价原子树发布，不能允许裸文件变化绕过正式权威。普通 owner 即使浏览了 RW guest mount，也只有读权；极端维护复用 [维护权威](self-update.md#cognitive-maintenance-20261214)，不扩大所有者对其它挂载、节点、网络根的访问。普通外部文件或未经验证的 Git 修改不自动成为当前认知。检查点、复制和恢复保留实际文档树、原件、未提交候选及来源；恢复不能因缺文件而重新 seed 覆盖既有记忆。

<a id="unified-db-home-20261226"></a>
## 统一 DB 后端主体家园：WASI `/home` 与 MicroVM `$HOME` 同源复用（2026-12-26）

为使所有适配 WASM `/home` 的插件登录状态（如 `gh` 的 `.config/gh`、`mail` 的 `.config/mail`）能在 MicroVM 内无缝复用同一个账号与凭据，WASI `/home` 与 MicroVM `$HOME` 共享同一个以 SQLite 为权威后端的主体家园，实现位于 [`shenko_store::home_store`](../../crates/shenko-store/src/home_store.rs)、[`shenko_wasm::p1`](../../crates/shenko-wasm/src/p1.rs)、[`shenko_wasm::checkpoint`](../../crates/shenko-wasm/src/checkpoint.rs) 与 [`plugins/microvm/`](../../plugins/microvm/home_db.py)：

- **独立 SQLite WAL 后端（`<data-dir>/home.sqlite3`）**：
  - 采用位于 `<data-dir>/home.sqlite3`（与 `shenko.db` 同级、严格位于受管 `<data-dir>/home` 目录之外）的独立 SQLite WAL 数据库，避免与 `shenko.db` 在主体主循环和账本写入时发生写锁竞争，同时零破坏性地兼容既有生产 `shenko.db`。
  - `home_files` 表以原子事务持久化 `(path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)`，配合 `home_tombstones` 与 `home_projection_state` 完成三方双向同步，无变化时不写盘，且双向遍历严格使用 `O_NOFOLLOW` / 能力目录句柄，绝不跟随符号链接读取宿主文件。
  - 只读 WASI 执行（`ReadOnly` 或 `writable=false`）不创建也不写入 `home.sqlite3`。
- **WASI `/home`、宿主插件与 MicroVM `$HOME` 实时一致**：
  - 可写直接 `/home` 挂载在 WASI preview1 运行前与 `home.sqlite3` 双向同步；运行期间读操作经 `PRAGMA data_version` 零 I/O 感知其他进程提交，写/重命名/删除/关闭/刷新操作立即写穿 `home.sqlite3`。
  - 宿主 MCP 插件（如 `github`、`mail`）在调用前后由 `shenko-compat-mcp` 与 `home.sqlite3` 同步。
  - MicroVM 将同一受管 `/home` 以 `mount_tag=shenko_home`（QEMU 9p `trans=virtio,version=9p2000.L,cache=none`，Cloud-Hypervisor/vfkit/AVF/crosvm 使用 `virtiofs`）直接挂为 guest `$HOME`（`/home/<vm_user>`），配合 `HomeDbBridge` 在启动、命令执行、PTY 交互、停止与运行期后台同步点实时落库；`cache=none` 确保 guest 永远看不到过期的缓存凭据，在 MicroVM 内完成的 token 刷新也会立即写回 `home.sqlite3` 并对 WASI `/home` 与宿主插件可见。
- **凭据与安全边界（[决定 0015 §8](../decisions/0015-unified-wasm-space-2026-12-23.md#secrets)）**：
  - `.ssh`、`.gnupg`、`.aws`、`.kube`、`.netrc`、`.git-credentials`、`.npmrc`、`.pypirc`、`.docker/config.json`、`.config/gh`、`.config/mail`、`.config/gcloud`、`.config/shenko/secrets`、`.local/share/keyrings` 以及主体扩展的排除前缀在 `home_files` 中标记 `is_secret_excluded = 1`：它们在 WASI `/home` 与 MicroVM `$HOME` 之间实时持久共享，但 `HomeCheckpointStore::capture` 跳过其内容（仅在 `MountTree.excluded_secret_paths` 记下路径名，不进入 CAS 对象或不可变历史），`HomeCheckpointStore::restore` 绝不删除存活的排除凭据路径及其祖先目录，也不声称恢复了它们。
  - MicroVM 的 guest `sshd` 将 `AuthorizedKeysFile` 移至 `$HOME` 之外的 `/etc/ssh/authorized_keys/%u`（`root:root`，`0644`/`0755`），并在 `/etc/ssh/sshd_config.d/99-shenko-home.conf` 与 `/etc/profile.d/shenko-home.sh` 导出 `XDG_CONFIG_HOME`、`GH_CONFIG_DIR` 与 `SHENKO_HOME`；`/shared` 符号链接至 `$HOME/vm-shared` 以保持兼容。MicroVM 绝不暴露宿主 `/`、宿主 `$HOME`、`shenko.db`、`node.sqlite3`、`home.sqlite3`、`cas/`、`plugins/` 或宿主 `.ssh`/`.gnupg`/`.aws`。
