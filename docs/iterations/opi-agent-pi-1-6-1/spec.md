# opi-agent 独立接入与 Pi 1.6.1 对齐计划

Status: active

Owner: Luiz / Codex

Baseline: Pi v1.6.1 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`；opi 0.8.4 `733f01e7de370d78c6c58726fa87ccbb0e423028`。

规划于 2026-11-27 定稿。目标是让开发者从空 Cargo 项目开始，用 `opi-ai` 配置模型，用 `opi-agent` 接收流式回复、运行自己授权的工具。第一道验收覆盖 Agent 的公开承诺及沿途依赖；第二道覆盖 Pi 1.6.1 的 AI、Schema、Telemetry 公开契约。两道均待实施和运行取证。[决策地图](map.md) · [验收范围](decisions/02-acceptance-scope.md) · [Pi Agent 使用指南](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md)

## 开发者应能完成的两件事

1. **从空项目收到第一段文本。** 随包中英文 README 给出可运行的 `Cargo.toml` 和示例。应用显式依赖 `opi-agent`、`opi-ai` 及示例所用的 Tokio，配置 provider、选择模型、创建 Agent、订阅文本增量、调用 prompt，最后观察到终态。标准消息由库负责转换，自定义消息可替换转换逻辑。0.8.4 的构造器当前要求八个参数，实施时用这个示例检验简化后的签名。[当前构造器](../../../crates/opi-agent/src/agent.rs#L581) · [接入决定](decisions/09-onboarding.md)
2. **让模型调用一个工具并使用结果。** 第二例注册带 Schema 的工具，由宿主显式授权。允许时工具执行一次，下一次模型请求含其结果。拒绝时执行计数为零。用实际打包的 crate 在 workspace 外运行这两例，本地受控端点驱动相同的 provider 路径，检查文本事件和下一次模型收到的请求。随包指南说明实际 Cargo features、凭据入口和进阶操作，现有 AI 仓外验证脚本可复用。[工具授权断言](../../../crates/opi-agent/tests/tool_authority.rs#L466) · [已有 AI 示例验证](../../../scripts/pi-sdk-conformance/run_readme_examples.py)

## 包边界与首批行为差异

| 负责人 | 现状与实施目标 | 首批核验 |
|---|---|---|
| `opi-agent` | 核心拥有内存历史、轮次、steering 与 follow-up 队列、流式调用、订阅、取消和工具调度。宿主提供授权策略，核心以实际执行参数取得授权。 | 并行 A、B 中 B 先完成，A 未释放时订阅者已收到 B 的结束事件。工具结果消息、轮次结果和下一次模型收到的历史仍为 A、B。当前 `join_all` 路径等待整批结束。[核心时序与用例](decisions/07-runtime-ownership.md) |
| `opi_ai::schema` | Rust 已有编译、校验和参数转换，Agent 缓存注册时的编译结果。首阶段保留此公开模块并独立测试。出现需要单独安装 Schema 的外部消费者时再规划独立 crate。完整验收还要映射 Pi 的构造器、静态类型承诺、相等性、校验器和可选 formats。 | 分别测通用校验和工具入口。固定整数字段收到字符串 `"42.1"`、字符串长度边界、无效日期启用与关闭 format 检查、错误路径和输入是否被改写。Pi 工具转换将该整数样本转为 42，当前 Rust 对此有差异。[Schema 决策](decisions/05-schema-owner.md) · [Pi 公开入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/src/index.ts) |
| `opi-ai` | 以现有 Models、provider 和协议模块为起点，映射发现与注册、鉴权、聊天流、分类、图像、延迟结果、恢复与清理，以及兼容入口、CLI 和目录数据。 | 分类请求先回可重试的 503 再回 200，每次都应在读响应体前通知。分类用量输入 2,000、缓存读 1,600、缓存写 100 时，普通输入应为 300；另查结果或解析失败后可观察的 `responseId` 和用量。[SDK 差异与入口](decisions/06-sdk-observations.md) |
| `opi-telemetry` | 已有显式上下文、内存后端和三种指标。补齐跨上下文传播、span links、存储查询、文本渲染和适配器一致性测试。OpenTelemetry、Sentry 的配置与导出归宿主，Pi 的 SQLite 实现在 Chord。 | 注入和提取同一 carrier，比较父子关系、链接、已结束记录的查询和渲染。直接调用遥测接口能收到适配器错误；自动观察模型请求时保留模型原始成功值或错误，并记录诊断。[SDK 观察与错误](decisions/06-sdk-observations.md) |
| `opi-coding-agent` 及其产品适配 | 会话 JSONL、恢复、压缩策略、命令 RPC 和对应的 JSONL 传输由产品负责。Pi `streamProxy` 属于独立 Agent 的模型 HTTP 客户端，须单独验收。 | 旧会话可读，尾行损坏能恢复，压缩后的下一次请求正确，现有命令响应仍能由产品客户端消费。分别测试模型代理协议和产品命令协议。[产品调用与迁移边界](decisions/07-runtime-ownership.md) |

**第三方依赖按实际调用链取证。** Pi AI 有 9 个直接第三方运行时依赖。Anthropic、OpenAI、Google SDK 核对发包、响应流和错误阶段；AWS Bedrock 与凭据 SDK 核对事件帧、异常及凭据选择；Smithy HTTP handler 和两个代理包核对模型与凭据请求实际经过的代理；`partial-json` 核对不完整输入的预览及最终解析。Pi Schema 和 Telemetry 都没有直接第三方生产依赖。Schema 随源码交付部分 TypeBox 逻辑和许可，Ajv、Zod 等用于开发对照。实施清单要标出每项在 Pi 的调用点、Rust 对应实现和运行证据。[依赖版本、Rust 对照及逐项样本](decisions/03-dependency-behavior.md)

## Rust 工程与调用者迁移

`lib.rs` 提供稳定导出和最小 rustdoc 用例。`agent.rs` 管内存状态、订阅及运行控制；低层循环按轮次调度、请求准备与收尾、工具预检与并发写回拆成私有模块。工具注册、Schema 缓存和最终参数授权置于同一调用链，事件类型和宿主 hooks 保留明确的公共入口。具体文件名可随现有调用点微调。[候选文件布局](decisions/07-runtime-ownership.md) · [仓库工程约定](../../engineering/README.md)

| 当前调用 | 迁移时应保持或建立的行为 |
|---|---|
| `continue_(text)`、认证后的 `retry_last_turn` | 逐个辨别追加用户文本、从已有上下文继续、认证恢复重试。新增无参数继续入口，避免重复写入用户消息；覆盖空历史、末条角色、队列优先级和取消。 |
| `should_stop_after_turn` 和产品压缩协调 | 新收尾入口在工具结果就绪后、`turn_end` 前运行。正常轮次允许请求一次仅含已有上下文的后续调用。验证错误和中止仍结束运行，产品准备与提交保留各自的时点。 |
| 高层订阅和低层事件流 | 高层 Agent 按注册顺序等待异步监听器，包括最后的 `agent_end`。低层流有序交付，消费者可独立处理。分别用暂停的监听器验证空闲时点与生产者进度。 |
| 现有会话、SDK 和命令桥的公开路径 | 允许有迁移说明的 0.x 调整。盘点 crate 外部和产品调用，给出旧写法、替代路径、兼容性验证及中英文说明。确需过渡入口时据实际调用者记录期限和退役条件。 |

公开路径的兼容级别以实际调用和既有文档为依据。先核对消费者，再随责任迁移。更新 Unreleased、双语 README 和指向旧入口的示例。[公开兼容决定](decisions/01-public-contract.md) · [现有 Agent 导出](../../../crates/opi-agent/src/lib.rs)

## 实施顺序与每步完成条件

| 顺序 | 实施工作 | 可交付的完成证据 |
|---|---|---|
| 1. 冻结输入与覆盖范围 | 固定 Pi、Rust、目录数据、依赖、环境、features 和候选制品。用 1.6.1 实际发布包核实静态索引的 189 个入口（Agent 2、AI 182、Schema 2、Telemetry 3）和 AI CLI，展开符号、方法、平台条件及原测试。标记属于哪道验收。 | 可复查的入口清单、行为及调用者映射、版本化样本。已有差分工具默认读取 1.5.0，新运行显式选择 1.6.1 并另存结果。[材料和判读规则](decisions/10-signoff.md) |
| 2. 锁定关键行为 | 先录制 Pi 的并行工具事件与历史、继续、收尾、订阅和失败路径。建立 opi 必须保留的授权与产品存储回归。对 Agent 用到的 AI、Schema、Telemetry 入口补齐确定性样本。 | 每个差异可以从固定输入复现，旧断言去向明确；执行计数、事件顺序、模型历史和错误阶段分别可查。[测试边界](decisions/08-test-ownership.md) |
| 3. 改造运行时与产品调用 | 分批迁移请求、工具、事件与产品状态。让简化构造入口和低层入口共用核心逻辑，并使现有产品使用迁移后的路径。 | 公开行为测试、旧会话样本、产品压缩与 RPC 回归通过；受影响调用者及其迁移说明齐备。 |
| 4. 签署 Agent 独立接入 | 从仓外运行双语文档的两个示例，核验模型代理、继续、取消等承诺的进阶接口。按所用依赖与声明平台补齐运行证据。 | 实际打包的制品与依赖图、可重放命令、事件和最终请求；独立接入六项验收均有结论。[仓外接入](decisions/09-onboarding.md) |
| 5. 完成 SDK 逐项差分 | 按第 1 步清单关闭其余 provider、Schema、遥测、第三方依赖与宿主条件的差异。可与第 3、4 步并行推进不共用改动的部分。 | 每条适用契约有双端轨迹或对应的类型验证；偏差、适用范围、失败与缺测有明确记录。完成第二份签署材料。[完整 SDK 验收](decisions/10-signoff.md) |

## 测试重组与过时内容清理

基线中 `opi-agent/tests/` 顶层有 35 个 Rust 文件；`opi-ai` 有 124 个显式测试目标、16 份共享辅助代码。按调用者和单条断言分配测试。内部状态和资源所有权测在私有模块旁；Agent 公开行为测在独立集成目标，可按生命周期、工具、队列设子模块；AI 的 HTTP、SSE 和其他协议沿用现有 provider 测试目录。跨语言差分使用固定输入和各自的公开入口，发布包体验由仓外消费者验证。独立 feature、平台或进程隔离的目标保留独立运行条件。[Cargo、Tokio 和 reqwest 的依据](decisions/04-rust-test-evidence.md) · [AI 现有目标及运行入口](../../../crates/opi-ai/tests/targets.tsv)

每批给断言标记 `add`、`update`、`delete`、`retain` 或 `none`，迁移位置另记。例如，分类器收到 HTTP 200 和损坏 JSON 时保留解析失败断言，更新旧的“回调零次”预期；会话尾行恢复的断言随产品持久化迁移；拒绝授权后零执行的断言留在核心。删除重复或已退役的断言时核对替代证据，同时清除孤立夹具、辅助代码、Cargo 目标、CI 选择器和过时的双语说明。运行具名测试并确认实际执行数，带版本的旧会话样本和历史差分保留其原始用途。[用例去留和运行验证](decisions/08-test-ownership.md)

## 签署与交接

两份结论均分别评定**范围、行为、结构、测试、运行、交付**。适用的必验项缺测、受阻、跳过或有未解释差异时，对应范围保持待验。有意保留的差异列明入口、两端表现、影响与批准理由。声称范围内的可观察行为零差异，且证据齐备，才能签“严格等价”。可比的 AI 性能负载沿用参考稿预算；Agent 的首段文本、工具完成通知、监听器释放至空闲、取消至清理先以 Pi 定标，在 Rust 候选首次计分前冻结阈值。[六项证据、原稿适用范围与性能预算](decisions/10-signoff.md)

本次完成的是实施计划。已有源码、归档核对和部分 Pi 单侧探针可用于选取反例。实施从第 1 步的候选材料清单开始，随后交付 1.6.1 双端轨迹、仓外执行结果和实测性能。两份签署结论由这些材料决定。[快照与归档差异](../../research/pi-analysis/2026-11-27-ef4a1cfcca62/snapshot.json)
