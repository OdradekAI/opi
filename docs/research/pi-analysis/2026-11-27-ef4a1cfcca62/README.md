# Pi 1.6.1 源码与 Rust 等价性分析

**状态：部分静态分析（partial）。** 已对本地源码归档和上游标签逐文件核对身份，建立默认 CLI、实验宿主和关键失败路径的契约。259 个文件已全文审读，138 个有分段审读，4,538 个尚未完成处理。已定义 97 个差分案例，原版录制和 Rust 对照均为 0。

## 先读哪一份

| 需要回答的问题 | 报告 |
|---|---|
| 用户输入走到哪一个运行时，谁保存状态？ | [架构与主调用链](architecture.md) · [源码与单元索引](source-index.md) |
| 某个行为对应什么源码、输入和结果？ | [行为契约](behavior-contracts.md) · [差分案例](conformance.md) · [机器可读契约](contracts.json) · [案例数据](conformance.json) |
| Rust 需要重现哪些时序、边界和扩展行为？ | [移植风险矩阵](rust-portability.md) · [信任与权限](security.md) · [五种聊天 API 的对照](units/ai-adapters.md) |
| 哪些网页与这个版本相符，哪些结论仍待核对？ | [官网逐项对照](official-docs-audit.md) · [本地设计及 RFC](documentation-audit.md) · [待查问题和下一批文件](open-questions.md) |
| 如何定位 SDK 导出、构建依赖和发布单元？ | [公开 API 符号索引](evidence/public-api-index.json) · [依赖与锁文件](dependencies.md) · [构建和发布](units/build.md) |

## 对 Rust 复刻有影响的实现事实

1. CLI、裸 SDK 和实验宿主各自装配运行时。默认 CLI 通过 AgentSession 启动 Agent，注入四个内置扩展工厂。裸 SDK 默认不注入这些工厂。p2 的会话 worker 另建 DurableHarness。两份实现在 beforeToolCall 后的参数校验也有差别。[coding-agent](packages/coding-agent.md) · [Agent](packages/agent.md) · [Durable](packages/durable.md)
2. 两个通过准备阶段的工具并行执行时，后发工具可以先完成并发出结束事件，写回模型历史的结果仍遵循模型给出的顺序。准备阶段立即失败还可能在后一个工具开始前发出结束事件。Rust 验收要同时采集事件和历史。[并行执行契约](behavior-contracts.md#agenttoolsorder) · [独立复核](evidence/review-coding.md)
3. provider 的线协议会影响最终账单和重放。Chat Completions 自算 totalTokens，Responses、Google 使用 provider 给出的总数。Anthropic 只有在请求建立时遇到符合条件的 HTTP 400 才对 prefer 工具降级，已建立的流报错有独立的结束路径。[五种聊天 API](units/ai-adapters.md)
4. 资源关闭要逐阶段观察。Codemode 可以先交付取消结果，成功创建的 Node worker 要到 exit 才归还配额。p3 worker 主动 idle 时先等 store，再发 closed 并等待本地发送回调，接着才关闭 host 和 store。父进程可能先收到 closed。[Codemode](packages/codemode.md) · [p3 复核](evidence/review-tools.md)
5. 当前官网有 7 页 Markdown 正文与标签不同。例如官网 CLI 增加了 --agent-dir，标签未将它列作内置参数；官网设置页删去了安装遥测，而同时取得的 settings schema 和标签实现仍包含该字段。移植 1.6.1 时应以固定源码、测试预期及对应的线上证据分别定位。[官网核对](official-docs-audit.md) · [官网账本](official-docs.json)

## 分析对象与重建

2026-11-27（Asia/Shanghai）对 opi 内的 .pi/pi-1.6.1 归档做首次静态分析。比较对象为 [Pi v1.6.1](https://github.com/earendil-works/pi/releases/tag/v1.6.1)，commit 为 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，分析输入树的 SHA-256 为 `422ea00d25158df755e7b135be9dbac55a40311757d684db638d0b7c5b1ba9f6`。该归档没有独立的 Git 元数据。[快照](snapshot.json)

4,851 个路径与 Git tree 相同。其中 4,848 个 Git blob 字节相符。两个 Windows 启动脚本采用 CRLF，本地根 package-lock.json 的 30 个可选条目缺少 libc 字段，名称、版本和 integrity 没有差异。按记录从上游 blob 独立重建三份本地文件后，三项 SHA-256 均与清单一致。安装选择应保留这项差异。[逐项差异与重建摘要](evidence/archive-comparison.json)

标签文件模式、4 个已安装 node_modules 排除根、独立发行源 tar 的 44 个额外模型文件、Nix 所固定的目录数据均已登记。本地源码链接使用相对路径指向该归档。另机可按快照重建归档并逐项对照。报告位于外层 opi。此次没有可继承的旧分析账本。[文件清单](source-manifest.json) · [依赖来源](dependencies.md) · [模型生成物核对](evidence/generated-catalog.json)

## 单元覆盖

共 12 个一级包、3 个应用和根构建单元。下表的待处理数包括分段审读。18 个 npm workspace、141 份 package.json 及其他原生/构建单元的路径和归属另有明细。[单元清单](evidence/units.json)

| 单元 | 职责 | 文件 | 全文 | 生成物 | 非代码 | 待处理 |
|---|---|---:|---:|---:|---:|---:|
| [agent](packages/agent.md) | 模型调用、工具批次和流事件 | 21 | 18 | 0 | 0 | 3 |
| [ai](packages/ai.md) | 认证、模型目录与 API 适配 | 490 | 19 | 44 | 0 | 427 |
| [chord](packages/chord.md) | 持久化对象、代际和热重载 | 1,054 | 4 | 0 | 0 | 1,050 |
| [codemode](packages/codemode.md) | QuickJS、限额和间接工具 | 35 | 35 | 0 | 0 | 0 |
| [coding-agent](packages/coding-agent.md) | CLI、SDK、RPC 和会话树 | 886 | 67 | 4 | 0 | 815 |
| [durable](packages/durable.md) | 可恢复对话、事务和存储 | 299 | 2 | 0 | 0 | 297 |
| [env](packages/env.md) | 环境抽象及远端 Rust daemon | 48 | 5 | 0 | 0 | 43 |
| [evals](packages/evals.md) | 私有评估工具和评分 | 31 | 31 | 0 | 0 | 0 |
| [mcp](packages/mcp.md) | MCP 客户端、传输和 OAuth | 57 | 5 | 0 | 0 | 52 |
| [schema](packages/schema.md) | schema 类型、校验与 coercion | 260 | 4 | 0 | 0 | 256 |
| [telemetry](packages/telemetry.md) | span 所有权、NOOP 与调用时序 | 20 | 20 | 0 | 0 | 0 |
| [tui](packages/tui.md) | 终端渲染、Unicode 及原生 I/O | 130 | 11 | 0 | 6 | 113 |
| [p2](units/p2.md) | 实验服务、插件、worker 和语音 | 1,127 | 6 | 0 | 0 | 1,121 |
| [p2-mac](units/p2-mac.md) | AppKit、网页宿主及本机进程 | 38 | 5 | 0 | 0 | 33 |
| [p3](units/p3.md) | headless 实例、supervisor 和 worker | 225 | 14 | 0 | 0 | 211 |
| [build](units/build.md) | 根脚本、CI、打包、Nix 与嵌套单元 | 130 | 13 | 0 | 0 | 117 |

总计 4,851 个文件，其中全文审读 259、继承 0、核对生成物 48、核对非代码 6、待处理 4,538。353 份本地文本资料中，37 份已全文审读、30 份抽读、286 份仅建索引。官网 49 项中，有 42 个独立文档页面，35 页正文与标签逐字节相同；逐项主张仍待审的官网记录有 32 条。[逐文件覆盖](coverage.json) · [文本审读](documentation-index.md) · [文本账本](documentation-reading.json)

## 证据与验收范围

源码导出的 97 条契约各有一个定义好的差分案例，按语义分为 api 23、capability 2、config 8、packaging 2、protocol 33、security 2、state 27。公开 API 索引另有 252 个具体入口、3,955 个逐入口符号。后者可定位到声明，尚须把各入口与行为、错误和副作用逐一关联。[契约](contracts.json) · [公开 API](evidence/public-api-index.json)

交叉复核覆盖并行工具的顺序、分类器失败时保留的用量、Durable 批提交、JSONL/RPC、P3 的进程收尾，以及 MCP 与 QuickJS 的部分失败路径。复核所用断言、修正过的 fixture 和例外条件均保留在报告中。[运行时复核](evidence/review-coding.md) · [coding-agent 复核](evidence/review-runtime.md) · [P3 与原生组件复核](evidence/review-tools.md) · [工具契约复核](evidence/review-cross-tools.md)

构建发布的范围由根 build 链、私有标记、发布脚本和 CI 分片决定。此处记录的是测试源码和预期，Pi、外部 provider、原生加载器及 Rust 差分用例实际执行数为 0。测试影响为 none。尚阻碍整仓静态基准的五组问题和待运行验证分别列在 [待查问题](open-questions.md)。

## 本次检查

| 检查 | 实际结果 |
|---|---|
| pi_report_tools.py verify | 通过。重算本地树摘要，检查 12 份包报告、本地文档路径、阅读范围、链接目标及格式。 |
| pi_report_tools.py verify --replica | 退出 1。首个未完成的覆盖项是 .github/APPROVED_CONTRIBUTORS；完整性门槛还要求收尾其余源码和官网主张。按 pi-analyze 的交付规则，本次保留为部分报告。 |
| 独立账本复核 | 4,851 个覆盖条目和 manifest 一一对应；97 条契约与 97 个案例双向吻合，307 段源码引证均在实际审读范围内。49 个官网条目、报告内的章节跳转和固定提交的源码定位均已检查。 |
| opi 文档与工作树 | python scripts/opi-doc-check.py、git diff --check 均通过。另逐文件检查了全部新报告的 UTF-8、LF 和行尾空白。报告文件均未暂存，无 Git 提交。 |
