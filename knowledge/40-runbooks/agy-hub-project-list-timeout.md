# Antigravity Hub 本地项目列表为何会等云端账号刷新

## 现场与对照

2026-12-02，Android 模拟器首次加载和点击重试均出现项目加载超时。Mac 运行 Code Pet `0.3.12-beta+0634da8`、Hub Provider `0.1.1`、`agy 1.5.20`（Language Server `2.36.0`）。安装插件与原打包目录的可执行文件 SHA-256 均为 `d2f99eb9d069a5481ef0dacc2147a343c9e9b201ca429fd55433f6b00bec1abc`。以下为北京时间。

| 环境与请求 | 结果 | 区分了什么 |
| --- | --- | --- |
| 同一模拟器、同一 WebSocket，Codex 项目列表 | 88 ms 成功 | 同一个 Gateway 可以传输项目响应，Codex 使用独立进程和原生接口 |
| 00:54:45，选中 Hub，三个请求几乎同时发出 | `conversation.recent` 36 ms，`conversation.list` 108 ms；`project.list` 10,035 ms 后收到错误 | Host 的最近列表和插件的对话清单可复用快照。项目列表每次都进入原生枚举 |
| 00:58，单独重试，`remote-61` | App 在 00:58:19.357 报 10 s 超时，19.377 收到 320 字节的错误响应 | 初始加载并发不是触发前提。20 ms 是 App 报错到收到响应的间隔 |
| 绕开 App、Host 和插件，直接并发请求正在运行的同一个 Hub | `ListProjects(LOCAL)` 29.598 s 后 HTTP 200、4 个 ID；`ReadProjects` 读 3 个磁盘项目 0.001 s；新订阅的首帧 29.601 s、86 条摘要 | 同一个 loopback 服务仍能及时响应其他读取。新开订阅和消费既有快照会有不同延迟 |
| 相同 Hub 的快速窗口 | 枚举约 2 ms；另一次用枚举返回的全部 4 个 ID 批读约 1 ms | 第 4 个是原生特殊 ID `outside-of-project`。完整批读也能很快完成 |

复核入口为 `adb -s emulator-5554 logcat -d -s flutter` 与原 Hub 的 `~/.gemini/antigravity/log/cli-20261201_234632.log`。后者在 00:58:03 和 00:58:33 记录了访问 Google OAuth 的 deadline，00:58:33 同时记录 `Cache(userInfo)` 刷新失败。时间重合仅用于定位窗口，阻塞归因来自下述独立实验。

## 竞争假设与独立实验

1. **Host 管道或插件锁排队。** 直接调用 Hub 原生 HTTP/Connect 后仍可超过 Host 的 10 秒预算，这两层都不是复现慢枚举的必要条件。
2. **枚举目录或读取某个项目卡住。** 已知 ID 的并行读很快。对本机安装二进制的 Go 行号表和 arm64 调用顺序核对显示，本地项目枚举已经返回，随后才记录 `projects_listed`，属性含 `num_projects`。独立进程的慢请求栈正处于这个后续调用中。
3. **同步遥测需要云端用户信息。** 用同版本、同账号和相同项目目录分别启动临时数据目录的 Hub，只读项目。直连组移除子进程的 HTTP(S)/ALL 代理变量；代理组继承本机有效代理。直连组在账号缓存需要刷新时出现慢请求，对该诊断子进程采集 Go 栈；代理组启动期账号状态刷新约 3.6 s，刷新后本地枚举约 2 ms。另在临时未登录主目录复制相同的 3 份项目文件，直连枚举约 7 ms。直连的已登录进程也有约 2 ms 的快速窗口，单次成功不足以判定故障消失。

下列摘录来自同一个慢 `ListProjects` goroutine，按调用方向排列。栈来自隔离实例，线上实例在排查期间持续运行。原生实现为闭源构建，文件行号取自该版本的运行时栈。

```text
Server.ListProjects                          rpcs_projects.go:68
local.Backend.ListProjects                   backend/local/projects.go:344
CompositeTelemetryClient.RecordAnalyticsEventString
AntigravityClient.RecordAnalyticsEventString telemetry/client/client.go:877
AntigravityClient.logSanitized               telemetry/client/client.go:624
AntigravityClient.redactUserDataInPlace      telemetry/client/redaction.go:22
CodeAssistClient.SkipTelemetry               code_assist_client/telemetry.go:24
CodeAssistClient.FetchUserInfo → fetchUserSettings → userInfo cache
fetchUserInfo → getCAICProject → loadCodeAssistResponse cache
Cache.forceRefresh → singleflight.Group.Do → fetchLoadCodeAssistResponse
oauthTransport.RoundTrip → http.Transport.poolGetConn → runtime.selectgo
```

### `projects_listed` 具体记录什么

在本机 `agy 1.5.20` 的 arm64 实现中，`backend/local/projects.go:344` 位于收集完非空项目 ID 之后、返回响应之前。有遥测客户端时，调用点取结果列表的长度，转成十进制字符串，以 `num_projects` 为键，再用事件名 `projects_listed` 调用 `RecordAnalyticsEventString`。一次枚举产生一次事件调用，项目名称、ID 列表、目录路径和文件内容均未作为项目属性传入。此处统计原生响应里的 ID 个数，包含此次返回的 `outside-of-project`。插件随后才按归档状态和本地根目录筛选手机展示的项目。

通用遥测包装层还会复制事件属性，并有从运行环境填入 `ideName`、`ideVersion`、`os`、`machineId`、`subclientType`、`environmentType` 的代码分支。二进制的调用路径显示它随后构建分析事件、处理脱敏并将符合条件的事件入队。上述字段来自静态实现；慢请求栈只证实执行到了脱敏判断，无法据此还原该次最终发送的字段值或证明服务端收到了事件。

采样中该请求正在执行合并后的刷新。HTTP 连接池等待可用连接，同进程的拨号 goroutine 停在 `netFD.connect → FD.WaitWrite → runtime_pollWait`。Darwin 的 Go netpoll 在 kqueue 上等待 socket 可写，再检查连接结果。原 Hub 的 `lsof -anP -p <Hub PID> -iTCP` 同时显示外部 443 连接处于 `SYN_SENT`，本地 HTTP 连接已建立。原 Host、插件及 Hub 环境均只有 `NO_PROXY/no_proxy`，没有 HTTP(S)/ALL 出站代理。本机对 OAuth 地址做不带凭据的对照，直连已解析 DNS，3 秒内 TCP 未连通；经系统配置的本地代理约 0.56 s 完成 TLS，收到 HTTP 响应。OAuth 和 `loadCodeAssist` 均可处在这条账号读取链上，单个 SYN 的归属不能仅凭同进程的 socket 列表判断。

## 各层如何表现为 10 秒

插件的 `catalog.go::projects` 先调用 `ListProjects(LOCAL)`，再按 64 个 ID 批读 `ReadProjects`；`hub.go::short` 为每次原生调用设置 **25 s**。长寿命摘要订阅在后台维护 `summaryCache`，已就绪的会话读取无需重新订阅。

Host 的 `providers/process.rs::request_value_until` 以 **10 s** 包住交换过程。该插件使用 JSONL，Host 发送后在 `process/transport.rs` 等待对应请求的 oneshot。到期走 `provider_request_timeout`、`stage=stream`，移除待处理项；该动作不会取消已经发往原生 Hub 的 HTTP 操作。手机 `device_session_provider_loading.dart` 从发起 Gateway 请求开始计自己的 **10 s**。这解释了 UI 的泛化错误和稍晚的回包。旧回包只有状态、长度和时间记录，无法逐字还原其正文；精确到哪次 OAuth 调用也没有当时的现场栈。

## 复核与处置

使用 Host 所启动的 `agy --hub --hub-port=...` 的端口选择对应发现文件。以下独立探针只连本机，读取项目数量并报告耗时。此次使用默认 4 秒时，慢窗口中枚举在 4.002 s 报超时，已知 ID 的读取在 0.002 s 返回 3 个项目。改用 `--timeout 40` 可观察超过 Host 预算的迟到结果。两种运行都不需要修改 App 或构造延迟。

```sh
ps -axo pid,ppid,command | rg '[a]gy --hub --hub-port='
hub_port=55328  # 替换为上一步中 Host 子进程的实际端口
python3 plugins/agy-hub/scripts/probe_project_timeout.py \
  "$HOME/.gemini/antigravity/daemon/hub_${hub_port}.json"
```

本轮仅在独立 Hub 实例中用可达的 HTTPS 代理验证了账号刷新的耗时。运行中的 Host 未部署该配置。

2026-12-02 核对官方文档时，Google 的 VS Code 扩展设置明确把 `agy --hub` 列为扩展的后台服务，`antigravity.serverPort` 可指定监听端口。扩展及其后台服务支持通过 `HTTPS_PROXY` 等标准环境变量访问外网，并让本机连接绕过代理。此前对照实验使用这一出站网络机制验证了账号设置刷新对枚举耗时的影响。[VS Code 扩展设置及代理说明](https://antigravity.google/docs/ide/extensions/vscode/)

Code Pet 还会自行启动 Hub 并向本机 `LanguageServerService` 调用 `ListProjects`。此次检索未找到 Google 将该 RPC 列为第三方受支持接口的说明。Google 在附加条款第 6 条和 FAQ 中明确允许第三方 UI 通过 ACP 等受支持接口调用未修改的 Antigravity。若评估迁移，需要单独验证本地项目枚举能力。[第三方软件 FAQ](https://antigravity.google/docs/faq)、[附加条款第 6 条](https://antigravity.google/terms)、[ACP 接入文档](https://antigravity.google/docs/ide/extensions/acp/)

### 关闭官方账号遥测开关后的实测

2026-12-02 在同一台 Mac 上复测 `agy 1.5.20`。CLI 的 `/config → Enable Telemetry` 随账号保存。通过能联网的临时 Hub 读取原有账号设置，只将 `telemetryEnabled` 从 true 改为 false。两个新启动的联网 Hub 均通过 `FetchUserInfo` 读回关闭状态。账号保留为 off。[官方设置说明](https://antigravity.google/docs/workspace)、[CLI 配置参考](https://antigravity.google/docs/cli/reference)

分别在关闭前后启动独立的已登录 Hub，保留相同项目目录，移除子进程的出站代理。从启动起按相同时间点测量真实 `ListProjects(LOCAL)`，同时按已知 ID 请求 `ReadProjects`。下表是启动后约第 40 秒发出的同一组读请求。

| 账号设置和云端连接 | 原生枚举 4 个 ID | 对照读取 |
| --- | ---: | ---: |
| 开启，直连云端超时 | 30.004 s | 3 个磁盘项目，0.002 s |
| 关闭，直连云端超时 | 30.004 s | 3 个磁盘项目，0.002 s |
| 关闭，经代理读回账号设置后 | 0.002 s | 批读全部 4 个原生 ID，0.001 s |

两个直连组在启动初期都能毫秒级返回，慢窗口均记录了 `Cache(userInfo)` 刷新失败。关闭后，在另一个独立直连实例中等同一个枚举请求超过 11 秒再取栈，实际调用仍是 `RecordAnalyticsEventString → redactUserDataInPlace → SkipTelemetry → fetchUserSettings → fetchUserInfo → fetchLoadCodeAssistResponse → poolGetConn`。这确认账号开关生效后，新 Hub 仍可能为了读取该偏好而超过 Host 的 10 秒预算。取栈时尚在判断阶段，无法由此推断事件最终发送。已安装的原 Hub 没有重启，关闭后的另四次原生枚举在 0.001–8.381 s 之间，也符合缓存时机不同的表现。

Google 另为 ACP 服务提供 `agy acp --disable-telemetry`。本机 `agy acp --help` 列出连字符与下划线两种拼写，实际传给 Provider 使用的 `agy --hub` 时二者均报未知参数、退出码 2。该版本不能把 ACP 参数用作 Hub 的启动级修复。[官方 ACP 参数](https://antigravity.google/docs/ide/extensions/acp/)

原生长期修复点是让用户信息刷新和遥测脱敏离开本地项目列表的响应路径，账号服务不可达时仍能返回本地数据。验收应覆盖已登录、已有项目、账号刷新失败和热缓存四个条件，并核对取得相同的项目 ID。调长 App 的等待时间只影响哪一层报错，不能使 Host 在 10 秒内取得项目。

本轮执行了上述探针的默认和 40 秒读超时两种调用，以及 Python 语法检查、`ruff check --no-cache plugins/agy-hub/scripts/probe_project_timeout.py` 和 `npm run check:source-size`，均完成。探针耗时见上表与复核步骤。此次交付为排查记录和独立读取工具，没有候选 Provider 包。

### macOS 候选插件的系统代理复验

从插件进程移除 HTTP、HTTPS、ALL 的大小写代理变量，用临时主目录启动候选包。启动边界的无凭据 HTTPS 探针访问 Google OAuth 主机，连接的实际对端是系统设置里的 `127.0.0.1:7897`，CONNECT 返回 200，含 TLS 和源站响应共 0.87 秒。随后同一启动路径执行原版 Hub，验证项目创建、枚举和会话归属。在另一个隔离目录，从最终归档解包启动，三个项目连续三次通过 Provider SDK 枚举，分别耗时 1.1、0.9、0.7 毫秒。这一组验证的是代理传递和本地 RPC，已登录账号的冷缓存实验见上表。

插件在 `launchHub` 创建子进程时检查父进程的显式代理环境；缺省时从 macOS 读取有效的手动 HTTP(S) 代理并合并旁路地址。系统代理切换后重启 Hub 生效。插件与 Hub 的回环 HTTP 客户端仍直接连接。回归检查包括 `go test -race ./...`、`go vet ./...`、Linux/Windows 交叉构建以及 `npm run check:source-size`。

Android 模拟器的候选归档 SHA-256 为 `d378cb542c579a7058b78f4bf319a563910f8b1e0c11db0ead9463ac11c60dd3`。隔离 Host 的 Gateway 首次项目列表用时 3.61 毫秒，创建项目后的刷新为 2.01 毫秒。继续新建会话时，未登录的隔离环境返回 `permission selection unavailable`，手机停留在新建表单。完整验收记录位于 `artifacts/provider-acceptance/494e0b3c03ad44cc/report.json`。候选包尚未部署到现有 Host。

### 2026-12-10 复现与 0.1.2 修复

#### 证据与定位

1. **已安装插件未更新到含代理修复的版本**：本机运行中的 `/Users/wangxin/Library/Application Support/code-pet/versions/providers/dev.codepet.agy.hub/bin/codepet-provider-agy-hub` 仍为 2026-12-01 的 `0.1.1`（SHA-256 `d2f99eb9...`，不含 `scutil`/代理注入逻辑）。`dev.codepet.agy.hub` 是独立导入的自定义 Provider，升级 `Code Pet.app` 不会自动替换它。因此其子进程 `agy --hub` 仍缺少 `HTTP_PROXY`/`HTTPS_PROXY`，`instance.start` 超过 Host 10 秒超时后以空能力（`selection: {}`）就绪，随后项目内 `conversation.create` 经 `h.project -> ListProjects` 卡死 30 秒触发 `Provider conversation.create timed out waiting for stream`，打开旧会话时 `conversation.acquireInteraction` 因持久化 `model`/`accessModeId` 与空能力冲突报错。
2. **运行中 Hub 无法发现新建的外部 IDE 对话**：对照运行中的 `agy --hub`（`hub_53430.json`）与新启动的同版本 Hub，发现 IDE 在 Hub 启动后新建的 `.db`（如 `9f1a584f-...`、`c2ac9746-...`、`1a40850b-...`）不会出现在既有 `JetboxSubscribeToSummaries` 流中。隔离目录对照实验确认：Hub 启动后向 `~/.gemini/antigravity/conversations/` 放入新 `.db`，2.5 秒后摘要流仍为空；对其调用一次 `LoadTrajectory` 返回 HTTP 200 后，该对话立即进入 `JetboxSubscribeToSummaries`。
3. **CLI 来源会话位于 `~/.gemini/antigravity-cli` 导致主 Hub 加载返回 HTTP 500**：已安装实例的 88 条摘要中，66 条为通过 `agy` CLI 创建的会话，其 `.db` 位于 `~/.gemini/antigravity-cli/conversations/`。用 `--app_data_dir=antigravity` 启动的单个 Hub 对这些 ID 调用 `LoadTrajectory` 均返回 HTTP 500 `failed to load trajectory`；改用 `--app_data_dir=antigravity-cli` 启动的 Hub 则可正常返回 `200` 并读出完整步骤（例如 `4174731a-...` 含 36 步）。

#### 0.1.2 修复内容

- `plugins/agy-hub/catalog.go` / `inventory.go` / `hub.go` / `lifecycle.go` / `get.go` / `turns.go` / `provider.go`：
  - **双源发现与按需 CLI Hub 路由**：主 Hub 仍以 `--app_data_dir=antigravity` 启动，承载项目、能力与 IDE/新建会话；新增按需拉起的次级 `cliClient`（`--app_data_dir=antigravity-cli`，共享模型映射与代理配置，随实例停止/关闭一起清理）。
  - `summaries()` 在流就绪后扫描对应 `app_data_dir` 的 `conversations/*.db`（含 `.db-wal` 变更指纹），对未索引的新增 `.db` 按需调用 `LoadTrajectory` 并等待最多 1.2 秒让 `JetboxSubscribeToSummaries` 推送入缓存。
  - `refreshNative` 同时接纳 `antigravity` 与 `antigravity-cli` 两个来源的本地会话（并在发现未出现在主摘要中的新 CLI `.db` 时按需拉起 `cliClient` 合并摘要），仅过滤两端磁盘均已不存在的残留条目；`conversation.get`、`conversation.acquireInteraction`、`turn.start` 经 `hubForConversation` 按会话来源自动路由到对应 Hub。
  - `h.project(id)` 直接调用 `ReadProjects([id])`，不再通过 `ListProjects` 全量枚举，消除 `project.get` 和项目内 `conversation.create` 对 `ListProjects` 的依赖。
- `plugins/agy-hub/lifecycle.go` / `capabilities.go` / `inventory.go` / `trajectory.go`：
  - `normalizeSelection` 区分显式请求输入与持久化历史选择：显式传入不可用模型或权限仍返回 `invalid_request`；持久化旧选择失效或冷启动能力为空时自动回退默认或清空，不再阻断 `conversation.acquireInteraction`。
  - 后台轮询在能力缺省时每 15 秒尝试刷新 `capabilities()` 并同步模型映射到 `cliClient`、`event.instanceStatusChanged`；`hubClient.models` 增加读写锁避免并发数据竞争。
- `plugins/agy-hub/proxy_darwin.go`：合并覆盖环境变量时去重已有的 `NO_PROXY`/`no_proxy`；仅配置 SOCKS 系统代理时回退注入 `ALL_PROXY=socks5://...`。
- `plugins/agy-hub/provider.go`：插件版本升级至 `0.1.2`。

#### 验证与剩余限制

- 自动化检查：`cd plugins/agy-hub && go test -race -v ./...`（8 项全通过）、`go vet ./...`、Linux/Windows `CGO_ENABLED=0` 交叉编译、`npm run check:source-size`、`sh plugins/agy-hub/scripts/build.sh`、`python3 plugins/agy-hub/scripts/verify_projects.py`。
- 剥离全部代理变量模拟 Finder 启动并连接真实登录账号验证：`instance.start` 3.80 秒返回 20 个模型与 4 项权限，子进程注入 `HTTPS_PROXY=http://127.0.0.1:7897`；未打开 CLI 会话前仅运行 1 个子 Hub；`conversation.list` 返回全部 91 条（IDE 25 条 + CLI 66 条）；目标 IDE 对话（`9f1a584f-...`、`c2ac9746-...`）与 CLI 对话（`4174731a-...` 28 项、`295df4bc-...` 10 项）均成功 `acquireInteraction` + `conversation.get`（打开 CLI 会话后按需拉起第 2 个 CLI Hub）。
- 隔离动态写入测试确认：Hub 运行期间分别向 `antigravity/conversations/` 与 `antigravity-cli/conversations/` 放入新 `.db` 后，双源会话均在下次 `conversation.list` 自动发现并成功获取控制权与历史。
- Android 模拟器候选包验收（runId `b342369e97614e5e`，归档 SHA-256 `5a81639c953e144ee0455f888071e7e3889d66cd243d691f7ea28ac71844e352`，记录位于 `artifacts/provider-acceptance/b342369e97614e5e/report.json`）：未登录隔离环境下 `pair`、`discover`、`project-list`、`project`、`create` 与 `conversation.resume` 均通过，止步于需要已登录账号的 `send` 阶段。
- **剩余限制**：原生 `agy --hub` 一旦将某个对话加载进内存后，外部 IDE/CLI 继续写入同一个 `.db` 不会因再次调用 `LoadTrajectory` 而刷新内存副本；已安装桌面端需手动移除旧的 `dev.codepet.agy.hub` 并导入 `0.1.2` 包后生效。
