# Opi 技能用户手册

正式技能位于 `.agents/skills/`，`.claude/skills` 是别名。所有 `opi-*` 技能
均须显式调用；阅读或维护技能不等于执行。打开选定的 `SKILL.md`，只加载当前模式
需要的参考。

## 选择入口

- 普通工作先确认目标，并遵循[任务级上下文](../../docs/agents/context.md)。小而明确的任务
  直接进行；存在大型未决选择空间时请求 Wayfinder，已接受的架构选择记录到 ADR。
- 对齐、文档、评测和发布工作使用下面对应的技能。它们不是每次迭代的必经阶段。
- 提交、发布、凭据和付费试次保留各自的明确授权边界。

正常循环是：用户目标 → 检查与澄清 → 小切片实施 → 验证 → 同步受影响的上下文。

## 技能参考

| 技能 | 结果 / 归属产物 | 入口或停止边界 |
|---|---|---|
| `opi-align` | 按 Pi 版本、crate 或具体行为审查或对齐 Opi。按需运行或核验独立评测 | [调用说明](opi-align/SKILL.md)。审查和方案保持只读，对齐包含明确的兼容性修复。付费执行需明确范围和预算 |
| `opi-document` | 按受众和公开边界维护 Opi 文档 | targeted 是默认范围，公开文档 full 审计须明确调用 |
| `opi-release` | 版本、包、公开 Git 和 crates.io 发布 | 公开 Git 与不可逆发布分别设置关卡 |

## 共享验证

使用[检查选择](../../docs/engineering/README.md#verification)和共享的[变更范围参考](_shared/references/change-scope-and-check-selection.md)
选择适用检查。构建或维护缓存前读取 [Cargo 缓存生命周期](_shared/references/cargo-cache-lifecycle.md)。
`opi-align` 可独立复用测试与差分脚本。未发布的 `opi-eval` crate 负责 benchmark 执行与离线比较。两者均不构成产品 CI 或发布条件。

[文档导航](../../docs/README.zh.md) 负责上下文路由。已接受的架构选择写入聚焦的 ADR。
评测、研究和其他历史证据不属于公开文档范围，除非当前任务明确选中它们。

## 维护

技能专属参考放在所属技能目录。共享参考只保留三个技能共同使用的契约。
仓库级检查、缓存和发布辅助留在根目录 `scripts/`。
