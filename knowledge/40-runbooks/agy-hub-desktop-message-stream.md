# Antigravity 桌面会话只有状态、没有实时正文

## 先分清两条链路

2026-12-13 对照本机 Antigravity Hub 2.36.0，摘要订阅能看到 90 条会话。只读订阅一条已有会话的最后 12 个步骤，返回的两条助手正文与历史接口一致。旧插件在隔离环境中能看到外部会话，但另一客户端发送后 7 秒内未收到正文事件。候选插件在相同条件下约 15 毫秒收到用户消息。

- 状态来自 `JetboxSubscribeToSummaries`。看到运行中只证明摘要可用。
- 正文来自 `StreamAgentStateUpdates` 的 `update.mainTrajectoryUpdate.stepsUpdate`。旧版只为插件自己发起的回合启动监听。外部回合没有本地的 `activeTurn`，不能用它作为推送的前提。
- Remote 按会话、回合及消息 ID 合并完整的 `conversationItemUpserted`。摘要或空消息提示不触发正文拉取。不要在手机上加定时刷新。

## 隔离复验

在 `plugins/agy-hub` 运行以下命令。需要 PATH 中有 agy，示例包适用于 Apple Silicon。

~~~sh
go test -race ./...
sh scripts/build.sh
env -i PATH="$PATH" LANG=en_US.UTF-8 python3 scripts/verify_desktop_stream.py dist/agy-hub-provider-darwin-arm64/bin/codepet-provider-agy-hub
~~~

脚本使用临时 HOME 和两个独立 SDK 进程。第一个进程启动原生 Hub，第二个附着同一个 Hub 并打开会话。第一个进程发送合成输入后，只从第二个进程的事件流验收正文。无需真实账号。该检查只证明外部输入推送，不证明模型回复成功。

## 定位缺口

1. 确认打开详情时已获得交互，Provider 复用了桌面 Hub。只启动摘要页、CLI 存储或插件自管 Hub 不会建立桌面正文订阅。
2. 检查首帧和增量的绝对索引。同一索引更新应覆盖原项，重连重放相同内容不能再发一条。索引缺口通过重新订阅恢复。用 `TestDesktopStepsMatchSnapshotAndPreserveIdentity` 对照历史映射。
3. 会话空闲约 30 秒后回收流。已经打开过且未显式释放的会话，在摘要变为运行中或步骤数变化时恢复。回收后首条消息可能多等一次摘要轮询。检查释放、实例停止、Hub 更替和本地发送时旧订阅是否退出。观察器不能代替桌面处理审批或中断。
4. 在模拟器已打开详情后从另一个进程发送唯一标记，验收正文只出现一次。对照 Host 请求，应只有首次打开所需的 resume，推送后无额外 get。常规验收按 [Provider 模拟器流水线](provider-emulator-acceptance.md) 另跑，不能用外部输入成功代替完整收发。

## 验证边界

专项验收 83573b5d22de48c1 通过，Remote 7fa3670 未改动。常规验收在隔离环境没有得到完成的模型回合。新旧插件单独检查均没有可选模型，原生执行器报告缺少有效模型。真实账号下的长回复生成频率仍需单独验证。
