# Antigravity Provider for Code Pet (Go)

独立 Go 插件，基于已安装 Code Pet App 附带的 Provider SDK v2（业务协议 4/4）与 `agy acp`。一个 Provider 进程只启动一个共享 agy ACP 进程，多个原生 session 并发复用 stdio；不启用 `--process-per-session`。

## 构建与安装

需要 Go 1.26+ 构建，运行时只需本机 Antigravity CLI（权限验收使用 1.5.20）。首次使用先运行 `agy` 登录；插件复用其登录及本机默认配置。agy 安装入口：https://antigravity.google/docs/cli/acp

```sh
go test -race ./...
./scripts/build.sh
```

构建产物在 `dist/agy-provider-darwin-arm64/`。在 Code Pet 的智能体/本机运行时中点击“添加自定义 Provider”，选择该目录的 `codepet-provider.json`。导入器复制整个包；不要选择二进制、SDK Schema 或压缩文件。二进制包含运行所需的协议校验器与 Schema，无 Go、Node、Rust 或 SDK 目录的运行时依赖。`agy` 是用户本机的外部运行时，不打入插件。

默认从 PATH、`~/.local/bin/agy`、Homebrew 常用目录寻找 agy。需要指定路径时，在导入前修改 manifest 实例的 `settings.agyExecutable`。一个插件内所有实例共用同一 agy executable。

## 行为

- 支持原生项目列表/读取/创建、原生最近对话索引、会话创建、列表、按 turn 分页的历史、交互获取/释放、文本发送、流式消息/思考、工具条目、审批和中断。
- 模型来自 ACP 实际目录。访问模式由 Provider 定义，控制当前会话的工具审批。模型 slug 自带思考等级；不额外虚构独立 reasoningEffort 目录。只按原生实际支持的选项发送。
- 每个会话串行控制，多个会话可同时执行。取消一个 session 发送 `session/cancel`，不终止共享进程。收到原生取消确认后才发布中断终态。
- 每条审批使用原生一次性 allow/reject 选项，绝不把 Code Pet 的一次 approve 映射成 allow_always。
- `clientRequestId`、有效选择、用户条目和终态持久化到 Host 分配的数据目录下 `agy-state.json`，权限 0600，原子替换。重复请求不重复执行，改输入则报冲突。原生 session 恢复使用 `session/resume`，不重放历史。
- Provider 退出、stdin EOF、管道错误和显式停止会回收其拥有的进程树。共享 agy 崩溃会使该进程上的全部活动 turn 失败，不自动重发已受理输入。
- 默认“按原生规则审批”会把 AGY 发起的审批交给客户端。“自动批准工具请求”只选择当前会话当前轮的原生 allow_once；没有单次允许选项时取消请求。AGY 继续管理执行模式、文件访问和沙箱。客户端不额外提供文件/终端执行能力，工具由 agy 管理。

项目和最近对话从本机 agy 原生配置及只读摘要数据库读取，覆盖 CLI 和 App 的顶层原生会话；历史通过 ACP session/load 回放，执行仍通过共享 ACP。支持增量/IDs 查询、活跃及按阅读者区分的未读枚举、标记已读和事件。未声明项目修改/删除、用量或 Notice 观测。会话标题为本插件展示标题。当前交付目标是 macOS arm64；其他目标编译检查与实机验证分别记录。

## 真实验证

```sh
python3 scripts/validate_live.py dist/agy-provider-darwin-arm64/bin/codepet-provider-agy --evidence evidence/live
```

该脚本明确调用真实已登录 agy，使用临时工作区读取生成的 proof.txt，创建两个 session 并发执行，再继续第一会话，检查原生进程数、工具、输出隔离与流式 ID。会消耗当前账户模型额度。fixture 测试不冒充真实云端结果。

## 开发依据

`contract/` 原样复制自 `/Applications/Code Pet.app/Contents/Resources/provider-sdk/v2/`。来源指纹在 `contract/sdk-manifest.json`。程序直接消费 methods/events 注册表并编译其 JSON Schema，校验 Host 输入及所有输出。升级 SDK 时完整替换版本目录，再执行协议、生命周期与真实 Harness 回归。

上游协议：https://agentclientprotocol.com/protocol/v1/overview

完整证据与已知限制见 [VALIDATION.md](VALIDATION.md)。真实取消验证：

```sh
python3 scripts/validate_cancel.py dist/agy-provider-darwin-arm64/bin/codepet-provider-agy --evidence evidence/cancel
```

0.2.0 已采用短时 CLI 创建原生项目/空会话、共享 ACP resume 执行的路径。初始化时会短暂多一个 CLI 进程；不为项目建立常驻进程。项目创建目前支持一个本地根目录；省略根目录时使用默认工作区下以项目名命名的目录。原生 CLI 生成项目身份后，适配器仅为新建项目写入所选名称并保留其他原生配置字段，原生数据库始终只读。

完整性要求见 [PROVIDER-ACCEPTANCE.md](PROVIDER-ACCEPTANCE.md)。真实四项流程验收：

```sh
python3 scripts/validate_completeness.py dist/agy-provider-darwin-arm64/bin/codepet-provider-agy --evidence evidence/completeness-final
```

0.2.1 修正已有 Git 项目根目录映射、项目文件时间和旧创建幂等缓存投影。

0.2.2 仅将有真实本地根目录的原生项目作为可选项目暴露。原生无根虚拟项目不符合当前 local-folder 执行能力，直接读取/创建会话返回 unsupported，原生配置和历史仍保留；不会编造一个工作目录。项目 list/get/create 的排序位置保持一致。
