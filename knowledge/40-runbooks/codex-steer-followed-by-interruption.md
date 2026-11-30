# Codex 引导成功后任务中断的排查

本文描述事故版本及第一轮诊断改动。后续 Host 将积压处理改为按插件等待名额，新版本可查 `gateway.update_admission_delayed`。下文的 `fail_event_delivery` 和 Full/Closed 终止路径仅适用于旧实现。[事件确认与恢复](../10-architecture/host-mobile-event-ack-and-resync.md)


## 现象

2026-11-30，用户报告手机发起的 Agy 权限修复任务执行到一半结束，最后一条用户消息通过队列「引导」插入。实际执行该开发任务的是 Codex Provider。已完成代码路径分析并补充诊断日志；尚未证明这一次事故的最终根因，也未部署新版本。

## 复现路径

真实会话 `01a21c44-007b-7d22-a818-3a4c44d98652`，运行中的 turn 为 `01a2283e-c1f4-7fe2-8be0-d557dc95ebba`。手机先入队，再对同一 turn 引导；事后读取日志和 SQLite，没有主动重放原业务，也没有稳定复现中断。

## 证据

以下时间统一为北京时间，原始电脑与手机日志使用 UTC。

| 时间 | 观察 | 来源 |
| --- | --- | --- |
| 00:58:51.258 | 开发任务开始 | Codex 原生 rollout 的 `task_started` |
| 01:05:00.931 | 第二条输入 accepted，target 为原 turn；操作账本 kind=steer | Host `conversation_inputs`、`input_queue_operations` |
| 01:05:01.531 | 「总之就是完全访问，这个现在还没有入口唉」进入原 turn | 原生 rollout；Host 同时收到正式用户 item |
| 01:05:04 起 | 助手回复并继续工具执行 | Host Provider 事件、原生 rollout |
| 01:08:03.547 | `turn_aborted`，reason=`interrupted`，没有正常 `task_complete` | 原生 rollout |
| 01:08:07.991 | 手机 resume 得到 interactionAcquired=false，错误 `provider_plugin_unavailable` | `logs/code-pet.log` |
| 01:08:08.021–08.025 | Codex Provider mux ready、initialize completed | `logs/providers/dev.codepet.codex/provider.log` |
| 01:08:08.098–10.991 | instance created→starting→ready | `logs/events.e371c65a-3fdc-44c6-b2ec-db06028561a1.jsonl` |
| 01:08:11.314 | 手机 resume 再次取得交互权 | `logs/code-pet.log` |

钉钉 chensi 对话 10:03:41 发出的 `codepet-logs-2026-11-30T02-03-22-601606Z.zip` 已下载，SHA256 为 `a4276ba31cdfcf52cd6e84db40ac66b511f5da31ac6976b0b8b0b1ec1cb94b05`。五个手机日志合计仅覆盖 08:26:58.935–10:03:22.522，不包含事故时段。不能据此认定事故时手机是否点过停止、重启或释放。

本地证据保存在 `artifacts/steer-stop-20261130/`，包含下载文件、原生时间线摘录和 macOS 事故窗口日志；日志不随代码提交。

## 初步影响范围

- Codex 原生执行：任务真实中断，不能解释为手机单纯漏展示结束状态。
- Host 队列：引导受理及目标 turn 可由持久化账本核对；引导成功不等于整个 turn 完成。
- Provider 生命周期：中断后发生新的插件初始化，需追查退出、主动重启或恢复请求的先后关系。
- 完成通知：旧 turn 对应 `notice_entries` 仍为 running、finished=false，最后更新停在 01:07:45；异常终止后的通知收敛也有缺口。

## 代码分析

- `providers/manager/turn_control.rs` → Codex `provider/dispatch.rs::turn_steer` → `client.rs::turn_steer_outcome`：引导只发原生 `turn/steer`，不调用 `turn/interrupt`。正常响应结束不会终止共享进程。
- `providers/manager/heartbeat.rs`：心跳只更新 connection status，不调用 stop/kill。
- `providers/manager/release_control.rs` → Codex `instance_release_control`：SDK 连续空闲与 adapter 活动检查后，只停止和重建 Harness，不重启插件，不会产生新的 `provider.initialize`。因此正常空闲回收不足以解释本次整插件重新初始化。
- `gateway/provider_updates.rs`：每个插件的顺序 worker 容量是 64。`try_send` 遇到 Full 或 Closed 时，Gateway 调用 `PluginManager::fail_event_delivery` 终止该插件。此前把 Closed 也描述成容量超限，日志补充后分别记录。
- `providers/manager/events.rs`：非法 Provider 事件会把插件标记 Crashed 并 force kill；`providers/process.rs::fail_transport` 也会关闭传输并发送 Kill。
- `providers/manager.rs::ensure_historical_route_ready`：插件已停止、崩溃且可重试，或传输不可用时，历史读取会重启插件。因此“任务被中断，几秒后目录/历史恢复”可以由异常终止后自动恢复产生，不能据恢复成功推断原任务完成。

## 当前假设

事件 worker 积压/退出或传输异常触发插件终止，再由历史读取恢复，是与现有时间线相符的候选机制。非法事件导致的 Crashed 若保留不可重试错误，则历史读取会返回该错误，只有显式重启等操作才能恢复，不能把它一律套入自动恢复路径。代码证明这些路径存在，旧日志没有证明当时执行了哪一条；仍不能排除显式重启。原事故未稳定复现，不调整终止或队列策略。

## 已排除方向

- 引导未送达或被转成新任务：同一 turn 的正式原生用户输入和 Host accepted 账本反证。
- 引导一插入就结束：之后继续执行约三分钟。
- 任务正常完成：原生终态是 interrupted，缺少正常完成记录。
- 正常心跳断开直接杀任务、正常空闲回收重新 initialize 整个插件：现有代码没有这些行为。此结论不覆盖另一路径发生的故障。

## 已补日志

`provider_diagnostics.rs` 使用独立容量 256 的异步桥接，Tauri 在初始化应用日志时连接到 `code-pet.log`。输出 schema 为 `codepet.provider.lifecycle.v1`，包含原始时间、调用位置和 `diagnosticDroppedTotal`；不会经过正在积压的 Provider 事件 worker。队列满时只增加丢弃计数，不阻塞业务；极端日志洪峰仍可能损失诊断，需检查计数变化。

| event | 关键字段与用途 |
| --- | --- |
| `gateway.control_request` | callerScope、requestId、method、conversationId、turnId；记录 started/completed/response_cancelled、耗时、错误码，区分手机停止与响应取消 |
| `provider.turn_control` | 插件和实例、turn、PID、操作结果；确认真正路由到插件的 steer/interrupt |
| `plugin.lifecycle_requested` | generation、explicit_restart / stop_plugin / host_shutdown / plugin_removal / historical_route_recovery / explicit_release_interaction 等来源 |
| `plugin.process_bound` | generation 与 PID 的对应关系 |
| `plugin.state_changed` / `instance.state_changed` / `turn.state_changed` | 状态迁移、实例、turn、错误码；不复制能力目录或业务 item |
| `gateway.event_delivery_failed` | Full 或 Closed、插件、generation、容量64，区分队列积压和 worker 关闭 |
| `process.transport_failed` / `process.exited` | PID、传输错误码、退出码、系统退出状态（含信号）、归一化终止原因；即使旧 generation 不再发布状态，仍保留实际退出记录 |
| `instance.release_control_result` | 仅记录自动回收 released/error，含 generation、实例与错误码；正常 busy 检查不刷日志 |

日志字段采用白名单，不保存 catalog env、提示词、审批正文、stderr 全文或自由格式错误 details。异常长字符串会截断并标记 `fieldsTruncated`。这是诊断改动，不改变任务生命周期或事件队列上限。

为满足现存长文件修改约束，`providers/manager.rs` 从 2797 行按职责拆出 lifecycle、events、turn_control 和 validation（含附近测试），主文件降至 1421 行。公开 API 及 crate re-export 保持原有调用方式，仅新增日志 sink 接口。

## 验证结果

- `cargo check --manifest-path crates/Cargo.toml -p codepet-host --tests` 通过。
- `cargo test --manifest-path crates/Cargo.toml -p codepet-host --lib`：128通过、2忽略。包括 worker 饱和时不阻塞其他 Provider、Closed 与 Full 区分、路由及退出回归。
- `cargo test --manifest-path crates/Cargo.toml -p codepet-host --test manager_gateway -- --test-threads=1`：60通过。新增真实进程测试验证日志写入文件、引导不会暗中调用 interrupt、拒绝和取消可区分、手动停止、插件退出、显式重启、历史自动恢复、正文与环境值不进入日志。
- Tauri `cargo check --manifest-path src-tauri/Cargo.toml --locked --jobs 4` 通过；仅测试配置清空打包资源并关闭 macOSPrivateApi，不代表安装包验收。已有 vendor unused-unsafe 和 recent page dead-code 告警。
- `npm run check:source-size` 与 `git diff --check` 通过。

## 后续复现与风险

1. 安装包含日志的新桌面版本后，使用隔离会话连续 steer、手机退后台及断线重连，核对原 turn 持续执行与 PID；再分别手动停止、重启，检查触发来源不同。未运行真实手机/原生 Codex 长任务复现，不能声称原问题已经修复。
2. 用同一 pluginId/generation/PID 对齐 `gateway.event_delivery_failed`、`process.exited` 和恢复请求。如果先出现 Full/Closed，再出现归一化退出原因，才据此确认 worker 路径；只有 process.transport_failed 时继续按错误码查底层。
3. 原事故通知仍为 running，需要另行验证异常终止后的通知收敛；本次没有顺带修改通知业务。

## 未知项

谁触发了 01:08 的退出/重新初始化、是否存在原生 interrupt RPC，以及中断和退出的实际因果顺序均未确认。Bug 引入版本未确认。权限入口与引导置灰的既有修复仍是独立的未交付工作，不能用本次诊断替代其验证。
