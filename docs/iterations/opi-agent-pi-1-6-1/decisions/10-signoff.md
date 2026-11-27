# 哪些材料足以签署 1.6.1 等价性

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立接入与完整复刻如何分别验收](02-acceptance-scope.md) · [工具和模型共用的 Schema 由谁维护](05-schema-owner.md) · [模型 SDK 与遥测 SDK 要对齐哪些入口和输出](06-sdk-observations.md) · [Agent 循环、工具、会话和协议各由谁拥有](07-runtime-ownership.md) · [旧测试如何判定去留并迁到合适的证明层](08-test-ownership.md) · [开发者照着 README 接入的最小完整路径](09-onboarding.md)

## Question

如何把既有 pi-ai-rust-acceptance.md 的验收方法移植到 Agent、AI、Schema、Telemetry，同时分别签署行为、工程、证据和运行门？

原标准基准 a57438e918350a2387d7518e46c74f367cc7feaf / 1.5.0。保留 B01–B06 的对象固定、公开面清点与冲突处理，以及测试分层和逐门签字。冻结新 catalog、依赖、features、Node/Rust、平台。每个案例记录同一输入、输出、偏序和副作用，区分历史通过、定义、原版录制、双端通过和有意差异。将性能预算同版本事实分别批准；任何 skip 不能充当通过。

[scripts/pi-sdk-conformance/differential/README.md](../../../../scripts/pi-sdk-conformance/differential/README.md) · [docs/research/pi-analysis/2026-11-27-ef4a1cfcca62/snapshot.json](../../../../docs/research/pi-analysis/2026-11-27-ef4a1cfcca62/snapshot.json)

### 两份验收结论共用哪些证据

建议采用用户参考稿第 1、2、8、9、11、12 节的验收方法。参考稿以 Pi AI 1.5.0 为对象，具体阈值和测试数量都有原来的适用范围。对本轮每份结论都单列范围、行为、结构、测试、运行、交付六项，分别附证据和判定。README 示例是独立接入的必要证据，公开 Agent 时序、授权及用到的底层契约也要通过。[两道验收的范围](02-acceptance-scope.md) · [Agent 可观察时序](07-runtime-ownership.md) · [随包示例](09-onboarding.md)

| 验收项 | Agent 独立接入 | 完整 SDK 对齐 |
|---|---|---|
| 范围 | 列明承诺给 Rust 开发者的 Agent 入口、随包依赖、进阶用法及明确的产品迁移路径。 | 从固定版 AI、Schema、Telemetry 的包入口、通配导出、公开类型与方法、CLI、生成数据和第三方影响面逐项映射。 |
| 行为 | 取证首段文本、终态、订阅收尾、无新输入的继续、已授权的工具结果进入下一次请求、拒绝授权后零执行和取消。对并行批次分别比较完成事件和消息历史。 | 使用相同输入、同一受控对端和相同调度条件，从两边公开入口记录请求、回调、输出字段、失败阶段与清理。类型承诺用正反编译例或可定位的 Rust 对应契约验证。 |
| 结构 | 从仓外依赖图检查产品存储和命令传输的归属。用实际产品调用验证旧会话可读、压缩和 RPC 迁移。 | 用 Cargo 解析的实际 features、模块依赖和适配器接口证明所有权和最小配置；通用 Schema 在已选定的 `opi_ai::schema` 公开入口独立测试。 |
| 测试 | 两份语言版本的随包示例均在干净的仓外项目实际运行。工具授权有允许和拒绝两例，事件顺序用屏障控制。 | 将原测试参数化用例、协议与错误路径映射到具名断言；用删回调、重排事件、丢用量字段等负例检验比较器。迁移记录可追溯到替代用例及实际移除项。[测试迁移](08-test-ownership.md) |
| 运行 | 核对取消后的资源释放、授权及脱敏、订阅者处理完成时点。按声明的平台、features 和预算保留真实运行结果。 | 按能力验证流、并发和故障路径。默认、最小、单项和已知组合分别取证。例行 Linux CI 与 Windows/macOS 原生验证可复用相同候选的结果，测试未覆盖的组合单列。[仓库平台规则](../../../engineering/ci.md) |
| 交付 | 保存实际打包的 crate 摘要、仓外 `Cargo.toml` / lockfile、解析后的依赖图、示例命令和输出。迁移说明逐个给出旧入口、替代写法和受影响的调用者；确需过渡入口时注明退役条件。 | 保存版本及制品清单、材料来源、原始双端输出、比较器版本、命令与复验说明。测试使用合成凭据。 |

### 如何更换基准和判读结果

- 参考稿中的 205 份源码、185 份原测试属于 1.5.0。1.6.1 静态索引按 package exports 展开了 Agent 2 项（含 `./package.json`）、AI 182 项、Schema 2 项、Telemetry 3 项，共 189 项。AI 另有 `pi-ai` CLI。实施时以实际发布包的解析结果复核这些入口，再展开符号、方法、配置和行为案例；入口数本身无法表示契约覆盖率。[固定版本入口索引](../../../research/pi-analysis/2026-11-27-ef4a1cfcca62/evidence/public-api-index.json) · [AI manifest](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/package.json)
- 冻结 TS 与 Rust 候选、模型目录和价格数据、lockfile、工具链、平台、features、fixtures 和打包制品的内容摘要。现有差分工具默认读取 1.5.0，重放时显式指定已核对的 1.6.1 材料，并写入新的结果位置。Pi 本地归档与标签的三个文件字节差异已有记录，涉及受测路径时要说明采用哪一份。[快照](../../../research/pi-analysis/2026-11-27-ef4a1cfcca62/snapshot.json) · [目录来源](../../../research/pi-analysis/2026-11-27-ef4a1cfcca62/evidence/generated-catalog.json) · [重放工具](../../../../scripts/pi-sdk-conformance/differential/README.md)
- 每条结果保留契约 ID、输入和前置状态、判等规则、双端原始轨迹、运行身份和具名断言。按参考稿 T10，受控差分先重复 TS 至少三次，固定唯一结果或有依据的允许集合。正常、失败、取消分开统计。运行器的退出码为零仍可能表示 `DIFFERENCES_REQUIRE_DECISION`，签署人须读取比较结论。
- 所有适用必验项均有证据且通过，才能签相应范围。已批准的有意差异要列入口、两边的实际结果、理由和影响，只能签注明差异的结论；“严格等价”要求声称范围内的可观察行为零差异。缺测、受阻、跳过、基准冲突和未解释差异均阻断所涉范围。不适用项记录理由。L8 的真实服务连通单列，只有另行声称某个真实端点当前可用时才需要该候选的近期运行记录。

### 性能预算

保留参考稿 Q05 对仍可比的 AI 负载和采样方式。例如 1,000 字符本地 Faux、并发 1/8/32 的客户端 p95、p99 与 CPU/请求，Rust/TS 的单侧 95% 置信上限为 1.10，吞吐的单侧 95% 置信下限为 0.90。先确认两端输出和消费方式一致，再用同机 release 构建与锁定的 TS 运行时、预热 5 批、至少 30 个配对批次测量。取消到资源释放另用参考稿的取消预算。

Agent 特有路径先以 1.6.1 受控基线定标。至少覆盖首段文本、B 工具完成至订阅者收到通知、慢监听器释放至 Agent 空闲、普通取消至资源释放。分别声明计时起止、可比负载、样本量和通过阈值，在首次候选计分前固定；阈值未确定或结果缺失时，该范围的运行验收保持待验。真实模型服务延迟和人为设置的屏障等待从 SDK 开销中分开记录。

## Answer

维护者于 2026-11-27 同意上述签署规则。Agent 独立接入和完整 SDK 对齐分别提交六项验收证据。必测项缺少结果时，对应结论保持待验。获准保留的可观察差异须写入签署结论，只有声明范围内的可观察行为零差异才能签署严格等价。

可比的 AI 负载沿用参考稿的预算和统计方法。Agent 特有负载先用受控的 Pi 1.6.1 基线定标，在 Rust 候选首次计分前固定预算。此决定完成规划，两份运行验收结论均待实施取证。
