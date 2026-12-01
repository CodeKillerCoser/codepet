# 手机创建 Worktree 会话超时：Git 目录访问阻塞

## 现象

2026-11-05，本机安装修复版 `970578b` 后，手机连接成功，但 Worktree 模式创建会话报 conversation.create timeout。本轮只排查，未修改权限、终止请求或替换应用。

## 复现路径与证据

用户从手机选择 `/Users/wangxin/Documents/codepet-remote` 项目，使用 Worktree 创建会话。未额外发起创建请求，直接检查仍存活的现场进程。

- Host 日志 `~/Library/Application Support/code-pet/logs/code-pet.log`：02:36:11.943 和 02:36:32.291 收到 433 字节消息，分别在 02:36:21.946 和 02:36:42.293 发出 340 字节响应；期间仍正常响应周期消息。日志不含方法与响应正文，不能单独用消息长度认定 RPC 内容。
- 实际 Codex Provider PID 95434 的采样栈明确包含 `conversation_create → prepare_conversation_workspace → Command::output → Child::wait_with_output`，证明请求已进入业务处理。
- 其子进程 PID 97022、97106、97300 均执行 `git -C /Users/wangxin/Documents/codepet-remote rev-parse --show-toplevel`，数分钟未退出；前两个启动时间与上述消息对应。采样 PID 97022 显示卡在 Git `setup_git_directory_gently → strbuf_getcwd → __getcwd → __open_nocancel`。
- 同时从当前 Agent 环境执行普通 Git 和 `/usr/bin/git` 的同一只读命令，分别约 7 ms、11 ms 成功。仓库存在且可解析，但不同应用的访问权限不能互相替代。
- 02:36:11.954 的 sandboxd 日志为 request approval；随后 TCC 将 Git PID 97022 的 responsible app 归于 `com.codepet.desktop`，完整磁盘访问预检返回 `authValue=0`，随后再次进入授权 IPC。此日志尚不能证明 Documents 权限最终拒绝，也不能证明一定存在可见弹窗。
- 扩大到创建请求之前的时间段后发现更直接证据：02:35:28.623，用户级 tccd 为 `com.codepet.desktop` 记录 `AUTHREQ_PROMPTING`，service 为 `kTCCServiceSystemPolicyDocumentsFolder`，msgID 为 `410.276`。实际触发进程是其子进程 zsh PID 96790；本轮检索未发现该请求的最终授权结果。说明系统确实已进入文稿文件夹授权提示流程，不能再描述为完全未发起授权。
- 原生设置「隐私与安全 → 文件与文件夹」没有 Code Pet 条目；Code Pet 窗口未显示授权弹窗。验收时 `~/.codepet/remote_workspace/codex/worktree` 尚不存在。
- 现场采样文件：`/tmp/codepet-provider-timeout-sample.txt`、`/tmp/codepet-git-timeout-sample.txt`。

## 定位结论与当前假设

确定的阻塞点是 Worktree 创建前的 Git 仓库根目录检查；尚未进入 `git worktree add` 或 Codex `thread/start`，因此当前故障不能归因于新 Codex 的会话协议。

系统目录访问授权链阻塞是高可信假设：进程阻塞位置、同时间 TCC 记录和不同应用环境的对照均支持；具体是授权等待、系统服务问题还是安装身份变化，尚未确认。不能仅凭未授予完整磁盘访问就断言必须开放完整磁盘权限。

应用配置检查：安装包 Info.plist 没有 `NSDocumentsFolderUsageDescription`，源码也未发现文件访问授权引导。该 key 用于说明访问用途，缺失并不证明系统不会弹窗（上述日志已证明确实触发）。当前包使用 ad-hoc 签名，designated requirement 为 cdhash；更新后的授权身份稳定性需要单独验证，不能直接认定此次替换清除了权限。Apple 将文件夹授权和完整磁盘访问分开管理，后者需要用户在系统设置明确授予，应用不能自行授权。参考：[Apple 文件访问控制](https://support.apple.com/en-ie/guide/security/secddd1d86a6/web)、[文稿目录用途说明](https://developer.apple.com/documentation/bundleresources/information-property-list/nsdocumentsfolderusagedescription)。

## 涉及模块与代码缺口

- Codex Provider `provider.rs::create_managed_worktree`：仓库检查和 Worktree 创建使用无期限的同步 `output()`，在 async 请求中直接执行。
- SDK `process.rs::Child::wait_with_output`：一直等待子进程结束；自身不提供该业务调用的截止时间。
- Host `providers/process.rs`：默认请求期限 10 秒，超时返回 `provider_request_timeout`。现场表明返回超时后 Git 子进程仍存活；用户重试会积累阻塞操作。

## 下一步修复与验证

1. 在本机确认 Code Pet 对目标项目目录的访问授权，优先最小目录访问；实际授权后重试并观察 Git 是否退出，才能完成系统权限原因的闭环验证。
2. 给 Provider 的 Git 操作增加有界等待、进程树清理和阶段错误，放入 blocking worker；避免只延长 Host 的总超时。通过可控挂起子进程测试检查截止时间、取消后无残留及其他请求仍能处理。
3. 增加 RPC 方法、请求 ID、阶段耗时和错误码诊断，避免记录会话正文；用真实手机请求验证错误能关联。
4. 回归已有 main/worktree/子目录/detached HEAD 用例；真实手机确认成功创建一次，检查超时后的旧请求不会迟到创建重复 Worktree。

## 已执行与未知项

执行了源码、日志、进程树、两次进程采样、Git 只读对照和系统权限页面检查。未运行编译测试（无功能代码修改），未授权目录访问，未重启应用或清理现场。尚未验证授权后的成功创建，也未确认引入历史。
