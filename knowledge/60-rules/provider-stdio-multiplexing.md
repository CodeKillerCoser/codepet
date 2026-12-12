# Provider stdio 复用边界

- Host 支持三个显式 profile：`stdio-jsonrpc-v1`、`stdio-codepet-zstd-v1`、`stdio-codepet-mux-v1`。内置 Provider 与旧 manifest 默认保持 mux；新 manifest v2 必须声明。只有 mux 在业务 initialize 前执行 CPMX bootstrap；另外两档按各自定界直接发送 initialize。未知/冲突 profile 拒绝，不猜测或回退。
- 连接状态、请求关联、编解码额度及事件业务队列按 Provider 隔离；共享接收入口只路由，不同步执行业务。接收 guard 随事件传到处理完成，不能在转交业务队列时提前归还。共享事件游标只保留短提交临界区，并保证游标和广播顺序一致。
- 声明容量必须验证方向、取值和一致性。分片长度在 body 分配前校验；decoded 长度在解压过程中限制，再核对实际值。
- normal、small、control 的发送/接收额度独立；control 方法来自生成 manifest，不维护另一份手写方法表。
- SDK 依赖方向为 runtime → message → 独立 `codepet-transport`（依赖 common）；原 transport 路径是兼容 facade。`MessageCodec` 由传输层定义、Provider 消息层实现；传输生产代码只能依赖传输 DTO，不引用 Provider 业务消息、方法表或 runtime。额度取得与持有仍属于传输层，超限 RPC 响应属于消息层。依据：[SDK 分层决策](../50-decisions/provider-sdk-layered-runtime.md)。
- 接收整消息字节预算在 GRANT 前取得，生命周期结束才释放；active receive lane slot 只约束并发接收解码并在解码完成后释放，且获取槽位必须采用有界异步背压而非 `try_acquire` 立即失败，避免下游事件队列（如 `UPDATE_CAPACITY = 64`）合法排队时把 `small_streams = 16` 耗尽并误杀健康 Provider。取消后台编码/解码 waiter 时，worker 仍持有额度直到其自身结束。回归：`holding_more_than_small_stream_slots_of_received_messages_does_not_fail_receive_lane`、`mux_event_burst_with_retained_downstream_permits_does_not_kill_provider`。
- Yamux driver 的 `incoming` 接收队列必须覆盖 `max_num_streams` 并对突发做有界缓冲或单流丢弃，不得因消费者短暂滞后直接返回错误杀掉整条连接。回归：`inbound_stream_burst_over_64_does_not_kill_mux_driver`。
- 只要底层 Yamux driver 仍存活，Host `run_mux` 的单流 `receive`/`acknowledge` 超时或错误、以及 Provider `event_task` 的单次事件发送失败都只丢弃该流/事件并记录固定分类诊断（不抄录自由错误文本），不得终止健康 Provider 进程。
- Provider 侧队列应对相邻的易失 `event.turnOutputDelta` 按 `(conversation, turn, itemId, contentId, kind, extension)` 合并（不跨越持久状态事件屏障），并在队列或字节预算承压时优先淘汰最旧的易失 delta，保护持久事件与主连接存活。回归：`interleaved_turn_output_deltas_coalesce_without_crossing_durable_barriers`、`ephemeral_deltas_evict_under_pressure_so_durable_events_still_succeed`。
- stream reset 终止传输等待，不能用作业务回滚承诺。重试非幂等请求前须按业务合同处理未知结果。
- 无事件的 Provider 也是合法实现。Runtime 自己持有发布器，不得因为 factory 忽略 sink 就关闭连接。回归：`mux_handshake_cancel_and_shutdown_use_the_production_sdk_runtime`。
- Host 向 inbound 消费者交付事件前必须持有其接收预算；事件 ACK 在消费者取走消息后发送，不能把大对象转到仅按条数限流的队列后提前归还字节额度。
- 有顺序要求的事件必须保序交付；队列接受不等于 Host 已处理。编码拒绝不应关闭健康连接，实际 I/O 故障应走统一清理。
- GOAWAY/EOF 后应允许消费 stream 已缓存的最后响应；runtime 成功退出前必须等待真实 stdout pump 完成，不能把 duplex flush 当作物理写入完成。回归：`shutdown_waits_for_the_blocking_output_pump_to_flush_and_finish`。
- 物理输入 EOF 必须显式传播到 duplex 写半端；物理输出泵失败必须即时通知 runtime，不能等待另一端 EOF。incoming 队列关闭不能替代 driver 错误结果。回归：`input_eof_and_output_failure_trigger_cleanup_without_waiting_for_other_pipe` 及三个 Provider 断管/坏帧进程测试。
- driver 所有权任务结束必须释放底层 I/O；任意 std Read 的阻塞泵不能占用 Tokio blocking pool，退出语义要覆盖 EOF 与进程终止。
- JSON byte 预算不是完整 RSS 限制。压测必须同时观察小 RPC、心跳、吞吐、事件、退出及异常恢复。

验证入口：[实现和测试矩阵](../10-architecture/provider-stdio-message-multiplexing.md)、[性能对照](../40-runbooks/provider-stdio-mux-validation.md)。修改生命周期或容量逻辑后，执行相关 mux 测试和 Host 子进程测试；更改 SDK 分发内容时额外执行导出包独立编译。

三个 profile、v2 manifest、独立 SDK 导出与黑盒插件验收见 [当前架构](../10-architecture/provider-transport-profiles-and-contract-sdk.md)。
