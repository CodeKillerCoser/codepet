# Agent 协作指南

这是 Code Pet / Hanging Metal 的 AI Agent 协作入口。文件应保持简短。项目事实沉淀在 `knowledge/`；仓库级可复用技能放在 `.agents/skills/`，便于 Codex 从当前工作区加载。

## 修改前

- 先阅读相关源码和附近测试，再提出方案或修改代码。
- 按目录语义和文档标题检索 `knowledge/`，不要只依赖聊天记录。
- 执行 `git status --short`，保留与当前任务无关的用户改动。
- 识别受影响模块，以及可能被踩坏的旧行为。

## 修改中

- 让改动严格围绕用户请求的行为。
- 手写源码超过 1500 行需审查拆分，2000 行为上限；按职责拆分，不压缩排版规避。执行 `npm run check:source-size`，范围与现存长文件见 `knowledge/60-rules/source-file-size.md`。
- 优先沿用现有模块边界、API、主题 token 和测试风格。
- 涉及平台差异时，先定义统一业务接口，再按平台分别实现；业务调用方不得散落平台判断、系统命令或底层进程控制。
- 不要新增中心化知识映射文件；`knowledge/` 的目录树和文档标题就是索引。
- 前端 UI 修改需要在相关场景下验证布局、焦点、动作可见性和响应式尺寸。
- Tauri/Rust 修改需要确认模块路径，以及测试依赖的公开 re-export。

## 修改后

- 先运行最小但有意义的自动化检查；当改动跨模块或跨平台时，再扩大检查范围。
- 记录已运行的命令，以及无法运行的检查。
- 开发或升级会话型 Provider 后，对实际候选包执行[模拟器验收流水线](knowledge/40-runbooks/provider-emulator-acceptance.md)，按承诺能力配置必验项。交付时附本轮报告和通过验收的包。
- 如果 Bug 修复暴露出可复用约束，更新或新增 `knowledge/60-rules/` 下的规约。
- 如果修复过程形成可复用排查路径，更新或新增 `knowledge/40-runbooks/` 下的 runbook。
- 不要把重要结论只留在聊天记录里。

## 文档与技能

- 编写或审阅活文档时，使用 `.agents/skills/living-dev-doc-writer/`。
- 进行桌面端 UI 设计、视觉诊断或界面精修时，使用 `.agents/skills/desktop-ui-design/`。
- 技能主说明放在 `SKILL.md`；可复用 prompt 或参考材料放在该技能的 `references/` 目录。
- Bug 文档必须证据先行，再给结论。
- 每个受影响模块都要说明原因；每个风险都要有验证路径。
