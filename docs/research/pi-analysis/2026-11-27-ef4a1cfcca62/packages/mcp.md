# MCP 客户端与 Pi 连接恢复

快照 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。本页区分协议客户端、传输和 coding-agent 扩展的职责。所引测试均为静态预期。

## 一次请求的生命周期

`packages/mcp/src/client.ts:205–250` 的 `McpClient.connect` 只接受 idle 实例。它先登记传输监听器，再 start 和 initialize，验证服务端版本及返回字段，保存能力和说明、通知传输使用协商版本，等待 initialized 通知发送后才进入 connected。初始化失败走 close。协议客户端的默认请求超时是 30 秒；扩展连接的配置单位是秒，默认 60 秒，传入请求前换算成毫秒。两个默认值属于不同入口。

`McpClient.requestInternal`（同文件 397–445）先登记递增 ID、计时器和 abort 监听，再 send。提供 onProgress 时将 ID 同时写入 `_meta.progressToken`。合法 token 的进度通知会重新计时；请求完成后解除计时器和监听器，abort 发送控制器以阻止尚未派发的传输重试。取消普通请求还异步发送 cancelled 通知，initialize 被排除。传输报错只交给错误监听器，连接关闭才拒绝所有待决请求，并将服务端入站调用的 signal 置为 aborted。晚到的未知 ID 响应进入错误监听器。见同文件 482–491、526–584、598–612，及 `test/client.test.ts:185–207,293–302`。

## 两层重试与输入容差

| 触发点 | 行为 | 证据 |
|---|---|---|
| 已有 HTTP 会话收到 404 | 传输产生 McpSessionExpiredError。Pi 首次请求失败时解除旧客户端引用，在新会话重试一次。工具调用和资源读取均走这条路径；并发打开共享同一 promise。 | `packages/mcp/src/transports/streamable-http.ts:396–407`、`packages/coding-agent/src/extensions/mcp/runtime.ts:239–302`、`packages/coding-agent/test/mcp-extension.test.ts:518–529` |
| 普通请求返回 408、429 或 ≥500 且非 501 | Pi 仅对 readOnly 的 McpHttpError 在第一次失败时等 250 ms 再试，普通工具调用直接抛出。连接阶段、传输 SSE 恢复另有重试规则。 | 同一 `runtime.ts:50–76,248–302`，`mcp-extension.test.ts:689` |
| 针对单请求的 SSE 流先于响应中断 | 有事件 ID、有剩余次数且满足错误分类时用 GET 与 Last-Event-ID 恢复。无法恢复时合成带原请求 ID 的 JSON-RPC 错误。独立服务端 GET 流遇 405 结束。 | `packages/mcp/src/transports/streamable-http.ts:440–483,485–549` |
| HTTP 401 或带 insufficient_scope 的 403 | 如配置了恢复回调，最多调用一次，然后重新取得头。每次真正发请求前检查发送 signal；已发出的请求由传输层 controller 控制。关闭时可使用最近 token best-effort DELETE，限时一秒。 | 同文件 197–206、330–395 |
| 工具结果缺 content 或含非对象 structuredContent | 缺 content 补空数组，显式非数组 content 拒绝，structuredContent 可为 null、数值、数组等。 | `packages/mcp/src/client.ts:145–154`，`packages/mcp/test/client.test.ts:274–290` |
| 资源/模板分页 | 全量 API 按页追加，空串或 null 游标视作结束。重复游标、超过 1,000 页均失败；资源缺 name 取 uri，模板缺 name 取 uriTemplate。单页 API 保留后续游标。 | `packages/mcp/src/client.ts:39–40,94–129,297–336,342–377` |

## stdio 与移植边界

`JsonRpcLineReader` 按 LF 字节拆帧，分段缓存以复制形式持有。整行超过上限报错，随后继续读取；非空 EOF 尾片报错后丢弃。整帧才转 UTF-8，去掉尾 CR，空白帧忽略。stderr 是独立的默认 64 KiB 字节尾缓冲，逐 chunk 的 stderr 回调另行解码。默认 stdout 每帧 16 MiB。Rust 驱动应分别比较 stdout 消息、错误和 stderr，切分点覆盖非 BMP 字符的每个字节。见 `packages/mcp/src/transports/lines.ts:19–97`、`transports/transport.ts:3`、`test/lines.test.ts:25–74`。

根入口、oauth 与 testing 子入口在包 manifest 中独立导出，stdio 依赖 cross-spawn。OAuth 发现、注册、回环连接、凭证存储的逐字段行为，HTTP SSE 内部逐行解析以及传输层进程树清理仍需按 coverage 明细继续复核。

## 授权刷新何时共用

连接的 auth provider 在 token 剩余有效期不超过 30 秒且有 refresh token 时尝试更新；预刷新失败后重读持久状态，以保存值继续请求，由实际响应决定后续。每个 provider 实例以一个 Promise 合并刷新，底层 store 持有刷新锁。在锁内再读持久 token，如另一个客户端已轮换则结束，无需重复消费旧 refresh token。收到要求扩大 scope 的 challenge 会抛出需要重新授权的错误，交互授权由宿主发起。settled 会等在途刷新结果，避免退出时丢弃已经发生的凭证轮换。实现与测试见 `packages/mcp/src/oauth/auth-provider.ts:23–43,57–97,101–129` 和 `packages/mcp/test/auth-provider.test.ts:47–79`。
