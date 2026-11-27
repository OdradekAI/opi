# 工具和模型共用的 Schema 由谁维护

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立 Agent 的公开兼容边界](01-public-contract.md) · [三份上游包的第三方依赖分别决定哪些可观察行为](03-dependency-behavior.md)

## Question

保留 opi_ai::schema，还是把通用校验所有权迁到可单独依赖的 opi-schema？哪些能力面向普通开发者，哪些由 AI 和 Agent 在调用点组合？

已存在编译、校验、强制转换和每次注册的缓存。Pi 对整数字段把字符串 “42.1” 转成 42，当前 Rust 要求数值恰为整数。应先把这类输入、错误路径、可选 null、引用和长度单位固定到两端。若确认 schema 的独立消费者与公共契约，建议抽取纯引擎并评估旧路径再导出。模型协议投影、工具错误文案及授权由调用者拥有。

[crates/opi-ai/src/schema/mod.rs:134](../../../../crates/opi-ai/src/schema/mod.rs#L134) · [crates/opi-ai/src/schema/normalize.rs:562](../../../../crates/opi-ai/src/schema/normalize.rs#L562) · [crates/opi-agent/src/validation.rs](../../../../crates/opi-agent/src/validation.rs) · [crates/opi-ai/src/transcript.rs:831](../../../../crates/opi-ai/src/transcript.rs#L831) · [Pi packages/ai/test/validation.test.ts:96](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/validation.test.ts#L96)

## Answer

维护者于 2026-11-27 确认，首阶段由 `opi_ai::schema` 继续提供通用 Schema 校验，并通过它的公开入口独立测试。Agent 注册工具时复用这套引擎，注册缓存和工具执行策略归 Agent。测试分开覆盖普通 Schema 的编译与校验，以及经过工具调用入口的转换、错误和授权结果。

等明确有外部 Rust 消费者需要脱离 `opi-ai` 单独安装和使用 Schema 时，再规划抽出 `opi-schema`。当前包边界决定不缩减 Pi 1.6.1 Schema 的完整对齐范围。整数转换、字符串长度和 format 的差异仍需逐项验证。
