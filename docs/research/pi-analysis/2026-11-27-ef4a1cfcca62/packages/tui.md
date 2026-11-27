# 终端渲染、输入焦点与平台辅助模块

快照 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。Pi TUI 接收组件按列宽生成的多行文本，在真实或虚拟 terminal 上管理焦点、输入、渲染及终端模式。包有纯 TypeScript 组件与三套可选 N-API 辅助模块。

## 屏幕归属与焦点

`TuiBase.start` 挂上进程 exit 恢复处理、取得 terminal、设置输入及 resize 回调、隐藏光标、查询单元格尺寸并请求首帧。普通渲染请求合并到 nextTick，随后用定时器限制帧率。强制渲染重置状态并抢占已排队帧。主屏模式会在宽度改变时全量重画；高度改变也会触发全量重画，Termux 是例外。普通变更按首末不同文本行收窄，对 Kitty 图片扩大受影响区间。所有文本相同时仍更新硬件光标位置。见 `packages/tui/src/tui.ts:1051–1069,1152–1208`、`tui-main-screen.ts:335–401`。

`showOverlay` 保存此前焦点。可见且捕获输入的 overlay 自动获焦；nonCapturing overlay 默认保持原焦点，显式 focus 可以接管。隐藏当前焦点 overlay 时寻找栈顶可见项或此前焦点；隐藏非焦点项不抢焦。见 `packages/tui/src/tui.ts:849–911`、`packages/tui/test/overlay-non-capturing.test.ts:55–73`。stop 撤销渲染定时器与监听，显示光标、关 bracketed paste、按协商状态关闭键盘协议、销毁输入缓冲、暂停 stdin，恢复进入前的 raw 状态。直接进程退出另有同步写终端 reset 序列的路径。见 `tui.ts:1126–1141`、`terminal.ts:481–548`。

## 1.6.1 的对话状态

扩展 select 和 input 的交互默认 kind 是 question，confirm 的默认是 permission，调用方可传 blockedKind。编码器 `formatProgramStatus` 写 OSC 7501，只在 blocked 状态附 kind。app 限 1–32 个允许的 ASCII 字符；消息清理控制字符及首尾空白后，以 Unicode 码点为边界截至最多 2048 个 UTF-8 字节，再 base64 编码。终端支持状态与应用最后设置的状态分别保存；程序暂停会 clear，恢复可重报。见 `packages/coding-agent/src/modes/interactive/interactive-mode.ts:2954,2968,3014`、`packages/tui/src/program-status.ts:21–54`、`terminal.ts:481–490,606–614`。测试 `packages/tui/test/program-status.test.ts:12–49` 覆盖非法 app、空消息、过长 é、两种回复终止符。

## 原生与发布边界

JS 探测器仅加载 x64/arm64，按安装包、模块相邻目录及可执行文件相邻目录尝试预编译件并缓存加载结果。Linux 的剪贴板读要求 DISPLAY，独立选择 X11 helper；加载模块不代表当前显示服务器可用。API 区分 undefined（不可用）、null（没有此类型）、Promise 拒绝（传输失败）。Windows 暴露输入 VT、修饰键及图文剪贴板，Darwin 还能读文件路径，Linux 原生入口只读文本/图片。见 `packages/tui/src/native-platform.ts:7–65`、`native-module-path.ts:14–31`、`packages/tui/native/win32/src/win32-platform.c:234–241`、`native/darwin/src/darwin-platform.m:103–132`、`native/linux/src/linux-platform-x11.c:254–274`。

Linux 的独立线程持有一个全局取数槽；libuv 工作者的单调时钟等待上限三秒。超时返回后，原生读取若仍在运行，其他请求先得到不可用；迟到结果被释放，线程随后重新开放槽位。见 `packages/tui/native/linux/src/clipboard-worker.h:27–70`。Rust 驱动需区分等待超时、线程释放与下一次读取能否获准。三平台预编译件存在，未验证二进制与当前源代码可重现一致。替代屏布局、编辑器 grapheme/显示宽度、各种输入转义与原生平台实机行为仍需逐项核对。

## 流式宽度反例

在流式输出里，“🇨🇳”可能先到单个区域指示符。Pi 对单个 🇨 和完整国旗都计两列。普通文本的制表符计三列，识别到的 ANSI 序列不占列。整行快路径与按 grapheme 分段的路径共享这组可观察约束。宽度取决于原版 Unicode 分段规则和字符特例。例中六个空格、连字符、空格、🇨 合计十列，列宽九时原测试期望两行，分别为七列和两列。见 `packages/tui/src/utils.ts:244–320,325–374`、`packages/tui/test/regression-regional-indicator-width.test.ts:5–51`。


## 原生预编译件的身份

三个操作系统各有 x64、arm64 两件，六件均完成文件格式、架构、消费者、构建来源与 tag blob 的检验。核对结果和运行验证的边界见 [原生资产账本](../evidence/native-audit.json)。
