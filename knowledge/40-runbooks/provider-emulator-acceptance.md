# Agent Provider 的 Android 模拟器验收流水线

一个 Provider 可以在桌面显示在线，却在手机端打不开项目、发完消息没有回复，或退出后无法继续。交付会话型 Provider 时，用待分发的插件包走一次实际的 Remote 界面。开发者从本轮报告定位失败，修复后用新的候选包重跑。每次运行有独立 runId。

## 本地入口

准备 Python 3.12+、Rust、Node 24+、JDK 17、Flutter、Android SDK 和 CodePet Remote 的本地 Git 仓库。CI 固定 Flutter 3.47.2 和 Remote 提交，具体版本见工作流。适用的 Host 是 macOS 或 Linux，模拟器 ABI 是 arm64-v8a 或 x86_64。首次使用时在 Android SDK 安装系统镜像、创建 AVD，用 `emulator -list-avds` 查看名称。

~~~sh
npm run providers:accept -- \
  --package /path/to/provider.tar.gz \
  --remote /path/to/codepet-remote \
  --avd CodePet_API_36
~~~

`--package` 也接受含 `codepet-provider.json` 的交付目录。归档中的 manifest 可位于根目录或一层包目录。插件在 Host 上运行，包里的原生二进制要匹配 Host 系统和架构。有多个实例时传 `--instance <Gateway实例ID>`。对已启动的 QA 模拟器用 `--device emulator-5554`；仅有一个在线模拟器时可省略。指定 `--avd` 会临时启动无窗口、只读实例并在结束时关闭。正在独占运行的同名 AVD 可直接使用其 serial。

Remote 取 `--remote` 当前 HEAD 的已提交内容，构建在临时 checkout 完成。独立 QA application ID 使用原生安全存储、LAN 配对和 TLS 指纹校验。Rust 示例调用正式 `PluginManager.import_plugin`、Gateway 和 LAN 服务，Host 身份、数据库、工作目录及 Provider 的 HOME/XDG 都是临时的。配对只放行本次随机命名的客户端。归档、Host、Remote 使用同一轮候选包快照。

## 在模拟器上验收什么

| 场景 | 通过条件 |
| --- | --- |
| 配对与发现 | 客户端保存本轮凭据，生产首页出现指定实例，包 ID 对得上，实例就绪且能力已加载。 |
| 项目与新建 | 声明项目列表时，加载状态必须成功。声明创建项目时，从界面建项目，校验根目录，在项目内新建并核对会话归属。其余走「聊天」入口，在隔离工作目录新建。 |
| 首轮输入与输出 | 实际输入框可用，点击发送；收到本会话成功终态。历史中同一轮同时有用户输入和带本轮标记的助手回复，界面助手消息可见，草稿已清空。对有增量的回复核对流式 item 和持久化消息身份。 |
| 重连、最近与继续 | 销毁 App 的 Flutter 根组件，用已配对凭据重建生产连接。支持最近列表时点击刷新并打开同一会话，否则从项目或聊天列表重开。要能看到旧回复，并在原会话完成第二轮。 |
| 运行中引导 | 在独立新会话中等到首段输出，从输入框加入队列，再从该项菜单点「引导」。正式用户消息必须属于原活动轮次，队列清空，原轮次输出只可能由新指令触发的 ACK 并完成。重开后核对原输入、引导、回复各一份，再发一轮验证可继续。第一轮引导一次，第二轮在同一活动任务中连续引导两次，逐条核对原生用户消息，最后一条指令决定最终 ACK。 |
| 长任务与中途重连 | 每轮分四段流式输出。在中段销毁并重建 Remote 连接，从列表重开原会话并核对活动 turn ID。重连后在任务仍运行时看到下一段，随后收到相同 turn 的末段和完成事件，首末段之间达到约定时长。再次重开，核对四个标记顺序、唯一性和下一轮回复。用另一个新会话再跑一遍。 |
| 审批与拒绝 | 控制场景用本地模型触发工具请求。从界面批准或拒绝，检查决定回执、终态，核对隔离工作目录里只有获准的文件被创建。 |
| 中断、失败与恢复 | 在可控慢回复时点停止，必须取得 interrupted。注入带已知原因的模型错误，必须显示失败原因、设备保持在线。随后再次发送必须成功。 |

会话型 Agent 默认执行两轮 120 秒长任务，验收账号需接入下文的确定性模型或等价模拟服务。基础对话使用「请只回复 QA-…」的合成输入。`--fixture-home` 可提供隔离测试账号的配置目录，`--runtime` 通过 Provider 自身的 inventory 选择 Harness。需要真实模型调用的插件应使用专用测试配置。通知型、零 Agent 实例插件使用对应的 Notice/Host 测试。

**以产品承诺约束可选能力。** 如果这次交付承诺了项目与最近列表，传入 `--require-method project.list --require-method project.create --require-method conversation.recent`。漏报这些能力就会失败。对流式 Provider 加 `--require-stream`，要求前两轮都有实际增量。未声明的项目与最近能力在报告里标为 `unsupported`。其他方法名的 `--require-method` 只检查声明；新能力需要补上对应的操作和断言。

## OpenCode 的完整控制场景

~~~sh
npm run providers:accept:opencode -- \
  --remote /path/to/codepet-remote --device emulator-5554
~~~

这个入口从当前源码编译真正的 OpenCode Provider，选用 PATH 中的 OpenCode CLI，本地确定性模型负责文本、工具审批、慢回复和额度错误。CI 使用 CLI 2.2.6。`--exercise-controls` 的输入约定和模型行为见 `scripts/provider_acceptance/opencode.py`。其他 Provider 可以接入相同的测试后端或实现等价 fixture。通用开发回归可用 `--package examples/providers/independent/packages/jsonl --require-stream --long-task-seconds 0` 运行独立 Echo。

### 稳定性时长与判定

OpenCode 的本地入口和默认 CI 都要求 `turn.steer`、最近会话、流式响应，并自动运行控制场景和两轮 120 秒长任务。对其他候选包，声明了 `turn.steer` 就自动执行两轮引导。承诺引导的插件还应传 `--require-method turn.steer`，防止在包里漏报能力。通用候选包默认也执行两轮 120 秒长任务，可用 `--long-task-seconds` 设置每轮时长，最短 60 秒。例如 `--long-task-seconds 1800` 会执行两个各 30 分钟的会话。本地总超时随时长增长，当前托管 CI 的整个 job 限时 90 分钟。仅承诺即时应答的参考插件（如 Echo）显式设置 0，报告会记录该配置。OpenCode 入口要求正时长。可复用工作流用 `long_task_seconds` 传相同配置，测量边界采用设备端单调时钟，容许 2 秒传输和采样误差。

自定义模型 fixture 需识别以下只在验收会话出现的输入。收到 `CodePet-QA-steer <标记>` 后立即输出 `OPEN-<标记>` 并保持任务运行，以便用户加入队列和点击引导。从原生请求中看到 `CodePet-QA-guide <新标记>` 后返回 `ACK-<新标记>`。长任务输入为 `CodePet-QA-long <秒数> <标记>`，模型即时输出 `START-<标记>`、半程输出 `MID-<标记>`、四分之三处输出 `RESUMED-<标记>`、到时输出 `END-<标记>`。每段分别刷新流。可用 `npm run providers:accept:opencode -- --package /path/to/provider.tar.gz` 配合相同的 Remote 和设备参数复验原包。具体可运行实现见 `scripts/provider_acceptance/opencode.py`。

`report.json` 的 `stability` 保留每轮会话 ID、活动 turn、终态和各里程碑的毫秒数。某一轮出错后其他轮仍运行。失败截图和 `device.json` 给出最后一步及断言；原轮变更、完成过早、输出丢失或重复、重开后无法继续都会阻止产包。

## 接入 CI 和交付

1. Provider 仓库先运行本项目的协议、单元和原生 Harness 测试，再为验收 Host 构建候选包。在 CodePet 仓库，相关 PR 和 main 变更自动触发 `Android Provider acceptance`，编译 Echo、OpenCode 并启动 Android 模拟器。也可以在工作流手动入口指定仓库中的其他候选包。
2. 独立 Provider 仓库可以在构建 job 将 Linux 候选包以文件名 `provider.tar.gz` 上传为 GitHub Actions artifact，然后调用同一工作流。下例中的 `REV` 替换为包含该工作流的同一个 CodePet 提交。

   ~~~yaml
   accept:
     needs: build-provider
     uses: CodeKillerCoser/codepet/.github/workflows/provider-acceptance.yml@REV
     with:
       harness_ref: REV
       candidate_artifact: linux-provider
       required_methods: conversation.recent
       require_stream: true
   ~~~

3. 发布 job 依赖 `accept` 成功，使用该次通过的插件归档。验收命令成功返回 0；失败、超时、缺少本轮设备结果或必验行为均返回非零。每轮的 `artifacts/provider-acceptance/<runId>/report.json` 记录实例、两端源码版本、设备、必验能力、摘要和结论。只有通过后才输出交付用 `provider.tar.gz`。归档输入保留原始字节和 SHA-256。CI 保存结果供下载；签名、商店分发和人工发布仍由既有发布流程负责。

## 失败时读什么

- `build.log` 定位 Remote 依赖和 APK 构建，`emulator.log` 定位 AVD 启动。`--offline` 只在本机 Flutter pub 缓存齐全时使用。
- `host.log` 覆盖插件导入、启动和 Gateway 请求。运行时找不到时，核对包内二进制、Host 架构、`--runtime` 和 fixture 配置。
- `device.json` 有逐项结论、能力列表和 Flutter 断言；`device.log` 只采集本次探针进程。首页、对话及失败截图帮助区分按钮不可用、业务错误和断链。配置或构建阶段失败时没有设备结果。
- 同一设备上的验收互斥。检测到已有 QA 包时保留它，可以换空闲 AVD。运行结束自动清理本轮 QA 安装、ADB reverse 和 Host。
- 模拟器覆盖 LAN/WSS、生产 Remote 界面和隔离 Host 核心。桌面安装版、真机网络、WebRTC、公网 TURN、上游账号以及原生存量项目/历史冷导入，需要各自的验证记录。已有双端安装版联调路径见[桌面与 Android 协议联合测试](desktop-android-protocol-joint-test.md)。

## 首轮实跑记录（2026-12-01）

本机使用 macOS arm64、Android API 36、Remote `2e8e43f` 和基于 Host `45df4061` 的工作区。Echo 归档复验 `4b13a15970174a63` 从只读 AVD 启动到退出全程自动，两轮均有流式输出，重连后可继续；输出归档与输入逐字节相同。

OpenCode 2.2.6 控制验收 `da9a311d6b114c4e` 和新启动只读 AVD 的复验 `028e84d4bde54bbc` 通过了发现、新建、最近列表、两轮对话、批准、拒绝和额度错误展示。流程拦下两项，保留了失败定位：

- 在慢响应期间点击停止，Host 记录 `turn.interrupt` 错误，手机收到 `failed` 和 `Step interrupted`，断言要求 `interrupted`。
- 额度错误后再次发送，客户端收到完成事件；重新读取历史的 10 秒内，未找到同一历史轮次中同时带恢复标记的用户消息和助手回复。现有证据尚未定位是原生历史、映射还是测试后端造成。

最后一轮报告的 `workspaceChecks` 还确认了批准和拒绝在 Host 工作目录产生的实际效果。两项失败分别见设备结果的 `caseErrors.interrupt` 与 `caseErrors.recover`。修复后复跑上面的 OpenCode 命令，并用新 runId 对照。该次退出码为 1，未产出交付包。GitHub 托管运行器、真实云端模型和实体手机不在以上实跑范围内。

项目分支另用声明 `project.list`、`project.create` 的 Host fixture 在模拟器运行。记录 `d5fd81c212234c18` 显示项目加载、从界面创建项目和在项目内新建会话均通过。该 fixture 返回固定历史，没有本次标记的问答，流水线在发送验收时拦下了包。Echo 和 OpenCode 均将项目能力标为 `unsupported`。

同轮本地运行了 `npm run protocol:check`（41 项）、`npm run providers:test`（7 项）、独立示例重新构建与测试（34 项）以及 `python3 -m unittest discover -s scripts/provider_acceptance -p 'test_*.py'`（9 项）。重新构建的 JSONL 示例目录与模拟器验收的输入目录一致。`actionlint .github/workflows/provider-acceptance.yml` 和 `npm run check:source-size` 均通过。

## 引导与长任务回归（2026-12-01）

Android API 36 首次运行 `ee60f1852a794ac5` 时，两次引导都收到了原轮次的正式用户消息和按新指令生成的回复。继续发送后，OpenCode 原生库有新问答，Remote 的五条首屏找不到它。用同一测试会话逐页读取原生接口，`order=asc` 返回最早五条，`order=desc` 从最新记录开始。Provider 现取最新页、保留原生 cursor，将页内消息恢复为时间正序。这也修复了先前额度错误后回读不到新问答的问题。

同一运行里，两次长任务都在约 60 秒重连、约 120 秒收到末段和完成事件，设备却没有显示最终回复。2.2.6 在 `session.text.started` 后可保存空正文占位，`session.text.ended` 才携带完整正文。Provider 现在略过运行中的空正文占位，用相同的原生消息 ID 和正文 ordinal 发布最终 item。验收分别检查重连后仍在运行时的可见增量和完成后的完整可见正文。

隔离原生接口对实际停止返回 HTTP 200 和 `{"interrupted":true}`。旧版以 HTTP 204 回应，2.2.6 上只按 204 读取会将成功误报为 RPC 错误。新版适配器读取布尔回执。原生跟踪还记录到点击停止时，`session.step.failed` 携带 `type=aborted`，可能先于 interrupt HTTP 回执到达。Provider 只把本次对同一个 turn 的在途中断与该事件关联，事件和 RPC 共用终态，普通执行错误与审批拒绝保留各自语义。协议请求实现和事件处理已分别拆入 `provider/requests.rs` 和 `provider/events.rs`。

本地回归命令包括：

~~~sh
cargo test --locked --manifest-path crates/Cargo.toml -p codepet-provider-opencode
cargo test --locked --manifest-path crates/Cargo.toml -p codepet-host --lib --test manager_gateway input_queue::
python3 scripts/test_opencode_observation.py --remote-turns --test-error
python3 -m unittest discover -s scripts/provider_acceptance -p 'test_*.py'
~~~

Host 的 14 项队列测试覆盖陈旧目标、独占引导、重复请求、调用方隔离、FIFO、重启和中断暂停。实际 OpenCode 2.2.6 验证了审批、拒绝、引导、失败、运行中停止的 RPC 回执与终态一致，以及正文在增量、最终 item 与历史中的身份，旧版 1.18.25 的原生发送与引导回归也通过。两版原生测试使用隔离目录和本地模型。

修复后的 macOS arm64 OpenCode 包在两台 Android API 36 模拟器上通过完整流水线。两次均采用 Remote `2e8e43f` 和真实 OpenCode CLI 2.2.6，通过本地模型控制时序。两份归档逐字节相同，SHA-256 为 `a476ff53420cdc4620b09cd1448aefdcfb4daa056b2a1c0cf2bbb844ebf69ceb`。

| 本地报告 runId | 时长配置 | 设备观测首末增量间隔 | 结果 |
| --- | --- | --- | --- |
| `369adaf81f0a4f99` | 120 秒 × 2 | 119.91 秒、119.92 秒 | 通过，自动启动只读 AVD、导入同一候选归档 |
| `72d159a99b7f4609` | 300 秒 × 2 | 299.92 秒、299.92 秒 | 通过，已启动的模拟器 |

每份报告均记录第一轮一条、第二轮两条同轮引导、各轮历史和续聊、成功的中断 RPC、批准和拒绝的工作目录结果。包位于相应 runId 的 `provider.tar.gz`。即时回复型 Echo 以时长 0 复验既有归档，`a6d9ee23ccd34a27` 通过。本轮另通过 11 项验收器单测、41 项协议检查、7 项打包测试、actionlint 及源码大小检查。拆分后的 `provider.rs` 有 1735 行，已审阅，仍在仓库 2000 行上限以内。以上为本机验证，托管 CI 尚未触发。
