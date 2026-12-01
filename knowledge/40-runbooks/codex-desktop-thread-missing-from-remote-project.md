# 桌面 Codex 对话未出现在 Remote 项目下

## 现象与证据

2026-11-27，用户报告 Code Pet Remote 的「最近」能看到 agy Provider 实现对话，进入 `codepet` 项目却找不到。通过任务关联确认桌面标题为「agy 是否支持 server 模式」。桌面工具将该对话归入 `codepet`，但 Codex 0.171.0-alpha.13.2 的 `thread/read`、只读 SQLite 查询和桌面旧归属记录都未返回可用的项目 ID。桌面工具将对话移动到同一项目后返回成功，复查原生项目 ID 和旧归属仍为空。

## 原因与涉及模块

- Codex 桌面侧栏可按工作目录和 Codex worktree 展示项目分组。该分组可以在对话没有持久化项目 ID 时出现。
- Codex Provider 采用原生 `Thread.projectId` 或可映射的桌面旧归属。两者都缺失时，Remote 的项目筛选无法包含该对话。「最近」仍可包含跨项目对话。

## 恢复与验证

1. 以同一 thread ID 对照桌面归组、`thread/read` 和旧归属映射。桌面和 App Server 的项目 ID 可能不同，通过 `project/read` 确认原生项目。
2. 目标项目明确时，通过安装版 App Server 的 `thread/metadata/update` 写入原生 `projectId`。仅传入 thread ID 和项目 ID，保留执行目录。按[项目身份规约](../60-rules/remote-project-identity.md)处理批量或目标不明确的情况。
3. 在独立 App Server 会话中用 `thread/read` 回读，并用带原生项目 ID 的 `thread/list` 确认同一条对话出现在项目列表。Remote 重连后进入对应 Provider 的项目核对可见性。

本次独立查询在项目列表首页返回目标对话，已在已配对的 Android 模拟器中确认 `Codex → codepet` 显示该标题。实体手机未复验。

## 回归防线与未知项

以桌面新建的普通目录和 worktree 对话分别验证持久化归属，再验证 Remote 项目列表。有项目卡片但缺少特定对话时，优先检查该对话的归属。模拟器另出现「最近」的快照游标过期，项目列表仍成功加载。新建路径为何未持久化归属及首次出现的版本尚未确认。
