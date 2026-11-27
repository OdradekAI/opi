# P3 终止时序与 Windows 原生资产复核

复核对象为 Pi `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。此处由未撰写 P3 子报告的审读者独立检查调用方、接收方和实际执行分支。均为静态证据。

| 主张 | 核对结果与边界 |
|---|---|
| worker 主动 idle 关闭 | `apps/p3/plugins/runner/worker.ts:13–25` 在活动引用、作业、lingering 之和与 WorkerBusy 同时为零时开始计时，到期再次检查并调用 close("idle")。`apps/p3/src/worker.ts:45–69` 先设置 stopping 和 3 秒 unref 强退计时器，再等待 store.settled()、发送 closed 并等本地 IPC send 回调、等待 host.close、等待 store.close，finally 退出 0。IPC 已断开则跳过发送，send 回调不检查错误。这里不能推断父端已处理消息；父端收到时只把进程状态改成 stopping（`apps/p3/plugins/runner/worker-process.ts:133`）。超时或前序操作抛错均可能截断正常清理。文件顶部第 5 行说 close 后报告 closed，与实现顺序相反。|
| supervisor 启动失败与崩溃 | `apps/p3/src/bin.ts:129–136` 中正常服务器向父端发送字符串 listening。`apps/p3/src/supervisor.ts:77–93` 用一次性的 message 回调标记 listened，不验证消息体。退出码非零但从未收到消息，不重启；已收到任意消息且异常终止才会重启，还需排除 stopping。正常退出 0 同样终止。发生 error 或无数字退出码时按 1 计算。首次等 1 秒，连续崩溃倍增到 30 秒，前一运行达 60 秒会复位。见同文件 20–25、52–74。|

## 原生资产

`packages/tui/native/win32/prebuilds/win32-x64/win32-platform.node` 为 8,704 字节的 PE/COFF x86-64 文件，MZ、PE 签名及机器类型 0x8664 均由本地字节读取。其 SHA-256 为 `51bee02bcb73b165ab92af75ae15b88aba3f5d99f072e63ef60af92ffdc4d565`，以原字节计算的 Git blob 为 `2d0b749b53a17d6049f3e1629c73a847d3851d04`，与固定提交递归 Git tree 的条目、长度完全一致。Git tree 中模式为 100755。证据可由该对象重取。[固定 Git blob](https://api.github.com/repos/earendil-works/pi/git/blobs/2d0b749b53a17d6049f3e1629c73a847d3851d04)

`packages/tui/native/win32/build.mjs:8,121–128,130–167,170–201` 指定 C 源码，允许 MSVC 或 MinGW，复制到相应架构目录。`packages/tui/package.json:20` 将该目录列入发行。`packages/tui/src/native-platform.ts:28–57` 约束架构和候选位置，并检查 getText/getImage 两个函数后才缓存；Windows 包声明 MIT。身份核对仅覆盖这个已签入文件的字节与用途；重新构建是否逐字节一致、系统动态加载结果和真实剪贴板行为均未执行验证。
