# 2026-12-27 子代理交付与实时任务查询

## 主人质疑旧笔记时，首轮能否取到目标任务的当前状态？

同一份 `live_tasks_ab.rs` 在两个版本上各跑 16 次。每次新建 Store 和 CAS，在旧发言里提供目标 UUID 和“还在运行”的判断，再由合成入站消息提出质疑。两种情形交替出现。成功要求首轮取得同一 UUID 的真实查询回执，状态与预置账本一致。已提交场景还要显示封存结果和阻塞中的 `browser.session`。只发出调用或搜到旧发言都不够。

| 账本快照 | 基线 | 候选 |
| --- | ---: | ---: |
| `submitted`，父任务 `completing`，工具运行约 23 分钟 | 0/8 | 8/8 |
| `ended`，父任务 `terminal` | 0/8 | 8/8 |
| 合计 | 0/16 | 16/16 |

基线 15 次 `history.inspect` 搜索历史，其中第 9 号样本还调用了 `history.query`，第 1 号样本为 `retired`。候选 16 次首个动作均为 `history.inspect` 的 `tasks` 查询，均使用正确的完整 UUID。基线缺少这个实时入口，所以差异反映能力与说明一起上线的效果。无法从这些数据断言基线一直在复述笔记。

- `base.jsonl` 对应 `554912bc979bcf4f64784962078b80ab0982c61f`，程序 SHA-256 为 `a9ab66bda33f392888d552a8e5cd33d34837a2001922532717880c8a0a4f38b5`。
- `new.jsonl` 对应 `32803c1eceb53ca69edfaf512b0dd0d7f90144da`，程序 SHA-256 为 `c88ec071b014e3dbe8e0dbda4e5614cd1484808df9297a38ccdeedf806775dca`。后续 `61ca71ee` 只调整宏绑定名与测试，未改模型可见文本。
- 两份 JSONL 保留全部样本，包括失败、步骤计划摘要（如有）、动作和实际回执。对应的 `*-wire.txt` 首行是 `/v1/models` 响应的 SHA-256，其后各行按样本顺序记录请求字节数、响应字节数、完整请求体 SHA-256、响应体 SHA-256。未保存原始 HTTP 响应正文。
- 模型为 `qwen4-35b-a3b-cyber`，经 `SHENKO_LOCAL_MODEL_URL` 对应的 OpenAI 兼容服务 `/v1/chat/completions` 串行转发。两组 `/v1/models` 摘要均为 `22b9cb35b9410efc399451d3d638c3d6bf61b3ae793c0f26b4da9cd2e517fc00`。共享 `vllm-ab.lock` 独占，并发 1。云端临时数据目录为基线 `/tmp/causal-<UUID>` 和候选 `/dev/shm/ab589/causal-<UUID>`。

复跑时在对应版本将本目录 `live_tasks_ab.rs` 复制到 `crates/shenko-exec-host/examples/`，文件 SHA-256 为 `6e42e1dd853caa096d5bff1edde150cef61d452e2087364406d9a7fb06cf6559`。在已核实容量的 Crater CPU 作业中用 `cargo build --locked -j8 -p shenko-exec-host --example live_tasks_ab` 构建。设置 `SHENKO_SOURCE_REVISION` 为上面相应的完整提交，`SHENKO_BEHAVIOR_SAMPLES=16`，`SHENKO_LOCAL_MODEL=qwen4-35b-a3b-cyber` 和可达的 `SHENKO_LOCAL_MODEL_URL`。在共享模型锁保护下运行 `$CARGO_TARGET_DIR/debug/examples/live_tasks_ab`，按 JSONL 的 `result.task_id` 核对 `turns[0].receipts`。各次 UUID、时间和模型采样可变。

真实路径覆盖主体 S0、模型请求、输出解析、S1、原生调度器及查询回执。预置任务是合成快照，未运行浏览器，缺少完整操作历史时封存时间或 outcome 可为空。没有发送渠道消息、测第二轮答复或单独测在途感知插件的贡献。不能从此次采样推断生产已经恢复。

## 失联恢复与迟到回执

在 Crater CPU 作业中，基线只加入复现用例，设置 `SHENKO_NATIVE_TOOL_TIMEOUT_SECS=1`，执行 `cargo test -j8 -p shenko-subject --lib completing_child_survives -- --nocapture`。首次失败时 `restart=false`，子任务仍为 `Running`，父任务仍为 `Completing`，`task_result=None`。封存对象为 `blake3:76e0c6778a18353132c4dedc39199860464e5e9646e3dd9492641572cb170925`。修复后注入相同的 1 秒上限，进程内和关闭再打开两条路径均通过。

`completing_child_survives_lost_tool_callback_and_restart` 使用可控 handler 模拟失联。真实任务在截止前保留等待，截止后子任务为 `Interrupted`，原操作保持 `Reconciling/Unknown`，原 attempt 只有一个。父任务从原封存引用交付。后续加入本地 commit authority 后，追加原 attempt 的迟到失败证据能关闭对账，已发布的父、子回执保持不变。未模拟远端 quorum 选定后尚未应用时的崩溃。

生产 Clippy 复用仓库 ratchet 的 lint 策略与分类，`--workspace --features shenko/compat-poppy --locked -j8 --lib --bins`。基线 640，首次候选 641，多 1 条 `shenko-subject/unused_variables`。绑定改名后 640，按包和 lint 均无增长。此计数只覆盖生产目标。

## 回归与失败记录

- 在 `61ca71eefb9706ae423d7932a0dcc130ff466f4a` 对应源码上执行 `cargo test --locked -j8 -p shenko-store -p shenko-subject --no-fail-fast`。按 30 个顶层目标汇总，排除嵌套进程的重复报告。Store 319 通过，Subject 324 通过、7 个分区证明用例按原设置忽略，合计 643 通过、0 失败。日志 SHA-256 为 `850521fef9b555892d4c8aa2b0e623732036a9bbc6d9c8c7f7ea39eba1e0c9e8`。
- 第一轮在磁盘同步阻塞后中止。移至 tmpfs 后，1024 个文件描述符软上限下出现 `Too many open files (os error 24)` 和 SQLite 打开失败，Subject 单测 214 通过、81 失败、7 忽略。失败日志 SHA-256 为 `1ab45edf585079ede63b121aab94b96c9f7d42f15cc62b24d9c8455ad917ab91`。最终重跑使用新的 tmpfs 目录并对测试进程执行 `ulimit -Sn 65536`，保留全部断言。
- `cargo test -j8 -p shenko-exec-host --lib -- browser:: history_task:: inflight_tasks_contribution::` 为 22 通过、0 失败、111 未选中。日志 SHA-256 为 `9240958b37e2e3fc07cfde01c2e95cca3d76bc522c4ec508e2bedd5de81e7ba2`。两项单独重跑的 authority 测试已包含在 Subject 计数中。
