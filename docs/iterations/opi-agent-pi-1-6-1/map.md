# 让外部 Rust 应用独立使用 opi-agent，对齐 Pi 1.6.1

Label: wayfinder:map

## Destination

形成一份可交给实施者的设计和验收计划。开发者从空 Cargo 项目出发，依照随包文档配置模型、订阅事件、发出提示并使用工具；计划逐项说明 Pi Agent、AI、Schema、Telemetry 的对应行为、依赖、测试责任和验证证据。

2026-11-27 已定稿。[改造计划与实施顺序](spec.md)

## Notes

- 固定 Pi v1.6.1 的 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe` 与 opi 0.8.4 的 `733f01e7de370d78c6c58726fa87ccbb0e423028`。Pi 的本地输入为 `.pi/pi-1.6.1`；其字节差异、生成目录来源及尚待审读范围已有记录。[快照](../../research/pi-analysis/2026-11-27-ef4a1cfcca62/snapshot.json)
- 讨论使用 wayfinder、grilling、domain-modeling。Agent Core 与 Reference Product 沿用现有术语。[术语](../../GLOSSARY.md) · [本地跟踪规则](../../agents/issue-tracker.md) · [决策票目录](decisions/)
- 验收参考为用户提供的 `C:/Users/Luiz/Documents/Codex/2026-11-03/r/outputs/pi-ai-rust-acceptance.md`，SHA-256 为 `290e741ffe302f683d1456c042f67db2092aae0638a0a033eba49f0f76b02699`。它和仓内的旧差分收据均须按各自的源码版本解释。
- 十项决定均已记录。研究票保存来源和可复测样本，设计票保存维护者确认的契约，实施者可由下表追溯依据。

## Decisions so far

- [独立 Agent 的公开兼容边界](decisions/01-public-contract.md) 允许有迁移说明的 0.x API 调整，要求验证产品调用者、旧会话可读性和拒绝授权后零执行。
- [独立接入与完整复刻如何分别验收](decisions/02-acceptance-scope.md) 分别签署仓外 Agent 接入与 Pi 1.6.1 底层 SDK 完整对齐，各有独立证据。
- [三份上游包的第三方依赖分别决定哪些可观察行为](decisions/03-dependency-behavior.md) 确认了九个第三方生产依赖及 Schema、Telemetry 的随包和宿主边界，留下可复测的协议样本。
- [Cargo 和成熟 Rust 库如何分隔公开行为、协议与私有测试](decisions/04-rust-test-evidence.md) 给出了四种证据各自能证明的行为，以及可复用的本仓测试清单。
- [工具和模型共用的 Schema 由谁维护](decisions/05-schema-owner.md) 首阶段保留 `opi_ai::schema` 并独立测试，当外部应用需要单独依赖 Schema 时再拆 crate。
- [模型 SDK 与遥测 SDK 要对齐哪些入口和输出](decisions/06-sdk-observations.md) 按 Pi 的时点验收 AI 回调，保留 opi 对直接遥测错误和模型业务结果的交付保证。
- [Agent 循环、工具、会话和协议各由谁拥有](decisions/07-runtime-ownership.md) 将运行、授权执行和公开事件时序归核心，将会话持久化、压缩策略与命令 RPC 归产品。
- [旧测试如何判定去留并迁到合适的证明层](decisions/08-test-ownership.md) 按调用者和单条断言迁移测试，同时清除失效断言、孤立夹具、过时运行入口和说明。
- [开发者照着 README 接入的最小完整路径](decisions/09-onboarding.md) 中英文文档与仓外验收共用两个随包示例，分别覆盖流式回复，以及工具授权和结果回传。
- [哪些材料足以签署 1.6.1 等价性](decisions/10-signoff.md) 两份结论分别举证六项验收，披露有意差异，性能预算在候选计分前固定。

## Not yet specified

实施时按实际调用者确定各旧入口的替代写法及必要的过渡期限，按 Pi 实测值确定 Agent 性能阈值。对应证据列入[实施计划](spec.md)。

## Out of scope

本次地图止于规划。发布 crate、搬迁代码、删除测试和使用真实供应商凭据属于后续实施。
