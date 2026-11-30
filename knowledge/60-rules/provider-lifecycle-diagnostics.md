# Provider 生命周期异常的持久化诊断

## 规则

会终止 Provider 的路径必须有可持久化的诊断，不能只写 stderr 或依赖业务事件窗口。记录插件、generation、PID、固定触发原因、错误码及进程实际退出状态；显式重启、历史读取恢复、自动空闲回收和用户 interrupt 要能区分。请求响应被取消不能被记录成原生任务已中断。

## 适用场景

Host Provider manager、进程监控、Gateway 事件 worker、桌面日志初始化，以及 steer/interrupt/release 的请求入口。

## 推荐做法

- 生命周期日志走独立有界异步 sink，连接应用轮转日志。不能经过发生故障的业务 worker，也不能在生命周期锁内等待写盘；丢弃计数必须可见。
- 用 `plugin.process_bound` 的 generation/PID 关联状态迁移和真实 `process.exited`。旧 generation 不再发布状态时，进程退出事实仍须保存。
- 插件名额已满时，记录准入等待。手机事件缺口走回放或业务刷新。只有进程退出、无效协议或显式生命周期操作才能据实记录相应终止原因。
- 字段采用白名单，只保留路由、状态及错误码，限制异常字段长度。不序列化 catalog env、消息、审批、stderr 全文或错误 details。

## 来源与验证

[2026-11-30 引导后中断排查](../40-runbooks/codex-steer-followed-by-interruption.md)发现原生 interrupted 与插件重新初始化，却缺少退出原因，手机日志也已轮转。

`manager_gateway::lifecycle_diagnostics` 用真实 fixture 进程验证日志写盘、引导/停止、请求取消、显式重启、崩溃后历史恢复、坏传输错误码和正文/env 排除；插件准入测试验证名额饱和后其他 Provider 仍可处理。真实手机长任务复现仍需安装包含诊断的新桌面版本。
