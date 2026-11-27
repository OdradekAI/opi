# 对 coding-agent 章节的交叉复核

复核对象为提交 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe` 的 coding-agent 章节。由负责 ai/agent/durable 等运行时包的审读者独立读取固定源码；测试仅静态阅读。

| 核查项 | 源码与结论 |
|---|---|
| CLI、SDK 启动 | `packages/coding-agent/src/main.ts:85–120,605–610,844–860`、`src/core/sdk.ts:191–212`、`src/core/resource-loader.ts:409–435`。CLI 先放入内置工厂再加可选工厂。SDK 自建 loader 无工厂参数并负责 reload，调用者自己的 loader 已被假定就绪。SDK 的 continueSession 示例在当版 options 没有对应实现。 |
| 设置迁移 | `src/core/settings-manager.ts:412–424,1463–1473`、`src/core/settings-defaults.ts:56–61`、`test/settings-manager.test.ts:177–234`。旧布尔值先铺四键，现有对象再覆盖，最终删除旧键。内存迁移和下一次设置保存为不同观察点。 |
| Thinking 选择 | 原稿把会话、显式值及每模型设置并排列出，容易误读优先级。明确 options.thinkingLevel 最高；恢复有消息但无 thinking_level_change 的旧会话直接采用全局或内建值，该分支跳过每模型设置。见 `src/core/sdk.ts:253–271`。已反馈撰写者修订。 |
| JSONL 加载 | `src/core/session-manager.ts:619–673` 对每行执行 JSON.parse，然后只收集 truthy 结果。原稿“首个成功解析的 JSON 必须是 header”范围过宽；前置 null、false、0 或空串值均被跳过。首次刷盘为 wx 打开后逐项写，内存回滚不能撤销可能的磁盘前缀。见 `src/core/session-manager.ts:1172–1225`。已反馈撰写者。 |
| RPC EOF | `src/modes/rpc/jsonl.ts:21–55` 交付末尾非空片段；`src/modes/rpc/rpc-mode.ts:731–756,817–829` 在 EOF 直接走 shutdown，解除订阅后 await dispose。扩展主动请求退出才需先检查 activeCommands 与 idle。分帧器成功交付命令和最终响应可达是两个不同观察点。已反馈撰写者补充。 |
| 范围 | 复核涉及 CLI/SDK 启动、旧设置和会话格式、输出及退出，未使用静态复核推断 provider 或平台行为已经执行验证。 |
