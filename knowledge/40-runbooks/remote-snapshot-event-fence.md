# 手机快照游标无法在订阅事件中找到

## 现象

2026-11-29 手机截图显示 IPv4 连接在线，Codex 项目、普通对话和最近列表同时报 `Snapshot cursor was not found in the subscribed event window`。当时 Mac 刚更新至 `0.3.12-beta+8e75ee3`，手机最近交付为 `0.1.4+5` / `d992534`；截图本身未提供手机实际 buildRevision，不能据此声称实体端已经完整复现。

## 证据

- Host 原 `gateway.rs` 的 `GatewayEventBus::publish` 给所有事件递增序号；`current_event_cursor` 返回这个序号，而 `GatewayEventSubscription::next_event` 和 `replay_events` 会过滤 `NoticeChanged`。于是可返回一个手机永远收不到的快照边界。
- 远程通道 `remote/channels/session.rs` 由独立任务转发事件和业务响应，即使共用发送队列，也没有保证边界事件先于响应入队。
- Remote 原 `GatewayEventWindow.install` 在响应后立即查缓冲，缺边界就抛截图中的异常。`ProtocolGatewayClient` 对未知/不支持事件只推进 latest cursor、不交给事件窗，形成另一种围栏缺口。

## 根因

快照围栏混用了本地与远程的事件范围，同时把“响应到达”当成“事件已追上”。这属于业务同步错误，设备保持在线符合连接与业务隔离规则。截图没有逐事件日志，无法判定当次究竟命中了哪一种缺口；上述路径均由代码和定向注入验证。

## 引入历史

`3a47f544`（统一 Notice 发布）在共享事件总线上加入本地通知过滤；该路径会使远程水位不可观察。手机立即安装围栏及未知事件跳过策略的最初引入提交未确认。

## 修复方案与涉及模块

- Host `gateway/event_bus.rs`：按远程与本地分别维护水位、回放缓存和广播队列，公共序号允许有私有事件造成的间隔；回放过期依据实际淘汰序号，不把序号间隔误判为丢失。短锁仍原子完成序号分配、入回放和广播；大载荷淘汰在锁外释放。
- Host `gateway.rs` 保留 `GatewayEventSubscription` 公开 re-export；Tauri bridge 改用本地水位开始本地订阅，避免本地通知已淘汰时错误地从旧远程水位订阅。
- Remote `GatewayEventWindow` 新增最长 5 秒的精确边界等待；关闭、流完成和异常立即中断。项目、普通对话、分页、最近和详情在等待后重新检查租约/epoch，再安装快照。
- Remote 协议适配器为事件窗保留不含业务载荷的未知事件标记，业务观察流继续忽略这些载荷；流错误同时传递给窗口和业务观察者。

## 验证结果

Host 基线 `8e75ee3`，Remote 基线 `d992534`。定向注入覆盖通知洪泛、私有序号间隔、真实淘汰、本地回放顺序、响应先于事件、未知事件、缺失超时、关闭与断流；还覆盖等待期间 Provider 同代移除重装后旧结果不得回写。

Host lib 126 项、manager_gateway 59 项、provider_profiles 3 项、LAN/RTC 4 项、terminal_gateway 3 项通过；共 5 项既有外部/现场探针按原约定忽略。Tauri lib 在既有检查配置下编译通过：`TAURI_CONFIG='{"app":{"macOSPrivateApi":false},"bundle":{"resources":[]}}' cargo check --manifest-path src-tauri/Cargo.toml --lib`。保留已有 warning。

Remote 全量 552 项通过（设置真实 Host PTY probe 路径，未跳过该跨语言用例）；最后补充安装期状态保护与边界重复去重后，相关 72 项再次通过，最终 analyze 无问题、两仓库 diff 检查通过。修复文件经基线内容比对后同步回原 Host 工作区（原有用户文档改动保留），该工作区 Gateway 相关 10 项再验通过。源码尺寸无违规；`tauri_bridge.rs` 原有 1530 行，本轮只替换一个 getter、不新增职责或行数，已审查，后续增长应拆出观察订阅模块。日志、精确补丁与文件摘要保存在 `artifacts/snapshot-fence-20261129/`。

## 回归防线与规约候选

规则已补充到 [连接与业务隔离](../60-rules/remote-connection-business-isolation.md)。修改可见事件范围必须同时检查快照水位、实时发送、回放及缓存淘汰；客户端不得解析 opaque 游标，不得用 sleep、吞掉围栏错误或自动重放写入替代同步。

## 未知项

本轮是源码修复与本地验证，尚未重新交付安装包或在用户实体手机重测。应用生效需要同时部署修复后的 Host 和 Remote；等待超时不代表已经取消远端读取。
