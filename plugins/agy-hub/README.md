# Antigravity Hub provider

Code Pet 的独立 Go 插件，ID 为 `dev.codepet.agy.hub`。插件默认启动一个面向 `~/.gemini/antigravity` 的本机 `agy --hub` 承载项目、IDE 会话与新建会话；当列表发现未索引的 CLI 会话或打开/续聊位于 `~/.gemini/antigravity-cli` 的会话时，按需拉起第二个 `--app_data_dir=antigravity-cli` 子进程路由读写。原有 Antigravity ACP 插件有独立的 ID 和数据目录，两者可以同时安装。

## 安装

在已登录 Antigravity 的 Mac 上解压与架构匹配的包，在 Code Pet 的「智能体 → 本机运行时 → 添加自定义 Provider」中选择包里的 `codepet-provider.json`。升级已有版本时，先在设置中移除旧的 `dev.codepet.agy.hub`，再重新导入新版包的 `codepet-provider.json`（升级桌面端不会自动替换已导入的独立自定义 Provider）。手机上的设备页面选择 **Antigravity Hub**。使用现有 Provider SDK v4；运行时会查找本机的 `agy`，也接受实例设置 `agyExecutable` 指定的绝对路径。

## Mac 主机代理

插件每次启动 Hub 时读取代理配置。若插件进程已有非空的 `HTTP_PROXY`、`HTTPS_PROXY` 或 `ALL_PROXY`（含小写形式），Hub 原样继承。需要显式指定 HTTPS 出口时，使用 `HTTPS_PROXY`。否则插件读取 macOS 当前启用的手动网页代理和安全网页代理分别传给 Hub；若未启用 HTTP(S) 手动代理但启用了 SOCKS 代理，则注入 `ALL_PROXY=socks5://...`。地址和端口取自系统设置，插件到 Hub 的本机 RPC 始终直连。

系统旁路列表中可用域名、IP 和 CIDR 表达的条目会与已有 `NO_PROXY` 去重合并。macOS 的 `<local>` 简单主机名规则无法在 `NO_PROXY` 中等价表示。自动代理脚本（PAC）和自动发现不自动转换。更换系统代理后重新启动 Hub 实例即可重新读取配置。

## 桌面会话实时正文

从 Remote 打开会话后，插件对已连接的外部 Hub 建立只读订阅。桌面发送的新消息、助手回复和工具步骤通过现有消息事件更新，手机无需自动刷新。关闭交互会取消订阅。会话空闲约 30 秒后插件回收连接，后续运行或步骤数变化时从摘要恢复订阅。

插件不接管桌面任务的审批、引导或中断。Code Pet 发起的回合沿用原有处理流程。旧版 Hub 若没有提供步骤推送，仍可使用手机的“刷新会话”。

## 数据和权限

- 项目列表和创建使用 Hub 的本地项目接口。列表展示包含本机文件夹的未归档项目。项目内创建的会话携带原生项目 ID。
- 最近对话来自 Hub 的摘要订阅。打开时加载原生历史，同一对话可以继续发送、引导和中断。项目、会话、消息的归属均使用原生 ID 或与原生步骤关联的稳定 ID。
- 模型来自 Hub 模型目录。权限根据当前账号开关、沙箱和管理策略展示，选择写入单个原生会话。开启相应能力时可见 Request Review、Default、Auto、Turbo。管理策略生效时沿用 Hub 策略，插件不开放覆盖入口。
- 使用当前安装版本的 Hub 内部接口。本机联调版本为 agy 1.5.20。升级后应重新运行验收，尤其检查摘要、权限读回和回合结束。

## 构建和验收

运行 `sh scripts/build.sh` 生成目录和压缩包。运行 `python3 scripts/verify_projects.py <插件可执行文件>` 可在临时主目录验收项目创建、幂等重试与会话归属。运行 `go test -race ./...` 检查 SDK 契约和转换逻辑。

`python3 scripts/verify_hub.py dist/agy-hub-provider-darwin-arm64/bin/codepet-provider-agy-hub` 通过 SDK 启动真实 Hub。它会在当前登录账号创建带有 Code Pet Hub 验收标题的对话，发送测试消息，检查并发、重启后续聊、引导去重和中断。测试消息会产生正常的模型用量。
