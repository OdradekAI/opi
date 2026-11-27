# 独立 Agent 的公开兼容边界

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: —

## Question

新建的 Rust 应用要保留哪些公开行为？已有 Rust 调用者使用的路径、事件、工具授权与存储格式各自应该如何迁移？划定可破坏的 0.x API 和必须保留的产品行为。

opi-agent 已可作为 Cargo 依赖，现有文档按 supported、unstable、candidate removal 分级。opi-coding-agent 直接使用会话、压缩和 RPC。评估迁移时要核对拒绝授权后的执行次数、错误脱敏和旧数据可读性。例如，Pi 的 beforeToolCall 能接触已验证参数，而 opi 在工具运行前用最终参数授权。如果保留这一差异，差分报告要具名列出。

[opi-agent 公开 API 分级](../../../../crates/opi-agent/README.md#api-surface-classification) · [crates/opi-agent/src/agent_loop.rs:2539](../../../../crates/opi-agent/src/agent_loop.rs#L2539) · [crates/opi-coding-agent/src/tool_authority.rs:418](../../../../crates/opi-coding-agent/src/tool_authority.rs#L418) · [Pi packages/agent/test/agent-loop.test.ts:581](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L581)

## Answer

维护者于 2026-11-27 确认，独立接入可以要求现有 Rust 调用者做有迁移说明的 0.x 破坏性 API 调整。每处调整都要给出现有写法、替代写法和受影响调用点，并验证 opi-coding-agent 等实际消费者。

实施验收用既有会话样本验证旧数据仍可读，用记录工具执行次数的测试验证拒绝授权后执行次数为零。钩子时序已在运行时决策中确定，实施时按实际调用者记录旧入口、替代写法和必要的过渡期限。[运行时职责](07-runtime-ownership.md) · [交付材料](10-signoff.md)
