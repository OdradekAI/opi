# Rust 移植约束与反例

Pi `ef4a1cfcca62`。下表是分析者从可观察行为推出的约束。Rust 端可以改变内部类型、线程和存储布局；验收比较的是同一调用方看到的状态变化、消息、错误和释放顺序。

| 风险族 | 适用性与 Pi 的观察点 | Rust 约束及差分入口 |
|---|---|---|
| P01 缺失与默认 | 适用。旧配置布尔键与新 notices 对象可并存；env 空字符串已是显式覆盖。schema 对 optional null 的处理有独立规则。 | 读入时保留“缺字段、null、false、空串”；对比 `coding.settings.notices`、`settings.install-telemetry.env`、`schema.coercion.optional-null`。 |
| P02 数值 | 适用。p3 端口要求 Number.isInteger 且范围 1..65535。usage.totalTokens=0 时用分量之和；压缩阈值严格大于。 | 精确验证端口的 0、字符串、边界、非整数；同时测试 token 恰等阈值及大 1。`p3.config.port`、`session.compaction.threshold`。2^53 边界与各 usage 字段仍待分 adapter 核查。 |
| P03 文本单位 | 适用。工具 head/tail 按 UTF-8 字节和 LF，单行显示另涉及 UTF-16；终端按 grapheme 及列宽计算。 | 为每种单位分开测试，特别是非 BMP、组合符、emoji、终端转义、尾部空行。`tools.truncate.head-tail`、`coding.tools.text-units`、`tui.width.flag`。 |
| P04 顺序与身份 | 适用。Agent 保持模型给出的工具结果顺序，即使执行完成顺序相反；扩展可保留对对象的旧引用。 | 独立表示请求位置和完成顺序，保留 context 代际；对象键序列化仍须按具体协议核对。`agent.tools.order`、`coding.extensions.session-generation`。 |
| P05 正则 | 适用。prompt-template 的一次 replace 解析位置、slice 和 default，插入的参数可包含字面占位符。 | 用未闭合引号、空参数、参数文本含 $1 构造反例；禁止第二轮替换。`coding.prompt.placeholders`。各用户自定义 regexp 特性待审。 |
| P06 数据边界 | 适用。session 的原始树与模型投影不同；classifier 的失败可能保留 usage/responseId。 | 类型建模需表达部分结果。往返读取历史 fixture 时检查未知字段与当前投影，比较 `coding.session.context-edit`、`ai.classifier.pi-decision`。 |
| P07 启动时序、重入 | 适用。Node 事件发射可同步进入 handler，异步尾段之后完成。NOOP span 仍立即调用业务回调。 | 把同步进入、首次 suspend 和 join 时间分开测试。`extension.bus.reentry`、`telemetry.noop.admission`。 |
| P08 竞争与部分 I/O | 适用。写工具可在 I/O 已提交后返回取消，后继写需等前者的真正 I/O 完成。RPC decoder 跨 chunk 保留未完成 UTF-8。 | 在提交前后各插屏障；测试半个码点、完整行与无 LF 尾片。`coding.tools.mutation-order`、`coding.rpc.framing`。 |
| P09 任务与清理 | 适用。Node worker 的逻辑结束与实际 exit 分开，配额在 worker 退出时归还。p3 主动 idle 先发通知才关闭资源。 | 用独立句柄跟踪结束响应、退出、配额可用与强制清理。`codemode.worker.release`、`p3.worker.idle-close`。 |
| P10 子进程与平台 | 适用。env daemon exit 后后代可能仍持有管道；连接代际使旧句柄失效。Windows 和 Unix 的进程树原语不同。 | 分别等待状态和 I/O，仅停等不等于停子进程；做独立 Win32 与 Unix 平台验收。`env.transport.session`、`p3.supervisor.crash`。 |
| P11 解码、分帧 | 适用。RPC 可交付 EOF 残余，MCP stdio 与 env daemon 使用各自规则。 | 同一 JSON 字节流在每个切分点重放并比较 EOF；二进制协议独立检查长度头与 body。`coding.rpc.framing`、`mcp.stdio.lf`、`env.frame.binary`。 |
| P12 跨语言对象 | 适用。扩展可保留旧 ctx；Chord 对象与引用还具有 principal、generation 和释放条件。 | 传入具有身份和有效期的句柄，比较 reload 期间旧工作是否仍能调用，以及错误类别。`coding.extensions.session-generation`、`chord.reload.cycle`。 |
| P13 扩展宿主 | 适用。with-deps 的 TS 工厂通过 npm 解析 ms，引用宿主 typebox 并注册可执行工具。 | 原文件、相同工作区布局和依赖下测成功与失败。嵌入 QuickJS 的 codemode 不能直接证明 Node 扩展可用。`extension.npm.duration`、`coding.extensions.hello`。 |
| P14 错误与退出 | 适用。agent_end、等待监听器完成、RPC 受理与最终结果属于不同阶段；子进程退出码也是 API。 | 对比精确 envelope、允许的事件偏序、退出码和原始 stderr。`agent.run.settlement`、`coding.rpc.prompt-preflight`、`p3.supervisor.crash`。 |

## 扩展宿主的四种选择

| 候选 | 保留原样 TS 扩展需要证明的能力 | 验证状态 |
|---|---|---|
| Node 为宿主，通过原生模块调用 Rust | Jiti/模块查找沿用 Node；需验证回调重入、借用 buffer 的写窗口、错误对象与 Node 主线程。 | 未实测 |
| Rust 管理独立 Node 子进程 | 宿主能加载原包，但跨进程引用、异常、回调与取消需协议；保留一个对象在 reload 前后的身份。 | 未实测 |
| Rust 内嵌 JS 引擎 | 需逐一提供 TS/ESM/CJS、npm 查找、内置模块、原生 addon 以及与宿主单例共享的语义。 | 未实测 |
| 原生 Rust 扩展 API | 可定义 Rust 插件契约。原版扩展还需桥接宿主，单独编写的等效插件不能通过原文件加载探针。 | 未实测 |

先以同版 hello 与 with-deps 测加载、模块实例和错误，再用带 retained ctx、嵌套异步回调的例子测代际与释放。测量工作负载应包含启动、跨桥调用数量、序列化字节、回调等待、退出时的活动句柄和峰值内存。本次没有产生性能数字或选择唯一架构。


## 一个可直接用于序列化验收的反例

空会话调用 `get_last_assistant_text` 时，标签内文档和 RPC 客户端类型都写作可返回 null。实际实现先返回 undefined，封装到对象后由 JSON.stringify 省略该属性，留下空对象 data。Rust 端若把 Option::None 一律序列化为 null，客户端可由字段是否存在区分出两种行为。该例同时覆盖 SDK 返回类型和标准输出的线协议。[契约与差分输入](conformance.md#casecodingrpcempty-assistant-text)
