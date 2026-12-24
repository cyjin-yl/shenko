# Remote seats — functional contract

**内核定位。** 参考插件，登记在能力架上，建立在[内核合同](kernel.md)的[内核 5](kernel.md#kernel-5)、[内核 6](kernel.md#kernel-6)与[内核 7](kernel.md#kernel-7)之上。远端座位上结果未知的操作先对账，不盲目重发。

[§17](remote-seats.md#spec-17)、[§17.5](remote-seats.md#spec-17-5)、[§35.5](remote-seats.md#spec-35-5)、[§41.11](remote-seats.md#spec-41-11); carries PR127 (native SSH transport) into
installed task authority. Work package: `architecture-remote-seats-20261101`.

## What a seat is

A `TaskSeat` is a stable product identity for one remote-agent work position
(Store `seat_records`). A tmux pane id or an SSH target is only its current
*location*, never its identity. When work moves, the old record is retired
and a new record names it via `supersedes`; history is never rewritten.

## Installed native children

| kind | effect | durable facts |
| --- | --- | --- |
| `ssh.exec` v1 | one exact remote command over the PR127 transport (`native_transport::execute`) | frozen input, observation receipt (stdout/stderr/exit/interruption) |
| `ssh.pty` v1 | one live PTY seat: register seat, acquire v2 lease, attach adapter to `SeatRuntime` | seat record, v2 lease, attach receipt |
| `omp.seat` v1 | launch and attach one managed OMP RPC seat | seat record, v2 lease, attach receipt |
| `claude.seat` v1 | launch and attach one managed Claude Code control-protocol seat | seat record, v2 lease, attach receipt |
| `seat.observe` v1 | one observation of an attached seat | every reported question is a `seat_questions` row before the observation returns; `durable_only` status when no live seat is attached |
| `seat.respond` v1 | one answer to one open durable question | one `seat_answer_decisions` row per decision attempt, the exact effect digest, and the closing evidence |
| `seat.fleet` v1 | bounded read-only inventory, optionally filtered by task | original operation and CAS receipt of the durable records plus current transport observations |

All seven follow the product's at-most-once contract: freeze the input to CAS,
arm the exact operation id (`arm_external_operation`), effect once, observe
with evidence. Reconcile is query-only; a crash after T1 never re-sends a
command, re-opens a PTY or re-answers a question.

### Managed transport lifecycle implementation

The seven installed handlers compose their existing registration directly
into one Cordis generation journal, rather than spawning independent resident
Fibers. Its teardown
closes `SeatRuntime` admission and awaits the owned transports; a failed join
is reported through the existing lifecycle diagnostics, never converted into
a clean Start shutdown. A replacement generation constructs a fresh runtime.
Retained handles from the closed generation cannot attach new seats, and a
second attach cannot silently replace a live transport at the same location.

OMP and Claude stdout/stderr readers retain protocol state only. Their shared
process owner retains the child, stdin and both reader handles, so an EOF
reader no longer keeps the child alive through an `Arc` cycle. Explicit close
wakes a blocked original write, stops and reaps the child and joins both
readers with finite waits. An observed close error is retained in the owner
before another wait or removal of the original handle, so cancelling a
closer cannot let its retry misreport a failed barrier as clean.
A cancelled or failed write keeps its original
native request id, when present, and complete wire digest as `Unknown`;
subsequent frames cannot append to a possibly partial JSON line. A refusal
before writer admission is `NotSent`. Neither write/flush nor local process
cleanup proves remote acceptance, completed coding or a settled session.
Decoded OMP response frames, including their original ids, remain in the
bounded in-memory event tail after close; this tail is not a durable response
ledger or automatic recovery mechanism.

The PTY owner also retains its pump handle until join is observed. Closing
uses a separate notification that can interrupt SSH write backpressure,
instead of waiting behind the same command queue. Cancelling a close caller
does not discard the pump owner. The channel-close send, drain and local
session-end observation have finite waits. A failed pump or unobserved local
session end remains an explicit close error with the available observation;
queued input stays unconfirmed. Local session termination does not prove the
remote process stopped or an answer took effect.

These are implementation changes, with five new lifecycle checks awaiting
Rust execution at this checkpoint: three real child/pipe checks using a small
Python protocol fixture, plus a cancelled-closer check using the existing real
SSH packet fixture and one actual Cordis owner restart/dispose/reinstall check
for all seven native registrations. The existing fleet journey also checks
closed-generation admission, making six new or extended scenarios in this increment. These are
not actual OMP/Claude coding evidence, a new
`seat.submit` capability, a companion that survives controller restart, or
proof that a coding agent's internal inference shares the Broker budget.
The direct-child owner does not claim to terminate arbitrary descendant process
trees. Original seat/operation facts and query-only recovery remain unchanged.

### Fleet observations

`seat.fleet` takes `{}` to discover the registered seats, or
`{"task_id":"<uuid>"}` to filter by owning task. It returns at most 32 newest
seats in deterministic order, with `truncated` when more records exist. The
query selects its bounded page before counting questions, and the runtime
probes only the returned seats, not the truncation witness. Each entry
contains its durable `seat_id`, owning `task_id`, adapter name/version, credential-free location
summary, status and open-question count, plus the capability flags the
attached adapter declared (`SeatAdapter::capability`). A durable-only seat
carries no capability flags when it has no attached adapter: the durable
record does not attest what an adapter can do, so the store never invents
them. An attached adapter's declaration remains visible when its transport
is dead or unknown; the flags describe its implementation, not current
liveness, protocol readiness or write authority. Retired and superseded records remain
visible; inventory does not silently drop history. Managed-process arguments
and session anchors are excluded from the location summary.

The runtime observes only transports already attached to it. `transport_live`
is `true` or `false` after a successful adapter check, and `null` when that check
fails or reaches its 500 ms deadline. An unattached record has
`transport_live: false` and `durable_only: true`; this says no local transport
is attached, not that a remote process is dead. `last_observed_at` is set only
after a successful current transport check. A durable record alone carries no
observation timestamp. `durable_only` is also true when a probe is unknown:
only `transport_live: true` contributes a confirmed live transport fact.

The inventory never attaches a transport, starts an agent, acquires a writer
lease, sends input or records a new question. Its native operation has
`EffectStatus::None`. Reconciliation returns the original settled receipt;
an unfinished read may take another snapshot using the original sealed task
selector, without creating transport effects.

The model discovery measurement lives in
`crates/shenko-exec-host/tests/seat_fleet_behavior.rs`. It runs the product
subject, broker, parser, native dispatcher and original CAS receipts in fresh
installations. Its natural task does not name the handler or provide a task
UUID. The observed Coder 390 run (`swift-qwen3.8-27b-nvfp4`) returned complete
inventories in 3/3 installed trials, compared with 0/3 when absent; all 3
unrelated-task trials avoided the fleet handler. These are bounded discovery,
inventory and committed-consumption observations. Final answer semantics,
remote control and long-term reliability are separate acceptance questions.
The [validation record](../evidence/seat-fleet-native-20261111.md) binds these
observations to their source, original receipts and retained evidence limits.
Set the explicit model endpoint/name and `SHENKO_USE_LOCAL_MODEL=1` to run the
measurement; ordinary offline runs skip it. Original Store/CAS and failed or
unstarted trials are retained beneath `SHENKO_SANDBOX_ROOT`.

## Writer lease v2 ([§17.1](remote-seats.md#spec-17-1) 单写者)

`SeatLeaseRequest { lease_id, seat_id, holder_task_id, lease_epoch (>0),
fence_capability }` commits `SeatLease { schema_version: 2, lease_epoch,
fence_capability, legacy_writer, ... }`. `check_seat_write` refuses stored v1
rows (`seat_lease_legacy`) and non-current or non-fence leases with typed
errors. Relocation retires the predecessor and ends its lease in the same
commit; the successor is a new record, so stale bindings break instead of
ageing.

Admission binds the lease to the seat's own durable owner
(`SeatRecord.task_id`): a holder that names another task is refused with
`seat_task_mismatch`. A new acquisition's `lease_epoch` must exceed every
previous acquisition on that seat, including ended leases after release,
human takeover or restart. Otherwise `seat_lease_epoch_regression` leaves
all lease facts unchanged. Only the owner with a strictly greater epoch
takes over, and a displaced current lease ends as `Superseded`.

The acquisition identity binds all request fields: replaying the same
`lease_id`, seat, holder, epoch and fence capability returns the original
lease, including its ended state. Changing any acquisition field under that
identity is `seat_lease_identity_conflict`. Existing historical leases are
retained; write admission also checks their holder against the durable
seat owner, so an older foreign-holder row cannot acquire write authority.

The decision's authority snapshot travels with the effect: `SeatWriteFence { lease_id,
lease_epoch, fence_capability, seat_id, seat_incarnation, task_id,
task_revision, question_id, question_revision, question_record_revision }` is
handed to the adapter that performs the write. The durable claim and arm
compare the current Store bindings before transport runs. Neither check holds
an exclusion against a concurrent Store change through the actual write;
carrying the epoch is not a continuous writer fence. Managed pipe writes,
PTY queue admission and native tmux input retain that implementation gap.

## The respond contract ([§41.11](remote-seats.md#spec-41-11))

`Store::commit_seat_answer_decision` is the **pre-effect claim**. It runs
before any input reaches the remote side and compares every version the
decider actually read:

| expectation | refusal when it moved |
| --- | --- |
| `question_revision` + `question_record_revision` | `stale_question` |
| `seat_incarnation` + `seat_revision` | `seat_location_changed` / `stale_task` |
| `task_revision` | `stale_task` |
| `lease_epoch` | `stale_authority` / `seat_lease_ended` |

The stored decision must carry the same expectation and fence capability that
the claim validated. `arm_seat_answer_decision` rechecks that committed scope
inside its IMMEDIATE transaction: the exact question revision produced by
the claim, the active seat's identity/incarnation/revision, current task
revision, and the original current lease's epoch, capability and acquisition
incarnation. A change between claim and arm refuses before recording an
operation or effect digest; it leaves the committed decision and question
facts unchanged. An unchanged arm still records the exact operation/digest,
and an already armed decision is never armed again after reopen.

The Store-only journey
`answer_arm_rechecks_the_committed_scope_after_another_store_handle_changes_it`
adds five windows: unchanged arm/reopen, another handle changing incarnation,
another handle changing task revision, lease termination, and contradictory
claim expectations. This source checkpoint has not executed that journey;
it needs the integrated candidate's Rust CI. It does not establish actual
seat I/O, native task admission or the continuous transport fence above.

The accompanying outcome correction preserves uncertainty through the guarded
tmux and durable-answer paths. A timeout, non-Exited outcome or executor
diagnostic keeps the complete `ExecFailure`, even if its exit code resembles
a target-side refusal. The tmux response retains the original execution ID,
stdout/stderr and reconciliation diagnostic; a successful Unknown close also
retains that detail in the durable decision. If an adapter errors after arm
and durable close then fails, the runtime returns the original Armed decision
and Unknown response. The native handler therefore retains `EffectStatus::Unknown`
instead of treating that failure as a pre-send `EffectStatus::None`.

The additional checks cover Unknown classification with an explicit NotSent
control, an Unknown result carrying a reserved guard exit, and a real Store
with a controlled local append, failed close and refusal to resend after
reopen. Including that explicit NotSent control and the five arm windows above,
the combined increment has nine distinct scenarios. No additional scenario is
introduced by the E1 compilation fixes.
These checks have not yet run for this integrated source; the controlled
append is not evidence of real tmux or SSH receiver behavior.

On success the question becomes `decision_committed`, so a second decision for
the same question is refused (`seat_question_not_open`). The only exception is
a previous decision that ended `not_sent` — the remote provably never applied
it — so a *new* decision id may be made.

The runtime then runs the SPEC order, one durable fact per step:

1. **commit** the decision (`decision_committed`).
2. **plan** the exact bytes (`SeatEffectPlan { transport, payload, digest,
   summary, question_key }`). No mapping without evidence → nothing is
   written and the decision ends `not_sent`.
3. **preflight** the live state: the adapter re-reads the *current* protocol
   or screen state, never the observation the decision was made from. A
   refusal is typed (`question_gone` vs `state_changed`); a question that is
   gone is closed as `externally_resolved`, a changed state only refuses this
   write and returns the question to `open`.
4. **arm** the effect (`Store::arm_seat_answer_decision`): the digest and the
   carrying operation are recorded, the question becomes `responding`. From
   here the effect may have reached the remote side, so recovery never
   re-sends it.
5. **execute** the transport, outside every database transaction.
6. **record the evidence** (`Store::complete_seat_answer_decision`):

| observed | decision state | question state |
| --- | --- | --- |
| remote acknowledged | `answered` | `answered` |
| written, no acknowledgement | `answer_unknown` | `answer_unknown` |
| transport outcome unknown | `answer_unknown` | `answer_unknown` |
| refused before the write | `not_sent` | `open` (a new decision may be made) |
| remote rejected | `rejected` | `withdrawn` |

`answer_unknown` is the honest end state of an unconfirmed answer: the
question disappearing from the screen is not evidence that our answer took
effect, and an unknown effect is never replayed.

Question states are the SPEC set: `open`, `decision_committed`, `responding`,
`answer_unknown`, `answered`, `expired`, `withdrawn`, `superseded`, plus
`externally_resolved` and `late_answer_ignored` for a remote-side
resolution. A question whose wording changed, or a closed question that
appears again, gets a **new** durable question id — the old record is closed
as `superseded` and keeps its history.

## Adapters (crates/shenko-exec-ssh/src/seat/)

* `tmux` — existing tmux foreground TUI. Questions inferred from the styled
  screen; a selection is reported only from a preserved highlight attribute
  or a cursor glyph (`❯ › ➤ …`); numbered options map to their number;
  yes/no is recognized only on an observed `y/N` prompt and is never
  blind-typed. The guarded `send-keys` re-checks the pane on the far side:
  the pane must exist, must not be dead, must still run the observed program
  and must still host the observed root process (`pane_replaced`).
  A captured screen's final LF is a row terminator, not a live terminal
  newline: a full-height capture must retain its first row. Both `1.` and
  `1)` option markers retain their numeric input value; absence of a
  highlight or cursor marker leaves the selected option unknown.
* `ssh_pty` — managed remote agent over `native_transport::open_pty`. One
  single-owner pump feeds a `TerminalScreen` (full VT styles/grid,
  `terminal.rs`) and serializes writer commands, so writers never queue
  behind a held session lock. Same inference rules as tmux.
* `omp_rpc` — managed OMP (`oh-my-pi` v18 protocol): `ready`,
  `extension_ui_request` (select/confirm/input), `extension_ui_response`,
  `agent_end{isTerminal}`. A remote timeout is recorded
  `externally_resolved`, not an agent decision.
  Chunk assembly admits the first chunk's declared count and byte length,
  and requires the complete observed length to match before allocating the
  assembled payload; a parseable JSON prefix is not a complete message.
* `claude_sdk` — managed Claude Code control protocol
  (`--input-format stream-json --output-format stream-json
  --permission-prompt-tool-name stdio`; `initialize` before the first user
  message; `can_use_tool` → `AskUserQuestion` is an `information` question,
  any other tool is a `tool_permission`). `canUseTool` is not a uniform audit
  entry — calls an earlier rule approved never reach it — so task and effect
  ledgers remain this product's own records. An `AskUserQuestion` answer
  echoes the remote side's original `questions` array (kept verbatim in the
  question's `native_payload`) and keys its `answers` mapping by the
  sub-question the chosen option belongs to.

`SeatRuntime` (seat/runtime.rs) is the only live registry; `seat.fleet`,
`seat.observe` and `seat.respond` handlers share it. Fleet reads durable rows
from Store and probes attached transports. The other handlers perform question persistence, the
durable claim, the live preflight, the arm and the closing evidence.

## Native SSH transport additions (PR127 preserved)

`native_transport/pty.rs` adds `NativeSshSession::open_pty(request,
handshake)` → `NativePtySession` (live `NativePtyEvent` stream, send/resize/
signal/eof, `close(grace)` that counts post-close frames as `Protocol`
interruption). The single-command `execute()` path is unchanged.

### Explicit file-backed installation

`shenko start --ssh-targets <installation.json>` installs the `ssh.native`
task handler before native-child recovery. `SHENKO_SSH_TARGETS` names the same
file, so a successor started without flags keeps the installation. The
`shenko.ssh.file-installation.v1` document names explicit targets, their
selected private-key file, configured public key, known-hosts file and
remote receipt root. It does not discover credentials or select a different
node in place of the durable node-selection decision.

Each target is read on its own. A target that cannot be installed, or whose
`target_id` appears twice, is unavailable: its reason stands in the tool
description, in the refusal of a call that names it, and in the subject's
runtime error journal. The other targets are installed. A file that cannot be
read as a whole is reported the same way and leaves `ssh.native` uninstalled;
the service still starts. Unsupported `known_hosts` syntax names its line and
cause. No reason names a host, an account or a local path.

`node_id` is optional. A target with a `node_id` reaches a Shenko Node: the
call needs the `decision_id` of a recorded node selection whose observed
profile is still current. The runtime publishes the local Node's capability
profile at start, so the local Node can be chosen at once. A target without a
`node_id` is a plain machine: the call names only the `target_id` and must not
carry a `decision_id`. Task, invocation, authority and T1 checks are the same
for both. The description lists every `target_id` with the kind of call it
needs, and the input has a typed schema.

`shenko ssh-public-identity --installation <installation.json> --target <id>`
prints the configured public key and fingerprint with status
`configured_unverified`. It runs before Store/Tokio startup and does not open
the referenced key or trust file, authenticate, or claim possession of the
key. Execution uses the selected key through a bounded zeroizing buffer and
checks the configured public identity. This `ssh.native` path opens the key
before TCP; it is distinct from `ssh.exec`'s KEX-before-key path.

If the first reply is lost after the remote helper records its receipt,
recovery queries that original operation and input digest. It does not
upload again or create another attempt merely because local completion is
unknown. A wrong pinned host key must not reach authentication or the helper.

### What settles an `ssh.native` operation

| Observation | Outcome | `effect_status` |
| --- | --- | --- |
| Completed `exec` receipt | by exit code | `complete`: the command ran to its recorded exit |
| Completed `exec` receipt whose program could not be started | failed | `none` |
| Completed `download` receipt | by exit code | `none` |
| Completed `upload` receipt with a content digest | succeeded | `complete` |
| Completed `upload` receipt that reports a failure | failed | `partial`: a changed destination is not excluded |
| The first dispatch failed before the exec request, was refused by the target, or found no `python3` | failed | `none` |
| The helper could not claim its operation directory (`not_started`) | failed | `none` |
| A query found no record of the operation (`no_record`) | failed | `partial` |
| Anything else: a lost connection, a deadline, an unreadable reply | open | `unknown` |

The result carries `reason`. For an `exec` it states that the exit code does
not prove that the command achieved its purpose; for the rows without a
completed receipt it states what is known instead.

A query that finds no operation directory creates it before it answers
`no_record`. The directory is the helper's single claim, so a dispatch that
arrives later cannot start. A `receipt_root` that was cleared after a real
start looks the same, which is why `no_record` does not claim that nothing
ran; keep `receipt_root` on storage that survives a reboot. A directory
without a receipt stays `unknown`: the action may be running or may have been
interrupted.

A failure to reach the target settles only the dispatch that observed it. The
same failure during a later query says nothing about the earlier send and the
operation stays open. An open operation is queried again after 1, 2, 4 …
seconds, at most 60 seconds apart; an answer identical to the last recorded
one adds no evidence record.

## Schema cutover (one explicit step)

`migrations.rs::migrate_seat_v2` is the single v1 → v2 cutover:

* `seat_answer_decisions` loses its `UNIQUE(question_id)` constraint — the
  uniqueness rule now lives in the admitting transaction, so a justified
  retry after a `not_sent` refusal is possible. The rows are copied, never
  dropped.
* stored v1 decision documents are brought to the v2 shape: the original
  `confirmation` string is kept and the state is derived from it.
* stored v1 leases are marked `legacy_writer` — they never carried a writer
  epoch or a verified fence capability, so they were never writers. The lease
  is not *ended* by the migration: ending a lease is a lease transition that
  belongs to a ledger commit (the first v2 acquisition displaces it).

## Boundaries

* Bindings are secret *handles*: the frozen input carries the `SshBinding`
  (key path + CAS-sealed known_hosts ref); the key file is read locally at
  effect time and never sealed into receipts.
* `use_agent` and password bindings are refused by the native children
  (agent-backed `Signer` impls can be admitted later without schema change).
* Remote `exit 255` is a real status; the legacy "local ssh process died"
  retyping does not apply.
* A written answer is transport, not acceptance: `AnswerConfirmation` stays
  `Unconfirmed` unless the remote acknowledged it.
* The writer lease is *this product's write authority boundary*, not a
  protection against human input. A human typing into the same pane, or
  another process, is not fenced by it — tmux has no atomic "check the
  question and type". That race is reduced (live re-check, target side
  pane/process guard) and reported, never hidden.
* Recovery queries only the original operation receipt and the durable
  decision facts; `unknown` never authorizes a replay.

<a id="spec-11"></a>
<!-- migrated-contract: SPEC:11 -->
# 11 SSH 身份与远端工具

Agent 可委派 keygen worker 创建身份；人类界面展示完整公钥、算法、指纹、创建时间、授权目标、轮换/撤销状态，并支持复制或下载。私钥属于 Agent 身份，不随 rootfs factory 回滚更换。

两种兼容模式均列入产品模型：托管私钥/签名能力；受保护、按 worker 挂载的密钥文件。建议优先托管，但当前 WASM SSH port 是否支持所需签名桥必须实证；若只能使用文件，明确标为兼容模式，最小范围注入、用后清理，不将其混入普通 snapshots。不能声称现有 port 自动支持 host ssh-agent。

首次连接验证 host fingerprint/host CA/已登记节点身份；可配置 TOFU 供无人值守使用，不能把未经验证的首次主机描述为已证明可信。known_hosts 变化产生独立可见状态，不因为普通网络重试静默接受新身份。

统一工具面向小模型提供：stat/list/read/search、带版本或内容 hash 的 patch/write_atomic、upload/download，以及 argv 化 exec、stdin、stream、poll、cancel。资源 URI 可采用 ssh://target/path；目标选择和凭据绑定由已验证 target ID 完成，不让模型每次拼用户名、端口和私钥文件路径。

超时、输出截断、远端退出码、连接断开与执行结果未知必须不同。断开不能证明远端命令停止。高影响命令可采用远端 operation ID/receipt helper；不支持时由 worker 验证状态再决定重试。连接复用、SFTP、跳板/多跳等按实际 port 能力曝光，不照抄原生 oh-my-pi ControlMaster 就声称 WASM 已支持。

未来完整容器与自有节点实现同一 ExecutionProvider/ResourceProvider；节点报告架构、环境、能力和健康。主要连接方式是用户已授权给 Shenko 使用的 SSH Key；在既有授权内自主连接和操作，不为每个已授予能力再设人工 gate。节点管理协议可以增量补充，不强迫所有远端安装完整主 Agent。

U57 的内网直连/直接感知发现、Tailnet 与 ZeroTier 是可组合的发现和可达路径。相应感知插件可以自主发现已安排设备的地址、健康和能力，并将现场观察交给主体；已登记节点身份与授权仍按现有 SSH/节点合同核对。发现地址或读到外部设备描述不自动产生操作权限，路径变化也不改变同一设备/自我的身份。

Shenko 可通过有限执行 child 使用任意已授权设备真实提供的能力：root Android 的完整屏幕控制与任意 shell，Linux、macOS、Windows 的相应屏幕、应用、文件、shell 及可用管理能力，均是正式扩展目标。设备能力随实际账号、root/系统权限、会话与 provider 绑定呈现，不将普通权限冒称 root，也不把远端节点一律缩成文件服务器。同步自我与操作设备共用 [§5.4](nodes.md#spec-5-4)、[§22](nodes.md#spec-22)、[§24](desktop-runtime.md#spec-24) 的身份、状态和效果合同；凭据按现有凭据管理器绑定，不因同步记忆而复制私钥到普通知识正文。

<!-- /migrated-contract: SPEC:11 -->

<a id="spec-17"></a>
<!-- migrated-contract: SPEC:17 -->
# 17 远程 Agent 遥控插件

首版 SeatObservation、问题 revision、输入 lease、respond 的前置条件、确认及 unknown 恢复见 [§41](architecture.md#spec-41)；以下能力目标不得被具体适配降格为只看文本或盲发按键。

<!-- /migrated-contract: SPEC:17 -->

<a id="spec-17-1"></a>
<!-- migrated-contract: SPEC:17.1 -->
## 17.1 任务与 seat 的连续性

RemoteAgentProvider 是可安装原生插件，统一支持已存在的 Claude Code、omp、其他 agent seat 和 tmux pane。来信进入主体后，主体通过语义 memory 找到任务对应 runtime/node、仓库/cwd、seat/session、最近 checkpoint、接管方式与已授能力，再委派远程操作子 Agent。记忆中的位置是线索，执行前必须核验现场是否仍是该任务。

TaskSeat 记录稳定 seat ID、adapter 类型/版本、host identity、远端 agent/session ID、tmux server/session/window/pane ID、进程标识、cwd、task lineage、会话来源、最近观察版本和 owner/lease。任务可搬迁，历史定位保留 supersedes 关系；不能把过时的 pane 编号当永久身份。

插件提供 discover/inspect/attach/submit/steer/interrupt/read_events/respond/resume/detach 与问答/权限事件。优先使用结构化 SDK/RPC/事件接口；只有现成交互终端无此能力时使用 tmux capture/control/send-input 路径。OMP 已公开 stdio JSONL RPC，Claude Agent SDK 有工具许可和用户问答回调；具体版本能力需要 adapter 契约测试。[OMP RPC](https://github.com/can1357/oh-my-pi/blob/main/docs/rpc.md)、[Claude 用户输入](https://code.claude.com/docs/en/agent-sdk/user-input)、[Claude 权限](https://code.claude.com/docs/en/agent-sdk/permissions)、[tmux 手册](https://man7.org/linux/man-pages/man1/tmux.1.html)

远程执行路径仍属于子 Agent，主体不直接 SSH 或向终端输入。一个 seat 同时只有一个有效写入操作者；人类接管或另一个 worker 取得新 lease 后，旧写入被拒。终端输入前核验程序/会话及提示版本，防止 Agent 已退出到 shell 后把选择答案当 shell 命令执行。断线后先读现场再重发，不盲目按 Enter。

<!-- /migrated-contract: SPEC:17.1 -->

<a id="spec-17-2"></a>
<!-- migrated-contract: SPEC:17.2 -->
## 17.2 自主处理问题与许可

远端 AskUserQuestion、选项框和 permission prompt 统一为 DecisionRequest：问题 ID、seat epoch、任务关联、选项及含义、原始 action/参数、超时与可恢复方式、授权主体、最新状态。问题是规划选择、补充信息、工具许可还是确实缺少新授权，要能区分；不能把所有弹窗统一映射成“按同意”。

**已委托范围内，Agent 有权自主决定选项并继续任务。** 它可以根据目标、用户偏好、长期授权和现场证据选择，给出简洁决定理由与回执，无需每个远端 permission 都打扰用户。用户可以授予很宽的持续权限；插件不额外发明固定逐项批准流程。

决定者是当前有效主体，或主体授予明确决策范围的有限子 Agent；具体按钮/API 响应由远程操作 worker 执行。超出既有授权或确实拿不准时，主体选择补查信息、试验、等待、寻找可联系的人或改变方案。由 Agent 形成联系计划，不采用“未知一律硬报错”和固定唯一通知渠道。

RemoteAgentProvider 必须拒绝过期 question 的回答，记录人类与 Agent 哪一方先完成决定；timeout/default/recommended 不能冒充 Agent 已作出决定。对无法暂停很久的远端客户端，使用其已支持的 defer/checkpoint/resume，或记录阻塞现场再重建；不能假定每个 CLI 都支持永久等待。

<!-- /migrated-contract: SPEC:17.2 -->

<a id="spec-17-3"></a>
<!-- migrated-contract: SPEC:17.3 -->
## 17.3 主动寻找人类

Contact/Message provider 向主体提供已授权联系路径、可达性、近期送达、时区/安静时间、敏感内容可发送范围和回复关联。主体根据紧急程度、人格、用户习惯与过去反馈选择先联系哪里、如何措辞、多久再试，必要时并行/轮换多个渠道。可使用所有已连接且获准的联系办法，不依赖单个硬编码 fallback。

每次询问具有跨渠道 decision ID，任一渠道的有效答复使其他待询问副本收敛；不同人冲突回答回到同一主体处理。敏感任务可先发简短提醒和受控链接，不能因“所有方式联系”把秘密全文散播到公开群。投递失败是下一轮思考的观测，不能替代 Agent 自己决定接下来怎么办。

所有都联系不上时，主体继续其他工作并保留这项待决任务，按其策略再尝试或采用已获授权的保守替代；不能声称沉默就是新授权。

<!-- /migrated-contract: SPEC:17.3 -->

<a id="spec-17-4"></a>
<!-- migrated-contract: SPEC:17.4 -->
## 17.4 远端推理资源

控制一个远端 Agent 不等于控制其每次模型请求。若它也使用本地共享 API，必须经统一 broker/proxy，子 Agent 再开子 Agent 也不能绕限；若无法接管它的推理入口，则标为 unmanaged。只有可验证且可强制的限额已从共享总额扣除，才可用容量预留维持相应保证；未知外部并发不能靠填写一个预留数解决，必须明确未覆盖、不能宣称物理全局硬上限仍完整成立。远端自有 GPU/云后端可作为另一个资源组，仍记录成本与任务 lineage。

<!-- /migrated-contract: SPEC:17.4 -->

<a id="spec-17-5"></a>
<!-- migrated-contract: SPEC:17.5 -->
## 17.5 终端观察与语义整理

PTY 路径先用终端状态机处理 ANSI、重绘、窗口大小与光标，输出带 revision 的 screen grid/text runs，再由 adapter 提取有限 diff、候选问题、选项和选择状态。观察应保留需要的前景/背景/反显等属性、尺寸、cursor、pane/process/seat identity、捕获时间及原始证据引用；光标位置不自动等于 TUI 选中项。[vt100 crate](https://docs.rs/vt100/latest/vt100/)

tmux 原生 `capture-pane -e` 可以保留文本与背景属性的 escape sequences；默认纯文本 capture 不具备同样信息。缺高亮时先验证该参数、正确 screen buffer、SSH/编码链路和 parser 是否保留属性，再决定写 wrapper、终端语义插件或外部应用。Control mode 可提供持续 pane 输出，但其转义仍需正确解码。不能从“所有选项文字都在”推断当前选中了哪一项。[官方 manual](https://github.com/tmux/tmux/blob/1c418f0b62d131b57d2e113362c2911867102652/tmux.1)、[capture 实现](https://github.com/tmux/tmux/blob/1c418f0b62d131b57d2e113362c2911867102652/cmd-capture-pane.c)

模型通常接收结构化观察与必要的选中候选，不把 spinner/完整 ANSI 历史灌满 context；未知或丢失的选择状态明确报告为能力缺口。先有 Claude/OMP 的结构化 RPC/SDK 问题事件时使用相应接口，终端解析保留为实际可用的兼容路径。Unicode/宽字符、反显、重复选项文本、alternate screen、resize、断线和问题消失均需验收；输入前重新验证有效 seat/question/lease。完整自主补全流程见 [§18.7](cognition-units.md#spec-18-7)。

终端 parser 的画面 diff 不是已验证的问题语义；静默、历史中的 y/N、看起来像 AskUserQuestion 都不能证明当前程序正在等待回答。优先使用 SDK/RPC 事件；终端推断绑定 seat/process/question revision，输入前重读现场，核验目标仍消费该问题。问题已被人类处理或程序退出时，旧答案不能被送进 shell。采纳语义整理以节约上下文，不把启发式解析伪装成可靠的权限协议。

<!-- /migrated-contract: SPEC:17.5 -->

<a id="spec-35-5"></a>
<!-- migrated-contract: SPEC:35.5 -->
## 35.5 三条 Seat 路径，各自兑现能力

| 路径 | 首版实现与边界 |
| --- | --- |
| 已存在的 tmux 前台 TUI | 必须支持，不能只交付重新启动一个 headless agent。先核对 pane、进程、cwd、session、任务与观察 revision；读取保留属性的屏幕，识别真实高亮，再输入。Claude 与 OMP 作为首批实测目标；其他程序报告 generic observation／专用理解的真实级别 |
| 托管 OMP | 优先使用当前实际支持的 JSONL RPC／rpc-ui，接收结构化问题与事件。用可替换 companion 或等价服务持有长连接和日志；控制器短暂重启不关闭唯一 stdio 所有者 |
| 托管 Claude Code | 使用实际版本支持的 SDK、stream-json、session resume 或原生 background session。按能力探测选用；原生后台 attach、恢复历史 session、控制任意既有 tmux TUI 是不同能力 |

OMP 当前 RPC 区分 prompt 接收、prompt_result 与 session_settled；一轮结束后仍可能有后台工作。rpc-ui 的工具问答和 extension approval 也不同：--no-ui 仍可保留某些工具 UI，但会使需要 extension approval 的工具缺少相应交互路径，适配器必须逐项协商。当前 Claude SDK 能经 canUseTool 承接问题与权限；defer 有非交互模式及单工具调用等条件。不得把这些能力概括成任意 TUI 都可 SDK 接管。[OMP RPC](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/docs/rpc.md)、[Claude 输入](https://code.claude.com/docs/en/agent-sdk/user-input)、[Claude hooks](https://code.claude.com/docs/en/hooks)、[Claude CLI](https://code.claude.com/docs/en/cli-reference)

tmux capture-pane -e 可保留文本/背景属性；control mode 提供经过转义的应用输出，需还原后重建屏幕，tmux 自己的 copy/choose mode 另行观察。文字、前景、背景、reverse、宽字符坐标、cursor、选中范围、尺寸和 observation revision 都是有意义的状态。画面静默只帮助读取，不证明当前可安全选默认项。[tmux 手册](https://man.openbsd.org/tmux)、[Control Mode](https://github.com/tmux/tmux/wiki/Control-Mode)

Seat writer lease 在所有写入经过受管通道时才可强制执行。未经该通道的本地人类输入或其他进程不能被虚构成已经围栏；人类接管使旧决定失效，原生 tmux 无原子“校验问题并输入”能力时必须公开剩余竞态，并通过现场复核、协作接管或专用协议降低它。不会为一次观察陈旧的问题盲目重发按键。

<!-- /migrated-contract: SPEC:35.5 -->

<a id="spec-41-11"></a>
<!-- migrated-contract: SPEC:41.11 -->
## 41.11 远端 Seat 问题、决定与答复

### Seat 与问题记录

~~~text
TaskSeatBinding {
  seat_id, seat_revision, seat_incarnation,
  adapter_id, adapter_version, host_identity_ref,
  remote_agent_session_id?, tmux_server_id?, session_id?, window_id?, pane_id?,
  process_identity: { pid?, process_start_token?, executable_digest? },
  cwd_identity_ref?, bound_task_id, bound_task_revision,
  writer: { lease_id, lease_epoch, holder, fence_capability, expires_at? },
  observation_ref, observation_revision, event_cursor_ref?,
  supersedes_binding_ref?, record_revision
}

SeatQuestion {
  question_id, question_revision,
  seat_id, seat_incarnation, task_id, task_revision,
  source_kind: native_rpc | sdk_callback | terminal_inference,
  native_request_id?, native_tool_use_id?, origin_event_ref,
  question_kind: planning | information | tool_permission | new_authority,
  text_ref, options: [{ option_id, native_value, label, meaning_ref? }],
  requested_action_ref?, exact_input_digest?, answer_schema_ref,
  observed_screen_revision?, raw_evidence_refs[],
  expires_at?, external_default_ref?,
  state: open | decision_committed | responding | answer_unknown |
         answered | expired | withdrawn | superseded,
  effective_answer_ref?, closure_evidence_ref?, record_revision
}

AnswerDecision {
  decision_id, decision_revision,
  question_id, expected_question_revision,
  expected_seat_incarnation, expected_task_revision,
  deciding_actor, delegation_grant_ref, authority_revision,
  selected_answer, exact_effect_input_digest,
  reason_summary, evidence_refs[],
  operation_id, valid_until?, committed_at: CommitRef
}
~~~

question_revision 只在问题语义、选项、实际 action/参数、期限或相关绑定变化时增加；spinner、无关日志、光标闪烁等变化增加 observation_revision，不无意义地产生新语义问题。一个问题关闭后又出现，即使文本完全相同，仍有新的 question_id 或原生请求身份。不能用整屏文字 hash 代替问题身份。

terminal_inference 必须保留置信与未知信息；缺少高亮时不得根据选项顺序猜当前选择。tmux capture-pane -e、screen buffer、ANSI/宽字符等恢复由观察插件负责。独立 wrapper 能力提升经过安装/验证后，新的观察合同和版本写进后续 Question，不能改写旧证据。

### respond 合同

respond 接受 question_id、expected_question_revision、expected_seat_incarnation、expected_task_revision、decision_id、expected_writer_lease_epoch 和稳定 operation_id。模型只决定语义答案；确定性 adapter 把它映射为准确的 native response 或有限终端输入，保存最终 wire/input digest 后才 arm。

| 步骤 | 必须验证/提交 | 失败或崩溃后的处理 |
| --- | --- | --- |
| 选择答案 | 主体或有明确 decision scope 的有限 child；既有委托覆盖实际问题/action | 常规实现选择、已授权限内许可可自主决定；不额外固定问人。确需更多信息/新授权时形成后续调查或联系计划 |
| 提交 AnswerDecision | 问题仍 open；语义 revision、seat/task/authority 版本匹配；答案符合 schema | CAS 失败返回 stale_question/stale_task/stale_authority；保留候选但不输入 |
| preflight | 通过当前受管 writer 获取最新现场/原生请求存活状态，确认仍是原程序和问题 | 人类已回答、进程退回 shell、pane 复用、任务变更即使旧屏幕仍像问题也不继续输入 |
| T1 arm | 再核对当前 Decision/lease/revision；登记 operation 与准确 effect input | armed 后即存在“可能已送出”窗口；不可用临时进程内 sent 标志作唯一依据 |
| 实际输入 | 在事务外使用原生响应接口，或受管终端写入通道 | 网络/SSH 写完成最多证明 transport_written，不证明远端接受答案或其工具已经成功 |
| E1/T2 回执 | 归档原生答复确认、问题结果、工具/任务后继或其他明确证据；记录真正生效的答案来源 | 无确认则 answer_unknown；问题从屏幕消失本身不能证明是我们的答案生效 |
| 结束/恢复 | answered/expired/withdrawn/superseded 均保留 closure evidence；恢复先 inspect 原 request/seat | 不重发未知的 Enter 或 UI response。安全重试只在 adapter 明确提供幂等/去重合同或确认未应用时成立 |

“已作决定”和“答案已生效”分开。候选答案可在发送前被较新事实取代；T1 后禁止原地改同一 operation 的 input，改变主意产生新的决定/operation，并先确定旧效果。人类与 Agent 的竞态以目标端真实处理证据或受管通道的原子仲裁确定；不能凭两边本地时钟先后宣布获胜。

原生请求 ID 和有效 callback 可提供比画面更强的关联，但不自动具有跨进程 durable 去重。原始 tmux 没有原子“比较屏幕/问题 revision 并输入”的操作：受管 writer 可串行化本产品的输入，无法防止旁路人类输入。该路径明确标 check_and_input=best_effort；每次输入前现场复核并监听接管，不能把本地 lease 宣传成目标端强围栏，也不因此给所有操作新增人类批准步骤。

AnswerDecision 允许 allow、deny、选项、文本、修改后的参数等适合该原生请求的结果；扩大成永久权限规则是独立语义，不能因为一次 allow 顺便提升长期授权。QQ 发信人的平台身份、联系人推断、紧急级别与管理授权分别验证；开放聊天不把群员或群主提升为管理员。

### 真实上游语义，不将展示或默认选择当成 Agent 决定

- [OMP 固定 RPC UI 协议](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/docs/rpc.md#L1202) 提供带 id 的 UI request/response，并区分 tool UI 与 extension approval。超时/abort 可产生 cancel/targetId，迟到答案会被忽略；ask 的超时默认可能选 recommended 或第一项。Shenko 应记录 external_default，并继续核验后果，不能记成“主体自主批准”。

- 同一 OMP 文档的 [yield/settled 说明](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/docs/rpc.md#L345) 区分 prompt_result 与 session_settled。前者不证明后台工作全部结束；也不证明某次 UI response 已取得外部 exactly-once 保证。

- [Claude 官方 user-input](https://code.claude.com/docs/en/agent-sdk/user-input) 将工具许可与 AskUserQuestion 交给 canUseTool；callback 的取消信号与实际请求一起绑定。该接口可以由 Shenko 的受委派决定者回答，不要求产品再固定插一轮人类审批。callback 的内存 Promise 不能替代跨进程问题记录；defer/resume 要使用实际版本支持的条件。

- [Claude 官方 permissions](https://code.claude.com/docs/en/agent-sdk/permissions) 的 canUseTool 不是所有工具的统一审计入口；自动允许的调用可能先被解决。因此任务 scope、效果记录与全局推理约束不能只放在一个可能不被调用的许可 callback 中。

### 动态联系与旧答复

确需联系人的问题登记 ContactPlan：decision_id、question/ref 与 revision、目标 person/已验证账号关系、候选已授权渠道、内容可见范围、已发 operation、答复关联、复核条件。主体按人格、记忆、可达性与急迫程度选择行动；不用固定三分钟/固定电话作为内核规则。

跨渠道答复先作为普通持久外部事件进入同一主体，再绑定其引用的 decision/question revision。一个有效答复使其他未发送或仍待答副本收敛；旧 question 已关闭时，答复保留为后续上下文，不自动落到新问题或 shell。没有人答复不是新授权；主体可继续其他工作、自行补查或采用已经获授的替代方案。

<!-- /migrated-contract: SPEC:41.11 -->

## 本地现有座席的只读绑定

安装代在原有座席处理器之外注册 `seat.attach.local` v1。主人通过
`POST /api/owner/seats/local/attach` 提交请求身份、已有任务和此前观测到的
完整本地定位。服务验证主人身份，从 Store 解析任务，并将请求登记为该任务下的
原生操作。HTTP 请求只负责准入，由当前安装代的原生处理器执行。

绑定事务同时创建座席及其原始租约，保留原操作身份和只读属性，拒绝已占用的位置。
重开时使用原座席、原租约和完整进程实例身份重新验证原位置。目标缺失、不可验证或
已被替换时，座席保留持久记录，当前连接保持不可用。恢复只查询原操作和原绑定，
不会创建缺失的绑定或重新选择 pane。同一请求返回原准入和操作。

只读绑定不能提交输入、打断终端或登记答复决定。写入准入在持久层拒绝这些操作，
重启后仍适用。座席绑定的回执只证明该次绑定及观测结果。原有远端与受管座席合同
继续适用。

### tmux 窗格记录

本地和 SSH 路径在读取 tmux 窗格记录时使用可打印分隔符，并将 tmux 转义后的名称和路径作为数据解码。发现和输入前检查保留原窗格、命令和进程身份。不能完整解析的本地或 SSH 身份记录不得用于输入。

### SSH tmux 原绑定身份与重开

SSH 接管在原始 `SeatLocation::Tmux` 中持久保存 `remote_identity`：显式
`known_hosts` 文件的内容摘要，以及远端 Linux boot id、pane 与 tmux server
各自的 PID / `/proc/<pid>/stat` start ticks、实际 socket 路径。`host` 保留
原 user / host / port。公钥信任摘要不包含客户端私钥。原 `local_identity`
磁盘形状不变；两条路径共用 `TmuxProcessIdentity` 进程实例结构。

远端 `foreground` token 另行记录控制终端的前台进程组 leader PID / start ticks、
session 与 tty 编号。pane 根可能是长期存活的交互 shell，不能用它的存活推断
前台 agent 未重启。观察由远端 `/proc` 的 tpgid 定位 leader，并核对相同终端、
session 与进程组结构；直接 exec 在 pane 根的前台进程同样允许。实例依据是
内核身份，不以进程名名单判断，也不固定可能随正常工具执行变化的组成员全集。

重开须显式提供 SSH 凭据，先核对原目标与信任摘要，再通过 SSH 读取远端的
原 pane / server 实例和完整定位。完整匹配后沿用原 seat、原 incarnation
与原 writer lease，并固定到原实际 socket；不以相同命令、工作目录或 pane id
代替进程实例核验。观察和输入前再次复核原身份，证据缺失、信任变化或实例被
替换均拒绝接管。没有原 `remote_identity`，或只记录 pane/server 而没有原
`foreground` token 的历史条目继续可读，保持
`durable_only`，不能将今天观察到的进程补写成过去的身份。

这个核验仍是离散观察，保留上述 `check_and_input=best_effort` 与 Unknown
边界。`remote_tmux_reopen` 集成测试以显式 `SHENKO_TMUX_SSH_TARGET=user@host:port`、
`SHENKO_TMUX_SSH_KNOWN_HOSTS` 和 `SHENKO_TMUX_SSH_KEY` 启用，在自建 UUID socket
上验证真实 SSH / Store 重开，以及交互 shell 保持存活时同命令前台进程重启
后的拒绝；目标另需 bash，未配置时明确跳过。
它不构成真实 Claude / OMP 完整问答或编码结果验收。

普通 Rust CI 与 Nightly 的 `native-fixtures` 自动用
`scripts/ci/remote_tmux_ssh.py start` 启动并真实认证一个独立 loopback OpenSSH。
每次生成的主机/客户端密钥仅保存在 `RUNNER_TEMP` 的私有目录，不写系统
`authorized_keys` 或 sshd 配置，也不上传私钥。认证失败直接使配置步骤失败。
工作流始终运行 `stop`，核对原 listener 的 PID、start ticks、boot id、可执行文件
与私有配置后，通过 pidfd 收尾该进程。原始文件和私钥目录均保留；私钥仍在
上传范围外的 `0700` 目录中，以 `0600` 权限保存，不由该 helper 删除。
`SHENKO_TMUX_EVIDENCE_ROOT` 将原有测试的 UUID 目录绑定到
`.ci/evidence/remote-tmux`；成功与失败均保留 Store、CAS、原命令回执和收尾记录。
设定该目录而没有 SSH 目标时测试拒绝跳过；本地不设时仍使用 `TMPDIR`。

<a id="tmux-takeover-fencing-reconciliation-20261129"></a>
## 已有 tmux 座席接管与围栏边界澄清（2026-11-29）

本节统一 [§17.1](#spec-17-1)、[§17.2](#spec-17-2)、[V1-04](self-update.md#spec-35-10) 与 [§35.5](#spec-35-5)、[§41.11](#spec-41-11)、[DX17](verification.md#spec-41-16-1) / [RT09](verification.md#spec-41-16-2)，完整说明见 [Decision 0011 §2](../decisions/0011-s2-spec-reconciliation-2026-11-29.md#reconcile-tmux-fencing)。

- **受管边界与旁路人类的区分**：在 Shenko 受管边界内，v2 writer lease（`lease_epoch`、`fence_capability`）、Store CAS/T1 arm 复核与每座席 writer 串行化严格排除并发 Shenko writer 与旧 epoch 写入。对于原始 `tmux` 上的旁路人类输入，系统无原子 compare-and-send-keys（`check_and_input=best_effort`）：凡在 preflight 或目标端窗格/进程/命令守卫时可观测到的人类接管、已回答、问题 revision 变更、窗格复用或退回 shell，必须拒绝继续输入（`not_sent`）；若竞态发生在 preflight 之后、输入在途，必须诚实记为 `answer_unknown`（严禁仅因提示从屏幕消失记为 `answered`），并在恢复时先核对现场而不盲目重发，同时不因此新增全局人工审批门。
- **只读 `seat.attach.local` v1 与可写接管分离**：上节 `seat.attach.local` v1 仅覆盖只读观测绑定；对已有本地或 SSH `tmux` coding seat 的可写接管（#12、V1-02/04/09）是独立的已授权动作，须显式取得 v2 writer lease、声明真实 `fence_capability` 与 `check_and_input=best_effort` 并保留完整窗格/进程/socket/命令实例身份，不得在无新显式持久接管记录与租约的情况下将只读绑定静默升级为可写。
