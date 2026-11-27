# 待查问题与恢复点

本页区分会阻碍整仓静态结论的证据缺口，与已有明确预期、仍待实际运行的验证。恢复审读前先核对 [快照](snapshot.json) 的分析输入 SHA-256，按 [逐文件账本](coverage.json) 删除已完成的行段。每个问题的收尾条件如下。

| 编号与影响 | 已有证据及具体缺口 | 下一批与收尾条件 |
|---|---|---|
| Q1 · CLI、SDK、配置与扩展兼容 | 已定位 SDK 导出、33 个内置 RPC 命令、信任选择、会话树和若干工具。逐个 hook 的错误值、动态工具注册、CLI 子命令及会话迁移仍有未核查分支。 | 从 packages/coding-agent/src/core/{extensions,compaction,tools}、session-manager.ts 和 modes/rpc 入手，将 [公开入口](evidence/public-api-index.json)、RPC 消息及配置键逐项连到调用方、实现、失败路径和案例。 |
| Q2 · Provider 与模型数据 | 五个聊天 API 已比较工具、回放、用量及终态；其他 API、图片、OAuth、多账号和模型目录逐 provider 修正规则仍有待读段落。发布数据能校验身份，真实服务的答复会随部署变化。 | 从 packages/ai/src/{api,auth,providers} 与 catalog/providers 中剩余条目入手；对默认与 override、取消前后、流内错误和账单字段分开建例。真实账号能力单列为运行条件。 |
| Q3 · 状态持久化、进程与可选宿主 | 已核对 Durable 批提交、Chord 重载环、p3 worker/supervisor 收尾。Chord sync、远端 store、分叉恢复及 p2 大量插件仍缺逐路径证据。p3 的本地资料指向外部跟踪单，部分历史意图在本地无法判定。 | 优先 packages/chord/src/{sync,remote,store}、packages/durable/src/session、apps/p2/src/runtime、p2/p3 插件各自的 manifest、入口与测试。记录每种故障前后允许的持久状态；把无原文的历史意图留作未知。 |
| Q4 · 平台、依赖和发行 | 已重建本地归档差异，核验 6 件原生预编译件、4 份公开配置 schema 及 44 个模型 TS 生成物。Rust daemon、终端输入、插件载入、平台键盘与剪贴板、外部依赖内部行为仍有未审范围。 | 逐项核对 packages/env/daemon、packages/tui/src、各平台 build、Swift host、Nix 与安装脚本。按目标 OS 和终端列观察点。离线第三方输入以锁定版本、hash 与调用契约为准。[原生资产](evidence/native-audit.json) · [schema 生成链](evidence/schema-provenance.json) |
| Q5 · 文档、方向与其余文件 | 线上导航和对应标签文件已逐页对照，仍有待审页面及大量本地历史/设计材料。官网部署版本未知；同一网页的文字、其配套 schema 和标签实现可能有不同进度。 | 接续 [本地资料账本](documentation-reading.json) 与 [官网账本](official-docs.json) 的其余章节，再由文档回到实现/测试，并由实现反查文档缺省的例外。覆盖余下源码、fixture 和资产后重跑严格检查。 |

## 运行验证

案例都已写明输入、操作和预期。本次执行口径为 static。原版 Pi 的录制需相同归档及隔离宿主，双实现差分另需可运行的 Rust 对应入口；两者目前均为 0。优先可离线观察的事件顺序、JSONL/UTF-8 分帧、MCP 已轮换 token 的处理和 provider 流终态。终端、macOS WebView、原生设备与容器评估需要相应宿主。独立编译每件原生资产后是否与发布物逐字节相同也是独立验证。[差分案例](conformance.md) · [移植风险](rust-portability.md)

## 待处理集中在哪些单元

“已读部分”只计仍为 pending 且具有阅读范围的文件。没有范围的文件可以按其所属目录和相邻已证实契约分批接续。已闭合文件级覆盖的包，仍要在公共 API、跨包行为和差分维度分别验收。

| 所属报告 | 剩余文件 | 其中已读部分 | 首个待处理路径（按清单排序） |
|---|---:|---:|---|
| [p2](units/p2.md) | 1,121 | 2 | [`apps/p2/.gitignore`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2/.gitignore) |
| [chord](packages/chord.md) | 1,050 | 7 | [`packages/chord/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/CHANGELOG.md) |
| [coding-agent](packages/coding-agent.md) | 815 | 62 | [`packages/coding-agent/.gitignore`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/.gitignore) |
| [ai](packages/ai.md) | 427 | 34 | [`packages/ai/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/CHANGELOG.md) |
| [durable](packages/durable.md) | 297 | 6 | [`packages/durable/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/CHANGELOG.md) |
| [schema](packages/schema.md) | 256 | 3 | [`packages/schema/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/CHANGELOG.md) |
| [p3](units/p3.md) | 211 | 0 | [`apps/p3/bench/skeleton.ts`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/bench/skeleton.ts) |
| [build](units/build.md) | 117 | 0 | [`.github/APPROVED_CONTRIBUTORS`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/.github/APPROVED_CONTRIBUTORS) |
| [tui](packages/tui.md) | 113 | 12 | [`packages/tui/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/CHANGELOG.md) |
| [mcp](packages/mcp.md) | 52 | 4 | [`packages/mcp/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/CHANGELOG.md) |
| [env](packages/env.md) | 43 | 4 | [`packages/env/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/CHANGELOG.md) |
| [p2-mac](units/p2-mac.md) | 33 | 1 | [`apps/p2-mac/.gitignore`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2-mac/.gitignore) |
| [agent](packages/agent.md) | 3 | 3 | [`packages/agent/CHANGELOG.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/CHANGELOG.md) |
