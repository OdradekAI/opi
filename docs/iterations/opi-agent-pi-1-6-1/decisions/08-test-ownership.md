# 旧测试如何判定去留并迁到合适的证明层

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立 Agent 的公开兼容边界](01-public-contract.md) · [Cargo 和成熟 Rust 库如何分隔公开行为、协议与私有测试](04-rust-test-evidence.md)

## Question

每个测试要向哪种调用者证明什么？哪些保留、更新、移动或删除？如何维护旧版和 1.6.1 的双端期望，保护已有授权及持久化契约？

优先处理可观察矛盾。Pi 在 B 先完成时要求结束事件 B、A，工具结果 A、B。opi 目前在 join_all 后按 A、B 发事件。用屏障控制顺序，区分通知和历史，保留历史回归证据。AI 已有 target 清单、共享 helper 所有权及 runner 绑定；逐条迁移时检查选择器仍执行有意义的断言。

[crates/opi-agent/tests/agent_loop_semantics.rs:1621](../../../../crates/opi-agent/tests/agent_loop_semantics.rs#L1621) · [crates/opi-ai/tests/targets.tsv](../../../../crates/opi-ai/tests/targets.tsv) · [crates/opi-ai/tests/support/OWNERS.tsv](../../../../crates/opi-ai/tests/support/OWNERS.tsv) · [scripts/pi-sdk-conformance/differential/README.md](../../../../scripts/pi-sdk-conformance/differential/README.md) · [Pi packages/agent/test/agent-loop.test.ts:790](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L790)

### 具体放置示例

| 证明目标 | 候选位置与组织方式 |
|---|---|
| 取消清理、运行代际、内部状态转移 | 私有模块旁的 `#[cfg(test)]`。共享输入仅供测试。 |
| 外部开发者看见的事件、工具与继续执行 | `crates/opi-agent/tests/agent_contract.rs` 可作为入口，按 lifecycle、tools、queues 设子模块。保留需要不同 feature 或进程隔离的独立 target。 |
| 各 provider 的 HTTP/SSE、错误与计费 | 沿用 `crates/opi-ai/tests/` 中已有的协议家族。由受控对端送出相同原始字节，让发布的 Rust API 发请求，分别断言 wire、回调和结果。 |
| TS 与 Rust 的等价判断 | 复用 `scripts/pi-sdk-conformance/differential/` 的双端驱动；新建 1.6.1 基线，旧 receipt 继续标原 commit。 |
| 随包指南能否被普通 Cargo 用户执行 | 用中英文 README 和 examples 生成真正包外的 consumer，禁用 workspace 路径兜底。在发布物上运行正例和可控制的失败例。 |

## Answer

维护者于 2026-11-27 确认按调用者与单条断言重组测试，并要求检查和移除过时内容。同一函数中的时序断言和错误断言分别判定。以本次基线计，Agent 的 `tests/` 顶层有 35 个 Rust 文件，AI 有 124 个显式测试目标、124 份目标源码、16 份共享 helper 和 60 条目标依赖。文件和目标清单用来追踪迁移，重构验收衡量公开行为、错误路径和运行条件的覆盖。

| 代表性断言 | 迁移动作及通过条件 |
|---|---|
| 拒绝工具授权后执行次数为零 | `retain`。核心仍负责执行授权决定。保留经 `Agent::prompt` 触发真实注册工具、读取执行计数的断言；保留允许时执行一次的对照。[拒绝用例](../../../../crates/opi-agent/tests/tool_authority.rs#L466) · [允许用例](../../../../crates/opi-agent/tests/tool_authority.rs#L271) |
| 并行工具结束事件 | `update`。用同步信号使 B 先完成，在释放 A 前实际观察到 B，另查下一次模型请求历史为 A、B。保持每个工具恰有一次完成事件的断言。[旧断言](../../../../crates/opi-agent/tests/agent_loop_semantics.rs#L1621) · [Agent 时序决定](07-runtime-ownership.md) |
| HTTP 200 携带损坏的 JSON | `update`。当前 Rust 用例同时要求分类失败、响应回调为零。保留失败断言。对使用 Pi 共享请求逻辑的 OpenAI Decisions 路径关闭重试，断言回调收到一次 200，随后仍得解析失败；同一 Rust 用例覆盖的其他协议按各自上游入口核实。可用本地服务先发响应头、收到回调信号后才发正文，验证时点。[旧断言](../../../../crates/opi-ai/tests/classifier_contract/cross_protocol.rs#L417) · [Pi 发送器](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L92) |
| 会话 JSONL 的尾行损坏 | `retain`，随持久化职责迁到产品测试。继续断言能恢复已完整写入的记录且报告截断。文件中对内存消息的断言逐例归属。[当前恢复用例](../../../../crates/opi-agent/tests/session_storage.rs#L504) |
| 普通 Cargo 消费者按 Agent README 运行 | `add`。复用现有 AI 发布包验证思路，从实际打包的 Agent 和依赖运行随包示例，核对是否真正进入工具调用与事件订阅。[现有 AI 仓外脚本](../../../../scripts/pi-sdk-conformance/run_readme_examples.py#L56) |

迁移记录列出原用例、调用者和输入、原断言与新断言、所在目标、feature、运行命令及结果。动作采用 `add`、`update`、`delete`、`retain`、`none`；迁移位置单列。对 `delete`，标出覆盖同一输入、失败阶段和输出的替代断言，或链接正式退役的契约并核对受影响调用者。独立 feature、进程隔离、平台限定或被外部脚本选中的用例保留运行条件。更新选择器后实际执行到对应的具名测试；只编译或过滤出零项无法证明迁移成功。旧基线和 1.6.1 分别保存其上游 revision、输入和运行结果。[AI 目标与运行器](../../../../crates/opi-ai/tests/targets.tsv) · [差分材料与重放](../../../../scripts/pi-sdk-conformance/differential/README.md)

每批迁移同时查找旧用例名、公开路径和契约描述的引用。替换已失效的断言，删除仅被退役用例使用的 fixture、helper、目标声明和 runner 选择器，同步更新清单、CI 与中英文使用说明。仍有调用者的旧输入样本、会话格式回归和带版本的历史差分证据按其用途保留。签收时记录实际移除项、仍需保留项及原因，并运行替代测试和受影响的清单检查。
