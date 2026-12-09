# 主窗口原生按钮与工具栏对齐

## 规则

macOS 网页工具栏必须使用 AppKit 实际按钮边界作为锚点。导航收起、展开只能改变内容布局，不能移动相对于窗口定位的工具栏按钮。

## 适用场景

主窗口 Overlay 标题栏、侧栏折叠及窗口尺寸变化。Windows 继续使用独立的窗口控制按钮。

## 反例与证据

2026-09-08 用户反馈 macOS 收起按钮没有与红绿灯中心对齐，间距还会变化。旧实现用 70px 占位和 40px 工具栏居中估算位置；`.sidebar-collapsed` 又给整个网格增加 8px 左内边距，因此工具栏会相对原生按钮右移。具体引入提交未复核。

## 推荐做法

- `src-tauri/src/platform/main_window.rs` 在 AppKit 主线程读取原生绿灯边界，转换到 content view 坐标，处理坐标轴方向并返回逻辑点。网页按钮左边缘位于绿灯右边缘外 12px，中心高度与绿灯一致；启动和重新创建窗口共用此查询，无需复制平台位置配置。
- `frontend/lib/windowChrome.ts` 封装平台调用，在初始化及 resize 后读取锚点；`WindowToolbar.svelte` 接收锚点，避免业务页面判断平台。
- `frontend/main-window.css` 为 macOS 单独定位按钮，抵消收起状态的 8px 外层位移，保持 32×28px 命中区域，焦点轮廓向内避免贴近窗口顶部时裁切。
- 增加前进/后退时，以 `.window-navigation-controls` 按钮组整体定位到同一锚点，组内用 flex 排列，不能让每个按钮都 absolute 到同一点。侧栏 padding 动画与工具栏补偿 margin 必须使用相同时间和曲线，减少动态效果时同时关闭，避免过渡期间出现 8px 偏移。对应浏览器回归逐帧检查锚点和按钮互不覆盖。

## 来源

用户 macOS 实际反馈、上述源码，以及原生 `NSView.convertRect:toView:` 坐标转换接口。设计背景见 [全局 UI 视觉基础提案](../20-product/ui-foundations-proposal.md)。旧提案中的 70px 占位验证属于历史实现，已由本次原生几何查询替代。

## 验证方式

- `npx vitest run frontend/lib/windowChrome.test.ts frontend/styles.test.ts frontend/connections.test.ts`：43 项通过，包括 macOS 初始化／resize 几何同步、失败处理和 Windows 不发起几何调用。
- `npm run build` 通过；`cargo check --manifest-path src-tauri/Cargo.toml --offline -j 2` 在 Windows 通过（既有未使用代码警告）。没有运行耗时的完整 Windows 打包。
- 浏览器 macOS 分支在 820×600 与 980×700 下收起、键盘展开均保持相同按钮坐标，内容无横向溢出。浏览器只验证网页几何，不连接原生设置，不能代表 AppKit 验收。
- 2026-09-08 的验证限于浏览器。后续 macOS 缩放复验见下节；关闭后重开和系统全屏切换需分别验证。

## 设置入口位置（2026-09-12）

设置按钮属于 `WindowToolbar.svelte` 的全局工具栏，放在可拖动留白之后、Windows 窗口控制按钮之前；不放入内容页 `.topbar`。`App.svelte` 传递当前设置页状态与导航回调，QA 页面使用同一组件。按钮复用工具栏尺寸、焦点样式和主题 token，保持独立点击区域，不添加 `data-tauri-drag-region`。

本次 `npx vitest run frontend/lib/windowChrome.test.ts frontend/styles.test.ts frontend/lib/navigation.test.ts` 的 37 项测试及 `npm run build:webcontent` 通过。浏览器自动验证启动/页面加载停滞，已停止，不能宣称实测布局或原生拖动通过；需在实际窗口检查按钮与最小化按钮同排、点击进入设置、Tab 聚焦及窄窗口无重叠。

## macOS 主窗口连续缩放回归（2026-12-02）

安装版 `0.3.12-beta+0634da8` 一分钟内连续四次在主线程以 SIGABRT 退出。macOS 日志在退出前记录 `NSView.m:1610` 断言。在独立数据目录运行安装版副本，切换主窗口最大化并调用 `main_window_toolbar_anchor`。用 Objective-C 异常栈确认调用自该命令释放 content view 的位置，直接进入 `-[NSView dealloc]`。保持窗口宽度为 980、只重复读取锚点也能复现。启动时还可见桌宠面板的 first-responder 警告，本次复现的抛出点在主窗口工具栏查询。

工具栏测量在主线程同步完成。AppKit 的窗口、按钮和内容视图在同一次原生调用中使用，跨语言返回两个逻辑点数值。`main_window_anchor.m` 同步借用窗口拥有的视图，读取过程不持有或释放这些视图。红绿灯暂不可用时返回空锚点，前端保留上次有效位置。

原生回归从仓库根目录执行：

~~~sh
clang -fno-objc-arc -O2 -c src-tauri/src/platform/main_window_anchor.m -o /tmp/codepet-toolbar.o
clang -fobjc-arc -O2 -framework AppKit src-tauri/tests/macos_main_window_anchor.m \
  /tmp/codepet-toolbar.o -o /tmp/codepet-main-window-anchor-test
/tmp/codepet-main-window-anchor-test
~~~

此探针在真实 AppKit 窗口中改变内容尺寸 1000 次，每次独立检查绿灯右侧 12 个逻辑点的间距和垂直中心。另以 release 构建启动独立桌面 App，通过实际 Tauri IPC 连续读取锚点 300 次，每十次切换最大化或还原，观察到 viewport 宽度在 980 和 1920 之间交替，两种尺寸下均返回 `left=81, centerY=16`。窗口工具栏的 7 项前端回归通过。

同机用旧 Rust 查询源码重新编译的对照包也完成了 100 次读取，说明安装版与本机构建有差异。安装版二进制记录的 SDK 为 26.5，本地 release 构建使用 SDK 27，尚未单独证实是哪个工具链差异触发旧路径。修复将该查询做成只读借用，已另用 SDK 26.5 编译原生测量对象，确认未引用 retain 或 release，并通过上述 1000 次检查。
