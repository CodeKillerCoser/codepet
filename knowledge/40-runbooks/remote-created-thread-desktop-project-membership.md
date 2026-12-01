# Remote 创建会话后桌面与 ChatGPT 项目归属不一致

## 现象

2026-11-08 用户报告：在 CodePet Remote 的项目中创建对话后，手机 ChatGPT 中出现单独的目录／项目，通知名称类似 `remote + ID`（用户后续纠正最初转写的 `note`）。尚未取得异常对话标题和通知原文，不能把下面的候选记录直接认定为用户所指的两条。

## 复现路径

Remote 选择项目并创建会话，再从 ChatGPT 手机端查看或继续该会话。当前只完成本机只读取证和 fixture 回归，尚未复现手机端分组与通知显示。

环境：本机 ChatGPT 26.1027.51404（23880）；候选会话记录中的 Codex CLI 版本为 `0.166.0-alpha.5.1`。日期采用 Asia/Shanghai。

用户要求保留现有旧数据兼容，不按不确定的 Codex 版本号废弃；后续明确授权继续只读探测。

## 证据

只读查询 `~/.codex/state_5.sqlite` 的 `threads`、`projects`，并与 `.codex-global-state.json` 对照：

| 候选记录 | 创建时间 | 原生项目 | 执行目录 |
| --- | --- | --- | --- |
| 第一条 | 11-05 02:47 | codepet-remote | Remote worktree |
| 第二条 | 11-07 19:42 | codepet | 项目主目录 |
| 第三条 | 11-07 19:47 | codepet | Remote worktree |

三条记录的 `threads.project_id` 均指向存在的原生项目；相应的 legacy→native project ID 映射也存在。但三条记录均没有 `thread-project-assignments` 项。对照样本中，桌面端新建会话有 legacy assignment，而原生 `project_id` 为空。

当前 local host 的迁移状态为 `projectsMigrated=true`、`threadAssignmentsMigrated=false`，并有待迁移 thread ID。只读检查本机 `app.asar` 可见：`setThreadAssignmentsEnabled` 受 `localProjectTaskMembership` 控制；`observeThreads` 在关联同步未启用时退出，并在迁移检查点未完成时跳过采用原生关联。未读取运行时 flag，不能仅凭默认值判定本次运行是否启用。

### 原生接口隔离探测

用 SQLite backup API 从只读源创建 `/tmp/codepet-project-diagnosis/native-snapshot/state_5.sqlite`，以该目录作为独立 `CODEX_HOME` 启动安装包内 `codex-cli/bin/codex app-server --listen stdio://`。未复制认证信息，未执行创建、恢复会话、模型请求或归属更新。初始化启用 experimental API，执行 `project/list`、三次 `thread/read(includeTurns=false)` 和 `experimentalFeature/list` 后终止探针进程。

- initialize 报告 `0.166.0-alpha.5.1`，数据目录为隔离快照。
- `project/list` 返回 4 个原生项目，其中包括 codepet 和 codepet-remote，没有 `remote-…` 项目。
- 三次 `thread/read` 均返回与上表完全相同的 `projectId` 和 cwd。这将证据从数据库内容推进到真实安装版本的接口返回；仍不代表运行中桌面进程或手机缓存已经采用该归属。
- Feature API 未返回桌面端 `localProjectTaskMembership`；不能用 CLI Feature 列表判断这个桌面开关。

### 桌面端采用归属及名称的代码路径

以下符号来自上述安装包的 `app.asar`，仅适用于该构建，不能当作稳定 API：

- `webview/assets/app-runtime-aa2c0a69096f.js` 的 `eJ` 将 gate `1498636858` 的结果赋给 `localProjectTaskMembership`，再发送 `electron-desktop-features-changed`。因此存在独立功能投放开关，不能仅按 CLI 版本决定迁移是否启用。
- `.vite/build/early-bootstrap-439-a0f25ba32c465de1.js` 的 `ehq` 用该字段调用 `setThreadAssignmentsEnabled`；`ehM.observe/refresh/adopt` 在启用时读取原生归属、转换为旧项目 ID 并更新桌面自己的关联。Codex 已包含这条桥接逻辑，不能把当前未采用直接归因为 CodePet 没有回写旧数据。
- `webview/assets/app-initial-61c1d0e6137e.js` 的 `YAi/Lki/uAi` 分组输入使用 `threadProjectAssignments`；`uAi` 首先匹配旧关联，缺失时尝试路径及特定 worktree 兼容。该路径没有直接用原生 `Thread.projectId` 匹配项目。
- 同文件 `SOi` 的显示规则为：有 `projectLabel` 则显示它；显式 projectless 返回空标签；其余 local 会话回退到 `Pi(summary.cwd)`。`Pi` 对应 shared bundle 的 `Kin`，取规范化路径最后一段。这能解释 `remote-…` 作为显示名称，无须真的创建新 Project。
- shared bundle 的 `dmt` 识别配置的 worktrees 根、Codex home/worktrees 及内置路径模式；`.codepet/remote_workspace/codex/worktree/…` 不属于默认 Codex home/worktrees。不能假设 Desktop 会自动把所有第三方 worktree 归并回项目。

再次读取迁移状态仍为 `threadAssignmentsMigrated=false`，有 23 条 pending ID，未出现 `threadAssignmentsReadMigrated=true`。本机 Local Storage 快照未提供该 gate 的缓存结果，日志也未找到可确认当前开关值的记录；“开关未启用”仍是假设，未排除初始化未完成或其他同步阻断。

源码链路：Remote 的 `device_session.dart::createConversation` 同时发送所选 `project.resource` 与根目录；Codex Provider 的 `conversation_create` 校验 route，将 native ID 传给 `thread/start.projectId`，worktree 准备仅改变 cwd。`parse_codex_desktop_project_assignments` 只读补齐 Desktop→Provider 归属，不向 Desktop 回写。

历史提交 `be531f6`（`fix(codex): recover desktop project assignments`）已实现旧关联读取兼容。[项目身份规约](../60-rules/remote-project-identity.md) 记录了 2026-09-04 同样的迁移标记组合，以及原生筛选遗漏 Desktop 项目下 worktree 会话的现象。当时解决的是“旧关联→Provider 读取结果”，没有实现“Remote 新建原生归属→Desktop 旧关联”的反向写入。本次不能认定为旧兼容代码失效。

`create_managed_worktree` 确实以 `remote-<毫秒时间戳>-<进程ID>-<序号>` 生成目录名。用户纠正的前缀与该实现一致；上述桌面代码已证实存在 cwd basename 的标签回退，但尚未确认现场手机通知经过的渲染路径。

另有三条对应的 Provider 自动标题失败日志，错误为 session metadata rollout 为空。它们证明当时标题生成失败，但不能解释项目通知名称，也不能推断为项目 ID 丢失。

## 初步影响范围

- Remote 会话创建：确认用户选择的项目是否进入请求；目前候选记录已持久化原生归属。
- Codex Provider：原生项目创建与旧关联只读兼容；没有反向写入 Desktop 关联的职责。
- ChatGPT Desktop／手机同步：可能仍依赖旧关联或尚未完成的迁移，需要用同一 thread ID 核对。
- 通知：CodePet 的 `src-tauri/src/app/notifications.rs` 提供 cwd／任务等模板字段，没有项目名称字段；必须先确定通知来自 CodePet 还是 ChatGPT。

## 当前假设

原生归属与桌面旧关联不一致是已确认的数据状态；桌面采用新归属受独立开关控制，缺少分组时存在 cwd basename 显示回退。这些证据支持迁移／显示链路假设，但尚未证明手机分组和通知的最终根因。独立 worktree 目录是现有模式的正常输出，不等于独立项目；当前快照的 Project 列表没有重复 remote 项目。

## 已排除方向

对上表三条候选记录，不能归因为 Provider 完全漏传或未持久化项目 ID。现有 fixture 的项目创建后独立 `conversation_get` 也保留相同 native project ID。这不排除其他设备、实例或尚未确认的目标会话存在不同问题。

## 下一步排查

1. 用异常对话标题确认 thread ID、创建时间、实际项目及通知来源；当前 11-07 两条候选属于 codepet，与用户描述的 codepet-remote 不同。
2. 对同一 ID 核对 Desktop 关联、原生 project ID、ChatGPT backing 以及手机分组，确认差异首次出现在哪一层。
3. 若修复 Desktop 兼容，先确认受支持的关联更新入口及同步生命周期，再验证原生 ID、旧关联和手机端一致。不要直接改私有 JSON、交换 legacy/native ID 或按 cwd 推断项目。
4. 回归 main、worktree、standalone、跨 instance route 拒绝；防止为修复显示而改变执行目录或串项目。现有约束见 [Remote 项目身份规约](../60-rules/remote-project-identity.md)。

继续保留“非空原生 ID 优先、原生缺失时只读旧关联补齐”的 Provider 策略。不要通过强制打开桌面实验开关尝试修复：本次只验证到代码机制，未确认当前运行时取值及启用后的迁移影响。

## 已执行检查与未知项

以下命令通过，共 6 个测试：

```sh
cargo test --manifest-path crates/Cargo.toml -p codepet-provider-codex project_owned_conversation_uses_native_project_id_without_inferring_cwd -- --exact
cargo test --manifest-path crates/Cargo.toml -p codepet-provider-codex --lib project_assignment_compat_tests
cargo test --manifest-path crates/Cargo.toml -p codepet-provider-codex --lib workspace_mode_tests
```

未知：用户所指的确切两条会话及所属设备、完整通知原文、手机分组依据、运行时 membership flag。`cua.getApp("com.openai.codex")` 被工具安全限制拒绝，未读取桌面 UI，也未进行手机端端到端验证；没有用其他 UI 手段绕过限制。原生探针仅作用于隔离快照。未修改用户项目、会话或 ChatGPT 私有状态；本次仅更新排查文档，未实施行为修复。
