# Mobile runtime — [§24.5](mobile-runtime.md#spec-24-5)、[§24.5.1](mobile-runtime.md#spec-24-5-1)、[§5.4](nodes.md#spec-5-4) (C15 mobile half)

**内核定位。** 参考插件，APK 只是发行包，建立在[内核合同](kernel.md)的[内核 5](kernel.md#kernel-5)、[内核 6](kernel.md#kernel-6)与[内核 7](kernel.md#kernel-7)之上。

This document is the implementation contract for the Android half of C15:
mobile OS perception and execution are **plugins, not core business**, and the
APK is **only a distribution bundle**. Bundled ≠ available ≠ OS-authorized.

## 1. Composition

```
┌─────────────────────────── org.shenko.node APK ───────────────────────────┐
│ ShenkoNodeService (foreground, dataSync)                                    │
│  ├─ DeviceBridgeServer  — UNIX socket <filesDir>/device_bridge.sock        │
│  │                        + token <filesDir>/device_bridge.token (0600)   │
│  └─ node thread ─ JNI nativeStart(filesDir, port)                           │
│        └─ mobile/rust-shell cdylib (libshenko_android.so)                  │
│             └─ shenko::run_owned(Command::Start, filesDir)                 │
│                  = the SAME bin/shenko library target the CLI drives       │
└─────────────────────────────────────────────────────────────────────────────┘
```

- **No renamed-ELF exec, no forked runtime.** The node runs in-process as a
  cdylib loaded by the service; `bin/shenko` gained a library target
  (`src/lib.rs`, lib name `shenko`) exposing blocking `run_owned(Command,
  PathBuf)`. The thin desktop executable calls `run_cli`, which parses the
  CLI, initializes logging and enters `run_owned`. JNI enters `run_owned`
  directly. The shared host acquires or adopts the actual runtime-owner lock
  before building Tokio and retains it until Tokio has been dropped. Both
  hosts use the fully composed library, not a copied older runtime. This
  source arrangement does not establish Android lifecycle or device acceptance.
- **Data dir = app filesDir** (app-private). Store, CAS, owner lock, and the
  bridge socket all live under it. `--data-dir` remains the override on
  desktop; the APK always uses filesDir.
- `mobile/apk/bundle.json` pins artifacts, licenses, units, Rust targets.

### Ordinary app launch

The launcher resolves `MAIN`/`LAUNCHER` to `ShenkoActivity`, which calls the
existing `ShenkoNodeService.start` from the visible activity. The service enters
foreground state and owns the bridge and JNI node thread. The activity does not
create another runtime. Recreating or closing the activity leaves that service
alone; the Start node button requests the same service again. A fresh activity
launch requests service startup automatically. Android may refuse startup, stop
the service or kill the process; opening the app again is the ordinary user
entry after that event. This is not a guarantee of unattended restart or an
unlimited `dataSync` foreground-service lifetime.

The screen reports a start request, not native readiness. Open Shenko opens
`http://127.0.0.1:7860` in the user's browser; the node must actually finish
startup before that UI is available. A missing browser and synchronous Android
startup refusals are displayed. Native startup failure remains in the existing
service log. No permission, installer confirmation or incoming intent extra
changes service inputs or grants authority through this activity. Compilation requires SDK 36 for the pinned Dhizuku dependency. API 26 remains
the minimum; the service retains its existing API-specific foreground calls.

### Ordinary APK replacement

The launcher exposes **Install APK update**. Its private installer Activity
reads one document selected through Android's document picker once into a new
`0600` file under the app's private `filesDir` (bounded at 1 GiB) and records
the stored length and SHA-256. It keeps no persistent URI grant and does not
read the external path again. The authenticated device bridge drives the same
`ActivationController` through `activation_restart`, `activation_status`,
`activation_abandon` and `activation_session_state`.

Before any system session exists, the controller requires the candidate to be
this package, to advance the installed `versionCode`, to carry the installed
signing certificate, to ship `lib/<abi>/libshenko_android.so` for an ABI the
device would load, and to match the declared APK length/digest and native
member digest. A bridge-supplied candidate path must already be a regular file
inside the app's private data directory. The request digest is durable before
`createSession`; the bytes actually written into the session are hashed and
compared with the frozen digest before `commit`, and the stream is fsynced. An
identical repeated request observes the same attempt and never creates a
second session; different expectations under the same digest are refused with
`installer_attempt_identity_conflict`.

The authenticated bridge supplies the frozen expectations from its own update
plan. The local installer Activity derives package, version, signer and ABI
member facts from the document the user selected (plus the installed signer);
that binds the streamed bytes to the selected signed package, but it is not an
external frozen-build attestation, so it does not claim archive or release
provenance beyond the installed signing certificate.

Android retains installation authority and user confirmation. The app asks the
system for a user action where the platform supports it, posts the correlated
confirmation from its non-exported status receiver, and can open the same
system Intent from the installer Activity while that process still holds the
receiver-delivered Intent; otherwise the posted notification is the path.
Neither path confirms on the user's behalf or suppresses the OS dialog. On
API 26–30 the platform may complete a
same-signer update without a user action; that is the platform's decision, not
an app bypass.

Status is correlated by request digest, attempt ID, callback URI and OS
session; a callback that does not match exactly is ignored. A missing session,
a lost response, an interrupted `createSession`/record gap and any unenrolled
session stay Unknown: session enumeration reports IDs as facts but never
attributes an unenrolled session to a request by package name. Abandonment
targets only the exact enrolled session; absence of a session is not proof of
cancellation.

An accepted system callback is still only `PackageInstaller`'s statement. It
does not write the activation selector, advance an epoch, start a replacement
service, establish installed-APK/loaded-JNI identity or prove node readiness.
Those remain the package-activation contracts of
[X05/X16/X17](self-update.md#spec-41-12) and ordinary launcher/JNI Start.

`MY_PACKAGE_REPLACED` performs restart activation as a recorded *request*: the
new process reads the installed version and signer, matches an enrolled
successful attempt that does not already carry a restart record, writes that
observation into the attempt record, and asks the existing node service to
start. A missing match records
`successor_start_not_requested` instead of auto-starting; a refused
foreground-service start records `successor_start_refused`. Neither is node
readiness, and neither verifies the installed base APK digest or native member.

No root, Shizuku or Dhizuku grant is required or requested by this path. Its
prerequisites are ordinary app permissions, the user's Android "install
unknown apps" allowance for this app, and whatever confirmation the system
itself imposes.

Typed installer failures carry a stable condition token in `error.condition`
and as the message prefix (the Rust `BridgeError` keeps `kind`, `message` and
`retryable`, so the prefix is the token it retains): `installer_request_invalid`,
`installer_candidate_not_private`, `installer_candidate_absent`,
`installer_candidate_oversized`, `installer_package_mismatch`,
`installer_version_mismatch`, `installer_version_not_advanced`,
`installer_signer_mismatch`, `installer_abi_missing`,
`installer_native_manifest_invalid`, `installer_candidate_digest_mismatch`,
`installer_native_mismatch`, `installer_permission_denied`,
`installer_attempt_identity_conflict`, `installer_session_create_failed`,
`installer_stream_failed`, `installer_commit_unknown`,
`installer_session_unresolved`, `installer_abandon_failed`,
`installer_session_query_failed`, `installer_record_invalid` and
`installer_io`; a stale or mismatched system confirmation additionally reports
`installer_confirmation_stale`.

## 2. Node portability ([§5.4](nodes.md#spec-5-4))

The node core never gains OS gates: `shenko-node` uses only `cfg(unix)`
APIs, `dirs_next` falls back cleanly, and mobile-only behavior lives entirely
in `shenko-mobile` behind the `DeviceBridge` seam. On non-Android hosts the
spawned handlers receive `UnavailableBridge`, so every mobile execution
returns the **typed unavailable fact** naming the exact missing mechanism —
a desktop node can never pretend to hold this phone's OS grants ([§5.4.4](nodes.md#spec-5-4-4): a
copied conclusion is not the receiver's capability). Mobile handler kinds are
advertised through the bundled unit's `provides` list
(`mobile/apk/bundle.json`); no `units.rs` change is needed.

## 3. Authorities — parallel, combinable, no ladder

| Authority | Mechanism (verified upstream) | Identity caveat |
|---|---|---|
| `root_su` | Exec-form `su 0 ARGV...` (AOSP/LineageOS su execs argv verbatim; su implementations that only accept a shell command string report `typed_unavailable` — constructing a shell string is forbidden) | uid 0; user-managed allowlist |
| `shizuku_binder` | `Shizuku.bindUserService(UserServiceArgs, ServiceConnection)` + `IShenkoShellService.execJson` (rikka.shizuku api 13.1.5, Apache-2.0) | ADB-started ≠ root-started; probe reports the binder uid, never assumes equivalence |
| `dhizuku_owner` | `Dhizuku.newProcess(cmd[], env[], dir)` (Dhizuku-API 2.7.0, MIT) | Device owner is not root and not ADB; grants no app-private-data read |
| `accessibility` | User-enabled `AccessibilityService`: gestures, node tree, human-activity event feed | Only what the service can observe/dispatch |
| `normal_perm` | This app's own uid surface | Baseline |

The app-owned Shizuku user-service AIDL is a standalone Binder interface;
AIDL does not support Java-style interface inheritance. With the pinned
Shizuku API/shared 13.1.5, `execJson` keeps explicit AIDL method ID 0 (Binder
transaction 1) and the same descriptor and arguments. The lifecycle `destroy`
method is oneway with explicit ID 16777114, giving Shizuku's reserved Binder
transaction 16777115. It exits the dedicated Shizuku user-service process;
it does not stop the app process or replace the grant check/binding path.
Only this lifecycle method is oneway; execution keeps its existing synchronous
JSON result. Accessibility window-content capability is read from the actual
`AccessibilityServiceInfo`, including when the consumer holds the base
`AccessibilityService` type.

No "normal → Shizuku → Dhizuku → root" escalation path is encoded anywhere;
`auto` picks the strongest *granted* mechanism and reports which one was used
in `authority_used`.

## 4. Bridge protocol

- UNIX socket, filesystem namespace, same uid; one connection per round-trip
  so app-process death surfaces as a connect failure.
- Frame 1 (client→server): `{"version":1,"token":"..."}\n`.
- Server reply `{"ok":true}\n`, else `{"ok":false,"error":{kind,message,retryable}}`.
- Frame 2: one request JSON line, for example
  `{"version":1,"request_id":"...","op":"probe"}`, ≤ 64 KiB. The operation
  discriminator is a top-level string; operation arguments are siblings of
  `op`, not a second nested operation object.
- Frame 3: one response JSON line ≤ 16 MiB; errors carry `error.kind` in
  `typed_unavailable|denied|io|unsupported|timeout|internal`.
- Successful operation fields are at the response root alongside `ok`, for
  example `{"ok":true,"binding":{...},"authorities":{...}}`; there is no
  `result` wrapper. The Rust client retains those fields and the original
  error classification instead of replacing a successful response with null.
- Frames are UTF-8. The APK buffers bounded bytes until LF, then decodes the
  complete frame; splitting a multibyte code point across reads cannot alter
  text or argv. Malformed UTF-8 and a partial/oversized frame are not requests.
  The APK's response bound also counts encoded bytes, not UTF-16 characters.
- The filesystem listener is a bound `LocalSocket` wrapped by
  `LocalServerSocket(FileDescriptor)`. The latter borrows the descriptor;
  stop closes its retained `LocalSocket` owner, as required by the
  [Android API contract](https://developer.android.com/reference/android/net/LocalServerSocket).
- The token binds the **bridge service incarnation** (app process + service
  lifecycle). It is not a grant and never elevates any operation.

Ops: `probe`, `capability_list`, `screen_capture`, `input_batch`,
`shell_exec`, `db_snapshot`, `human_activity_after`, and the ordinary
replacement ops `activation_restart`, `activation_status`,
`activation_abandon`, `activation_session_state`. The Rust vocabulary is the
`BridgeOp` enum in `crates/shenko-mobile/src/bridge.rs`; Kotlin dispatch is
`DeviceBridgeServer`/`BridgeOps`.

All three shell mechanisms use the same process capture: stdout and stderr
are drained concurrently while the process runs, retaining at most 4 MiB of
each stream and discarding excess bytes while continuing to drain. Waiting
for exit before reading, or stopping the reader when retention fills, can
block an otherwise finite child on its output pipe. A normal completion keeps
its actual exit code; a process deadline reports `timed_out` and retires the
direct child. This is not proof that an arbitrary remote process implementation
or a detached descendant has terminated; device-side lifecycle acceptance
remains separate.

## 5. Plugin handlers (`crates/shenko-mobile`, UUID
`3b9c1a2e-7d4f-4e8a-9b15-6c2e8f0a1d34`)

| Kind | Honest contract |
|---|---|
| `mobile.device.probe/v1` | Facts only: authority states, OS/app versions, salted install-binding digest (never a credential). |
| `mobile.screen.observe/v1` | Sealed `MobileObservation` (PNG decode, pixel hash, bounds, secure flag). `revision` is a per-session monotonic u64 with the same comparability notion as the desktop computer-use revision. |
| `mobile.control.lease/v1` | Per-display-domain leases with epoch + takeover detection; epoch revocation invalidates queued input. |
| `mobile.control.input/v1` | Executes against a live, unrevoked lease; re-verifies grant; binds to a prior sealed observation by content digest. |
| `mobile.shell.exec/v1` | Frozen argv verbatim (no shell string), bounded output, timeout → `Interrupted`/Unknown effect. |
| `mobile.appdb.snapshot/v1` | [§24.5.1](mobile-runtime.md#spec-24-5-1) fact ladder (below). |

`drive()` is mirrored on the desktop computer-use backend: arm → execute →
T1 (evidence)/E1 (typed failure)/T2 (stale lease) recording via
`close_external_writer`, so partial failures keep their evidence path.

## 6. App-database facts ([§24.5.1](mobile-runtime.md#spec-24-5-1))

Separate, never merged: `file_located / file_readable / snapshot_recovered_copy
/ snapshot_consistent / plaintext_verified / structure_interpretable /
semantics_verified`, plus `KeyMaterialState` (key *material* availability is a
fact about material, independent of ciphertext readability).

- A raw db+wal byte copy is **never** `snapshot_consistent`.
- Only the rusqlite **backup API** on a source directly readable by the node
  uid can yield `snapshot_consistent` (the bridge returns
  `direct_readable_path` and the node runs backup itself), and only when no
  companion rollback image was copied.
- Otherwise the copied set is analyzed (SQLite header probe, `PRAGMA
  quick_check` through a readonly open) and reported at best as
  `snapshot_recovered_copy` with explicit concurrency uncertainty.
- Decryptability or semantic completeness is **never** claimed without the
  actual plaintext evidence. This plugin never extracts keys.

## 7. Honest gaps

- Host-side checks cover the Rust socket protocol and the actual shared Java
  frame/process-capture implementation on a native JVM. They do not exercise
  the Android service, the full APK build, Binder grants or a real device.
  The development container currently lacks the Android SDK/NDK and Gradle;
  the proof recipe in [section 8 below](#8-native-proof-recipe-verification-gate) remains required before claiming on-device support.
- `MediaProjection` pixel capture and app-supported export adapters are not
  bundled; without a shell-grade authority, `screen_capture` reports
  `typed_unavailable` rather than synthesizing pixels, and `app_export`
  reports `unsupported`.
- `shenko-node` network exposure on-device is the UI server port only; there
  is no outbound assumption beyond the existing channel adapters.
- The ordinary-replacement installer is source only. No Android target was
  compiled here and no emulator or device was used, so notification delivery
  of the system confirmation, `PackageInstaller` callback extras and session
  enumeration behavior across API 26–36, foreground-service start refusal
  after `MY_PACKAGE_REPLACED`, and the system's own confirmation policy
  (especially API 26–30 updates that the platform may complete without a user
  action) remain unverified. Installer success is never treated as
  installed-byte or loaded-JNI verification.

## 8. Native proof recipe (verification gate)

1. `cargo check -p shenko-mobile -p shenko-android-shell` and full workspace
   `cargo test` on desktop (CLI lib/bin both build; existing tests moved into
   the lib target keep passing).
2. `cargo ndk -t arm64-v8a -o mobile/apk/app/src/main/jniLibs build --release
   -p shenko-android-shell` (needs NDK + cargo-ndk).
3. With a compatible Gradle installed, run `gradle :app:assembleDebug` from
   `mobile/apk` (AGP 8.7.3, Kotlin 2.0.21, minSdk 26); the repository does not
   currently bundle a Gradle wrapper.
4. Install on an emulator/device (API 26+): open Shenko from the launcher, confirm
   the node thread reports startup, `device_bridge.sock` exists, and
   `shenko identity` over the UI port answers.
5. Probe path: run a subject step asking `mobile.device.probe` with no
   grants → every authority `typed_unavailable` with reason; grant Shizuku →
   probe shows `shizuku_binder` available with binder uid; execute
   `mobile.shell.exec` argv `["id"]` → sealed record with exit code and
   bounded output.
6. Adversarial: revoke Shizuku mid-lease → queued input reports
   `external_takeover_revoked_lease`; db snapshot of an app whose db is not
   directly readable → `snapshot_recovered_copy` with uncertainty, never
   `snapshot_consistent`.
7. Installer: build a higher-version, same-signer APK; from the launcher choose
   it, grant this app the Android install permission, request installation and
   confirm in the system dialog. Verify one session is created and streamed,
   the attempt record reaches `success`, and `MY_PACKAGE_REPLACED` records
   `successor_start_requested` or `successor_start_refused`. Repeat the same
   request → no second session; cancel an enrolled session → the outcome stays
   Unknown without a terminal callback; a foreign-signer, downgraded or
   wrong-digest candidate is refused before `createSession`.

<a id="spec-24-5"></a>
<!-- migrated-contract: SPEC:24.5 -->
## 24.5 移动 OS 感知与执行均为插件，APK 是发行组合

2026-10-26 用户要求：“这种都是以插件形式实现的要。但是打包 apk 版的时候可以自动 bundle 上这些插件而已”。这是尚待实现和验证的设计，不声称当前 APK 或任何手机已经具备这些能力。

Android/iOS 权限感知、无障碍、通知与应用适配、文件/数据库观察、root 执行、Shizuku、Dhizuku 接入全部通过可安装、替换、停用和更新的插件实现；不为平台另造主体或将这些后端硬编码进核心。APK 可以默认 bundle 一组 Android 插件作为发行组合，仍保留单元身份和版本：**已 bundle ≠ 当前可用 ≠ 已获 OS 授权**。iOS 使用其真实开放的接口与权限，不能把 Android 的无障碍、通知、root 或管理接口直接视为 iOS 的等价能力。

Root 是用户偏好的可选增强，不是 Shenko 启动、加入或提供智能能力的前提。无 root 时继续使用实际可得的普通系统权限、应用接口、无障碍或其他适配；缺少某一路径不把整个 Node 判为不可用。插件观察当前 OS/应用版本、服务状态、实际身份和返回结果，记录可用、未知、失败及重新验证的条件。未知允许调查和尝试，不凭设备标签硬拒绝，也不声称真实系统限制已经消失。

| 接入插件 | 上游机制与本产品拟用范围 | 必须保持的区别 |
| --- | --- | --- |
| Shizuku adapter | 通过由 ADB 或 root 启动的服务，借 Binder 代理访问相应系统 API | ADB 与 root 身份能力不同，随系统版本和实际服务状态验证；不是所有应用数据的通行证 |
| Dhizuku adapter | 通过其 API 代理/共享 DeviceOwner 能力，用于实际支持的设备管理操作 | DeviceOwner 不是 root，也不等于 ADB；管理能力不自动带来任意应用私有数据明文读取 |
| Root / native execution adapter | 使用该节点实际存在的 root 能力进行观察和执行 | 获得 root 不证明每个加密库、硬件绑定数据或应用格式都能解析 |
| 普通权限、无障碍、通知及应用 adapter | 在对应 OS 实际提供的接口中取得观察或完成操作 | 各路径并列可组合，不假设层层升级即可得到全部能力 |

Shizuku 与 Dhizuku 不是“普通权限 → Shizuku → Dhizuku → root”的权限阶梯。具体接入、启动与授权状态由插件如实发现；可利用的机制与它们实际能做的事分别说明。上游机制静态核查于 2026-10-26：[Shizuku README](https://github.com/RikkaApps/Shizuku/blob/b844bc491f1790c72328e1a8e5b2349f8978f0ea/README.md)、[Dhizuku README](https://github.com/iamr0s/Dhizuku/blob/ac783ee7a5cfe4b87c1c07747c13b012c0f5822a/docs/README.md)。这些资料不是 Shenko 已完成集成的证据。

<!-- /migrated-contract: SPEC:24.5 -->

<a id="spec-24-5-1"></a>
<!-- migrated-contract: SPEC:24.5.1 -->
### 24.5.1 自有应用 SQLite 观察与自主风险判断

用户希望在自己的手机上尽可能读取应用数据，包括微信、QQ 等应用的 SQLite 数据库。将其保留为应用适配插件的设计目标；针对具体 OS、应用/数据库版本、进程身份、实际权限、加密与密钥可得性、文件可达性和解析能力逐项验证，不能承诺任意应用数据库均能明文读取。文件可读、可解密、结构可解释、语义完整是不同结果；没有取得正文时不伪报已经理解数据库内容。

适配器优先考虑低副作用的一致性只读快照或应用支持的导出，再在副本上分析；识别 SQLite WAL/并发写入等一致性因素，不能把随手拷贝一个活跃主库文件当作完整快照。可行时复用 [SQLite Online Backup API](https://www.sqlite.org/backup.html) 等一致性机制，方法仍须适配实际格式和可用连接。这是让主体按风险、收益、资源成本与后果自主选择的工程建议，不是禁止探索其他方法或新增人类审批的硬 gate。

观察保留采集时间、应用/格式版本、方法、缺失与不确定性，支持后续撤回误判和重新分析。可信本地节点可依既有同步合同共享认知，但复制数据或结论不证明接收端已经获得该手机的 OS 权限。此次设计修订没有读取私人数据库、提取密钥、安装插件或变更任何设备权限。

<!-- /migrated-contract: SPEC:24.5.1 -->


---

<a id="mobile-agent-extension-20261205"></a>
## Android 端侧 Agent 能力扩展（2026-12-05，新增目标合同）

**来源与地位。** 用户于 2026-12-05 要求根据开源端侧 Agent 的实践，谨慎补齐 Shenko 的后台独立操作 App、Root/系统级执行、结构化 UI 与视觉协同、可靠任务恢复、Android 原生入口和事件，以及可选本地推理。以下是**待实现、待验证的增量合同**，不是当前 APK 的功能声明。保留上文 §24.5/§24.5.1、迁移锚点、既有需求 ID、已封存操作字节和原始运行事实；竞品只提供设计启发，不替代实际源码、许可核查或真机证据。

**Why。** Shenko 要成为同一个持久主体在手机上的真正感知与执行者，而不是只会从另一个节点通过 ADB 点击手机的客户端。**不得为 Android 再造 PhoneNode、第二主体决策循环、独立记忆或任务真相源。** Android 特性经原有 Cordis 单元生命周期、能力目录、钩子图和 NativeTaskHandler/Store 接入，主节点仍可把有限执行委派到手机。Root 是可选增强；普通授权、Accessibility、Shizuku、Dhizuku、Root 继续是并列、可组合而不可等同的 authority。区分 bundled、installed、OS-authorized、live available、effect observed。

### A. 现有截图和控制链路的正确性（优先修复）

1. **按操作选择真实 authority。** 对 shell、截图、输入、应用文件和 UI 能力分别探测实际 UID、grant、SELinux/访问条件、目标 display、输出路径可写性和当前版本。`auto` 依据这次操作能否完成来选路径，不能仅按“Shizuku 存在”或“手机有 Root”推断成功。ADB 启动的 Shizuku 通常不能直接向 APK 私有 `filesDir` 写截图；首选经核验的 `screencap -p` 标准输出、受管传输流或对执行身份可读写的暂存路径。执行成功但退出非零、无有效帧、被拒绝、超时都必须保留原错误和真实身份；不能静默切成另一条路径并把失败抹去。
2. **显示 ID 端到端绑定。** `display_id` 不是回显用的标签：真实截图和输入必须作用于请求的显示，或报告 `unsupported/typed_unavailable`。不要把主屏硬编码为所有设备上的 0，也不假设所有 ROM 的 `input`/`screencap` 均支持同一多屏参数。记录实际使用的 display、尺寸/密度/旋转、坐标空间、时间、capture/input authority；不能截了物理屏却称为虚拟屏。
3. **截图及受保护内容。** 真实 PNG/流经原有证据 Store/CAS 封存；高分辨率内容可采用有界分块/对象引用，不能因当前 bridge 的 16 MiB JSON/base64 限额被悄悄截断。对黑帧、缺帧、遮挡、锁屏、`FLAG_SECURE`、权限撤销区分“观察到什么”和“为什么”；无法证明的状态记录 Unknown，不能一律写 `secure_display: false` 或声称已得到受保护窗口。`MediaProjection` 仅在真实 OS grant 与适用前台服务条件下用于采集，**不自动获得其他 App 的操控/独立显示能力**。
4. **控制结果是逐项事实。** 沿用 observation 绑定、lease/epoch、输入前重新核验与人类接管检测。输入 transport ACK 不等于目标 App 已处理；批次部分成功、UI 中途变化、超时、返回丢失都要保留逐项事实及未证实的 Unknown，不能自动从第一步重放可能有副作用的点击、发送或 shell 命令。

**现状差距（2026-12-05 源码观察）。** 当前 `BridgeOps.screenCapture` 接收 display ID，但下发的 `screencap -p` 没有对应显示参数；`BridgeOp::InputBatch` 不带目标 display；现有截图流程在 APK 私有目录创建文件并交给外部身份写入，尚未证明跨 UID 可写。这些是需要修正的实现点，而不是已完成声明。

### B. 后台独立显示、应用驻留与 Root Sidecar

1. **三种会话绝不可混淆。** 区分 physical-screen、independent-interactive-display 和 projection/mirror-capture。独立后台屏必须实际创建可交互 display，把测试 App/Activity 放进去，从该 display 获取画面、向相同 display 输入，并确认不会抢走主屏的人类焦点；只建立 `MediaProjection.createVirtualDisplay` 的屏幕镜像不算完成。普通 `DisplayManager` 的 private display/owner/Activity 启动限制，和仅 Root/系统服务可能获得的能力，均按设备实际探测。Root 也不保证每个 ROM 都能把第三方 App 放入虚拟屏。
2. **会话身份与失效。** 新能力的冻结操作至少绑定 `{node_binding, display_id, display_generation, display_role, session_id, control_domain, viewport, rotation, authority_binding}`；display ID 可能复用，因此同时绑定创建 generation 和 Sidecar/OS 进程 incarnation。创建、投放 App、截屏、结构化 UI、输入、尺寸调整和关闭要用相同会话身份。显示被回收、切屏、旋转、窗口重排、Sidecar 崩溃或 authority 更换后，旧 observation/lease 均失效。只有真实 OS 行为证明两个 display 输入/焦点互不影响时才准建立两个独立 writer domain，否则沿用同一个冲突域，避免伪造并发安全。
3. **Sidecar 是可替换执行插件，不是主体。** 需要 Root/系统 API 的 display、Surface、Activity/输入控制可由受管理的 Android Device Sidecar 实施；Sidecar 必须由明确授权的 OS 身份执行，只接受与本设备/安装/请求身份绑定的本地通信，保留可核验的版本/摘要、执行者 UID、启动/终止/升级代际、资源所有权和关闭回执。沿用原 Store 的 T1/E1/T2 及只读对账：进程死亡、更新和网络中断不得抹去 Unknown；bridge token 不是系统授权，也不能开放不鉴权的公共执行端口。
4. **不抢主屏是硬验收场景，不是默认保证。** 对 Android 11–16 的焦点、锁屏、IME、热限制、厂商 ROM 和目标 App 多屏限制单独验证；不支持时报告真实不可用及重试/恢复条件。用户/主体选择后台屏后**不得静默改在物理屏点击**；只有根据真实可用性重新决策并且符合原授权语义才可更换路线。关闭必须释放 Surface、窗口、进程、输入、lease、pending 任务；清理失败仍是有来源的事实。

### C. 结构化 UI 优先、视觉兜底、Unicode 输入

1. **独立语义投影。** 可新增 `mobile.ui.snapshot/v1`，在系统实际授予的 Accessibility/窗口范围内提供元素角色、类型、bounds、显示/窗口/包身份、可点击/可滚动/可编辑状态、可见性、焦点、支持动作和必要可访问文本；记录采样时刻、遍历上限、缺失/截断及窗口 generation。节点句柄仅对这次 window/display observation 有效，不把 resource-id、位置或文本当作永恒稳定 ID。**保持既有 `node_tree_fingerprint` 仅以摘要穿越桥的合同不变**；带文本的新语义投影要作为独立、显式声明数据范围的能力，不通过旧指纹响应偷偷夹带正文。密码、系统保护窗口、权限外内容不凭空可读；文本的留存和跨设备分享遵循既有原始经历、权限与隐私合同。
2. **可验证的语义动作。** `mobile.ui.perform/v1` 可在重新核验显示、窗口、节点与 lease 后调用真实支持的 click、focus、scroll、set-text 等动作，再通过新观察确定效果。不可访问的自绘界面、游戏、Canvas 和复杂 WebView 可回退已真实获得的像素 + 视觉推断 + 现有 `screen.observe/control.input`，并标清这是推断，不是 OS 节点事实；同像素不同节点树时不可盲用旧句柄。
3. **中文与复杂文本不是 `input text` 的承诺。** 提供版本化 Unicode 输入能力（可合入控制插件或用 `mobile.input.text/v1`），优先使用目标真实支持的 `AccessibilityNodeInfo.ACTION_SET_TEXT`、`InputConnection.commitText` 或获授权的专用 IME；验证中文、多行、emoji、组合字符、光标、焦点/输入法切换。剪贴板可作为受管后备但要记录覆盖和恢复事实；不能把 shell 的 ASCII 文字输入 ACK 充当中文已落地。安全或不可观察的目标应保留 `unverified/Unknown`，而非回显密码/私密文本伪造成功。
4. **成本与插件替换。** UI 元素定位/滚动/输入/等待等是可发现的通用能力；不把 App 包名或模型名字写进内核分派。不具备节点时才使用视觉兜底，并记录截图帧数、延迟、推理 token 与失败率，供主体及可替换策略选择。

### D. Android 后台运行、持久化与跨节点恢复

1. **合规寿命而不是 `START_STICKY` 幻觉。** 当前 APK `targetSdk=35`、`ShenkoNodeService` 使用 `dataSync` 前台服务；Android 15 起目标 API 35+ 的该类型后台 FGS 累计有 **6 小时/24 小时**限制，超时需处理 `Service.onTimeout` 并及时停止。将真正用户可见的交互、需 FGS 的任务、周期/可延期工作和有授权的 Root 常驻执行分别按真实条件选择。不能把 WorkManager 视为无限常驻；Android 16 的 JobScheduler/长 Worker 配额亦要验证。Root-owned 宿主是可选部署模式，不代表 APK Service 仍活着，更不能假定豁免 Android 的每一项系统限制。
2. **唯一主体与恢复入口。** Activity、系统分享、通知、Quick Settings、助手、开机、Worker 和 Sidecar 都只能生成已绑定的输入/启动请求，不能各自新建主循环或并行写 Store。恢复必须复用安装选择/authority fence/owner lock；区分 requested、starting、ready、blocked、suspended、recovering、stopped 和 unknown，记录系统拒绝原因。`onDestroy`、`MY_PACKAGE_REPLACED`、JNI 调用返回、通知仍显示均不等于 native thread 或全部外部动作已停止/已恢复；需真实 join/清理及 generation 见证。
3. **原任务续作而不是副作用重放。** Doze、省电/温控、后台启动拒绝、强杀、断网、无模型、Root grant 撤销、APK 更替和重启期间，原 task/attempt 身份与副作用证据仍保留。恢复先观察/对账再接续，结果 Unknown 的点击、消息发送、shell、安装不得自动重试。当 Android 执行能力不可达时，连通域可依据[节点选主合同](nodes.md#spec-5-4)在真实在线节点接续可迁移的主体工作；其他节点并不自动继承这台手机的权限。重连时合并经历与结果，禁止借“恢复”产生第二个决策权威。
4. **真实就绪及能耗信息。** UI 与 capability probe 区分服务请求成功、原生启动、Broker/模型可用、显示/无障碍可用和任务完成；报告最后探测时间、权限/电量/温度/存储/网络状态，不以一个固定通知伪装全部 ready。

### E. 原生系统参与、事件触发与可选本地模型

1. **薄原生宿主。** 既有 Proto-UI 对话、Inspect、文件、时间线仍是用户交互的主投影；Android Activity / 系统通知、Quick Settings tile、分享目标，以及可选默认助手、语音/悬浮入口，仅提供平台需要的原生承载、任务控制和状态，不再造 Kotlin 聊天真相源。每个入口必须基于 OS/API 和用户已授予的能力；无权限不能声称已接管系统助手或后台悬浮。暂停/接管/取消走现有任务所有权、撤销与效果回执，不能仅 kill 进程就声称任务撤销。
2. **系统事件经既有 ingress。** 通知、分享、快捷操作、日程触发、网络/电量变化及已授权 App 接口可由可选插件接入；每条输入至少保留 `{source_app, source_event_id?, node_binding, observed_at, ingress_id, grant_scope, payload_ref, dedup_basis}`。原事件缺少稳定 ID 时显式说明去重只能近似，不能混并相似消息或反复派发副作用；撤销权限后停止新采集。未被主体处置的输入按现行 Deferred 合同保留，不被 Android 宿主自行判为 Ignored。授权来自真实 OS/拥有者设置，不额外创造逐操作的人类审批流程。
3. **可选离线推理。** APK 可选择安装真实本地 provider/小模型作离线轻量任务，也可仅作为执行节点连接已授权远程推理。模型、端点、上下文、资源/温度和隐私事实进入现有 Broker/Node 能力与 admission；没有某个 GGUF 或指定模型不影响手机加入节点。断网且没有可用模型时明确 blocked，但已封存任务、回放/导出/诊断继续可用；不能伪称已有本地模型。

### F. 版本、验收与开发边界

**拟议的能力命名，均非已实现声明：** `mobile.display.session/v1`、`mobile.ui.snapshot/v1`、`mobile.ui.perform/v1`、`mobile.input.text/v1`、`mobile.system.ingress/v1`、`mobile.system.entry/v1`。实施时可根据现有插件合同确定注册名称与版本，但新增或改变冻结参数语义必须版本化；不能让旧 `android.control.input` 任务字节在升级后按新规则重演。拒绝保留现有 `BridgeError` 的 kind/message/retryable，并附稳定、可诊断的条件、实际 authority 与 display 绑定；不以成功回执替代未支持状态。

| 验收 ID | 可判定场景与结果 |
| --- | --- |
| MOB-AG-01 | 无 Root/无 Shizuku、仅无障碍、Shizuku(ADB 身份)、Root 四组：每个 probe 与动作展示真实 grant/UID/效果；Android Node 无 Root 仍可启动。 |
| MOB-AG-02 | 跨 UID 截图、非零退出、权限拒绝、大帧、显示 ID 与旋转：证据对应被请求的真实 display；不能写入 app-private 路径时不会假成功或无声降级。 |
| MOB-AG-03 | 在真正独立虚拟屏启动并操作测试 App，人在物理屏同时操作；显示被毁、Sidecar 重启、锁屏/焦点争用后过期 lease/坐标拒绝。无法支持时不冒充后台屏，也不偷偷操作主屏。 |
| MOB-AG-04 | 原生控件语义定位/点击/滚动与自绘屏视觉兜底；同像素但节点树变化拒绝过期操作；安全/不可访问内容不虚报已读。 |
| MOB-AG-05 | 中文、多行、emoji、组合字符、输入法/光标变化、用户接管、剪贴板后备：区分指令 ACK、目标已改变和无法核验；部分效果不重放。 |
| MOB-AG-06 | Android 14/15/16 的 FGS 时限、Job 配额、Doze、强杀、重启、APK 替换、无模型与网络中断：同一任务/效果仍可对账，不能启动第二主体。 |
| MOB-AG-07 | 分享/通知/磁贴/助手入口的实际 OS grant；重复事件、撤权、离线入队、Deferred/恢复都能从既有 ingress 追溯。 |
| MOB-AG-08 | 手机本地模型可用/不可用及跨节点接续：能力目录、模型身份、单主体选主、移动 OS grant 与效果记录各自真实，不凭空复制授权。 |

**验收分层与记录。** 用 SDK/NDK 的可重复 APK 构建和 API 26–36 测试验证语义与兼容；至少在一台 Root Android 14–16 真机核验多显示、Shizuku 身份、IME、锁屏、后台寿命及强杀后的恢复；Android 11–13 的虚拟屏/焦点限制另行实测，不从 Android 15/16 成功外推。对每项记录 APK/Sidecar/插件摘要、设备/API/ROM、Root 管理器与实际 UID、授权快照、display ID+generation、网络/模型、原始日志、Store/E1/Unknown 和重开事实。平台机制测试、真实模型行为、长跑能耗与本机推理性能必须分开，模型效果按[行为对比合同](../development/local-model-behavior.md)做启用/禁用插件对照。

**实施顺序不是审批关卡。** 先修截图/输入 display 与 authority 事实、可复现 Android 构建和真机验收；其次处理后台生命周期/恢复；再实现 Sidecar/虚拟屏和语义 UI/Unicode 输入；最后接入原生入口、事件和可选本地模型。各增量用小 PR 或有真实依赖的 stacked PR；本节没有创建实现、修改应用权限、连接任何手机或证明功能已完成。

**官方 API 依据（仅说明 OS 约束，非产品验收）：**
[Foreground service timeouts](https://developer.android.com/develop/background-work/services/fgs/timeout)、
[Android 16 FGS/Job changes](https://developer.android.com/develop/background-work/services/fgs/changes)、
[WorkManager long-running workers](https://developer.android.com/develop/background-work/background-tasks/persistent/how-to/long-running)、
[DisplayManager virtual display restrictions](https://developer.android.com/reference/android/hardware/display/DisplayManager)、
[MediaProjection capture semantics](https://developer.android.com/reference/android/media/projection/MediaProjection)、
[AccessibilityService window access](https://developer.android.com/reference/android/accessibilityservice/AccessibilityService)。
