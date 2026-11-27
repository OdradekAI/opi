# 独立接入与完整复刻如何分别验收

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: —

## Question

Agent、AI、Telemetry 和 Schema 的完整对齐都列入计划。独立 Agent 何时可以对外声明可用？是否允许 Agent 的发布包接入证据先行，底层 SDK 的完整复刻在独立验收门完成？

建议设两个结论。第一项要求仓外消费者通过 Agent 的接入及全部被 Agent 依赖的契约。第二项要求锁定版本的 AI、Telemetry 及选定 Schema 公开面逐项有去向并关闭差异。第一项不能代替第二项。还需区分 Rust 原生调用与既有 JS 程序原样运行所需的 ABI。

[crates/opi-agent/Cargo.toml](../../../../crates/opi-agent/Cargo.toml) · [scripts/pi-sdk-conformance/README.md](../../../../scripts/pi-sdk-conformance/README.md) · [Pi packages/agent/README.md:11](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L11)

## Answer

维护者于 2026-11-27 确认分两道验收，两项都纳入本次改造计划。

1. **Agent 独立接入。** 从 workspace 外的空 Cargo 项目按随包 README 安装和使用 opi-agent，走通配置模型、订阅事件、发出提示和工具调用，并验证这条路径所依赖的 AI、Schema 和 Telemetry 行为。通过后可以单独声明 Agent 接入通过。
2. **底层 SDK 完整对齐。** 以 Pi 1.6.1 锁定的 AI、Telemetry、Schema 公开契约为清单，逐项记录 Rust 入口、可观察输出、差分证据和获准保留的偏差。仍有未验证项时，完整对齐保持待验。

两道验收分别保留可复跑的证据和结论。入口清单、用例及签署材料在后续决策票细化。
