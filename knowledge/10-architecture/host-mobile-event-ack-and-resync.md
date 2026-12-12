# Host 到手机的事件确认、边界补拉与刷新

## 背景和目标

手机退后台或通道变慢时，Host 仍需接纳 Provider 的运行状态、终态和队列变化。曾经 Gateway 的插件 worker 达到容量就调用进程终止逻辑。该路径可以从代码确认，历史引导任务中断的实际触发原因仍缺少事故现场证据。

第一版在 Host 与 Remote 的握手、真实远程会话和业务视图中实现。短缺口按游标精确回放。缓存覆盖不足时，手机读取最新业务状态。流式文本能恢复到什么程度取决于 Provider 的会话读取接口能提供哪些活动内容。

## 投递与累计确认

手机在握手请求中声明 `eventRead`。Host 在支持该模式时回显能力，Remote 随后用 `event.read` 建立长轮询。双方没有协商时继续使用 `event.subscribe`。LAN 和 RTC 共用已经过凭证认证、握手与活动通道准入检查的会话处理器。

1. 手机以握手游标开始，每次只发一个读取请求。每个请求的 `afterCursor` 同时确认手机已经接纳的上一批，或已经登记需要刷新的缺口。Host 对每个连接只保留上一页的边界，允许重试上一页或确认其结尾，拒绝无关 ACK。待回包时仍可处理心跳和普通 RPC。
2. Host 首次读取时固定 `untilCursor`。页内事件按公共游标顺序排列，以 `throughCursor` 结束。有后续页时，手机带原上界继续。回放期间新增的事件归下一轮。空闲读取最多等待 8 秒，新事件唤醒后留 35 毫秒合批。每页最多 64 条，事件编码合计最多 32 KiB，协议及追踪信封另计。
3. 手机暂停 ACK 时，Host 不再产生该手机的后续页。共享回放窗口继续运转。通道切换可从已接纳的游标发起新的读取。Host 重启通过握手清单 epoch 区分，来自旧通道的迟到响应会被手机丢弃。

## 公共缓存与缺口

公共主窗口按原顺序淘汰，淘汰的事件按序写入宿主本地的**分段磁盘缓存文件队列**（`event-cache/run-*/seg-*.log`，每段约 16 MiB，带 `seq + len + crc32` 校验与每 32 条一个偏移的内存稀疏索引，运行期总配额 256 MiB，单段按创建时间保留最多 15 分钟）。读取走操作系统 Page Cache 顺序/偏移读，避免在 Rust 堆上堆积大体积历史事件；超出配额或过期时直接删除最老整段文件，启动时清理其他进程的过期残留目录，退出时回收本次目录。若磁盘读写出错或 CRC 校验失败，立即失效受影响范围并退回刷新，绝不崩溃或返回损坏载荷。单条超出 32 KiB 页预算的事件仍触发刷新。可信本地 Notice 使用自己的窗口，远程页不会包含它们。

Host 记录实际丢失的最后一个公共游标，允许本地事件造成序号间隔。若缓存被淘汰、过期或 Provider 移除、generation 更换使旧数据失效，旧边界可能失去覆盖。Host 返回空页和新的检查点，置 `hasMore=true`、`refreshRequired=true`。第一版采用公共范围失效，因此一个来源的缺口也可能使其他来源的已打开视图需要刷新。

## 原生快照与未消费队列对账（单事实源）

Provider 原生存储是唯一持久事实源，磁盘缓存队列只作临时传输缓冲。当客户端在同一会话内执行首页 `conversation.get`（`cursor=None`）或 `conversation.resume` 拉取原生会话时，Host 在拉取前记录 `snapshotCursor`、拉取后记录 `responseCursor` 及快照内各 `item` 的终态/非空文本状态，并在该连接的 `event.read` / `event.subscribe` 投递时按三段切分：

- **`seq <= snapshotCursor`**：该会话已被原生快照覆盖的会话正文/状态事件（`turn.outputDelta`、`conversation.itemUpserted`、`turn.upserted`、`conversation.upserted`、`conversation.activityChanged`）直接跳过，同时正常推进 `throughCursor`，且不影响其他会话、审批和输入队列事件。
- **`snapshotCursor < seq <= responseCursor`（拉取重叠窗口）**：幂等全量事件（`itemUpserted`、`turnUpserted`、`conversationUpserted`）继续投递，但禁止把快照里已是终态的 `item` 回退成 `running`/`pending`；对于非幂等 `turn.outputDelta`，若快照内该 `item` 已是终态或已含非空文本则抑制重叠增量以防重字，若快照未落盘该 `item` 则保留增量。
- **`seq > responseCursor`**：全量正常投递；待客户端游标确认推进过 `responseCursor` 后自动清理围栏。

## 手机上的恢复

手机把检查点交给业务状态层，立即更新事件窗口起点。项目和普通会话分页按 Provider 失效，当前 Provider 从首页重读；已加载的项目会话范围重读，最近列表重新向 Host 取首页。过期窗口上的等待会结束。旧分页返回时，Provider 加载代次检查会丢弃结果。

可见的会话详情关闭旧增量窗口并读取会话正文和输入队列。恢复中的新缺口会让旧正文结果失效，并合并为下一次读取。恢复复用当前交互权；发送、引导和审批请求不参与重放。无读者的会话缓存直接清理。业务读取失败沿用页面自身的错误和重试状态。

收到缺口也会请求 `provider.list`。清单版本、移除事件和心跳负责判断 Provider 是否存在。来源暂时不可用、手机落后和缓存过期各有独立的状态来源。刷新不会更改设备连接状态。

## Provider 侧隔离

Host 在把状态交给共享分发器前，先按插件领取处理名额，每插件最多 64 个未完成更新，直到有序 worker 处理结束才释放。满额时上游等待该插件自己的名额。其他插件继续分发，慢手机也不会占用这些名额。等待超过 250 毫秒后记录插件 ID 与等待时间，便于区分业务处理延迟和手机回放延迟。真实进程退出和无效 Provider 消息仍沿用各自的故障路径。

## 验证路径

- Host 的 `event_bus/tests.rs` 覆盖跨块回放、私有游标间隔、幂等重读、固定上界、过期、超大事件和来源失效。插件准入测试占满 64 个名额，检查另一插件可继续处理，释放名额后原插件可以恢复。
- `tests/remote_lan_listener/event_read.rs` 通过真实配对和 TLS WebSocket 验证暂停读取时业务仍能执行、同页重读、未知 ACK 拒绝以及等待事件时的心跳。
- Remote 的 `acknowledged_event_reader_test.dart`、`provider_failure_isolation_test.dart`、`home_recent_conversations_test.dart` 和 `history_gap_detail_test.dart` 分别验证累计 ACK、分页隔离、最近列表重建和活动页面正文校准。
- 发布验证需在新版 Host 与手机端上运行长任务，切后台并切换网络，检查原生任务状态以及恢复后的列表和正文。自动化的 TLS 与 Flutter 测试不覆盖手机操作系统真实挂起及原事故复现。

2026-11-30 已在 macOS 工作树运行 Host 单元和集成测试、协议生成与兼容检查、Remote SDK 同步检查、Flutter analyze 与全量 Flutter 测试。额外的字节预算测试用约 35 MiB 事件触发容量淘汰，分别验证旧游标需要刷新和近端游标仍能重放。Tauri 库使用仓库的本地检查配置编译通过。手机系统挂起与长任务真机联调仍待验证。
