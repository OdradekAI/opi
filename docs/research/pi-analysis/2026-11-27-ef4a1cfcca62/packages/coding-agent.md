# coding-agent · 命令行、SDK 与会话

固定版本 `1.6.1`，Pi commit `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。本页源码路径相对 `packages/coding-agent/`。结论来自静态实现与测试预期；逐条差分输入见总报告的契约与案例。同一个包同时承担 CLI 进程、SDK 装配、会话文件、扩展宿主和终端模式，复刻需要把各自可观察的边界保留下来。

## 从入口到第一次请求

| 入口 | 组装和输出 |
|---|---|
| npm bin `pi` | manifest 将入口指向 `dist/bundle/cli.js`。源码 `src/cli.ts:2–6` 调用 setupCli 和 main。显式 rpc、json 优先，再根据 -p、stdin 或 stdout 不为 TTY 选 print，否则 interactive。管道文本会 trim，空输入为 undefined。见 `src/main.ts:85–124`。 |
| `./rpc-entry` | 可直接启动打包后的 RPC 子进程。源码设置进程名、PI_CODING_AGENT、AI_AGENT，抑制 Node warning、配置 HTTP dispatcher，然后把 --mode rpc 加到参数前。见 `src/rpc-entry.ts:1–13`。 |
| 根 SDK `createAgentSession` | 有 cwd 用显式值，其次采用传入 SessionManager 的 cwd，最后采用进程 cwd。未提供 runtime/settings/session manager 时创建相应服务；传入 resourceLoader 时由调用方负责加载。SDK 自建 loader 的 factory 列表默认为空。CLI 注入 llama.cpp、codemode、tool-search、mcp，其中后三项可被替换。项目发现和 CLI 内置工厂是两个独立来源。见 `src/core/sdk.ts:191–212`、`src/core/resource-loader.ts:409–435`、`src/main.ts:605–610,844–860`、`src/extensions/index.ts:1–14`。 |
| SDK 绑定 | `createAgentSession` 返回 session、extensionsResult、可选 modelFallbackMessage。宿主 `bindExtensions` 时安装环境和操作，发 session_start，报告尚未处理的 MCP server 后再 discover 扩展资源。SDK 文档注释里的 `continueSession: true` 示例没有相应的 options 字段或处理分支，恢复需由 SessionManager 选择持久会话。见 `src/core/sdk.ts:48–116,171–187,191–231,455–480`、`src/core/agent-session.ts:3428–3477`。 |

恢复模型时，显式模型优先。已有消息时按分支尝试恢复模型，须能在 runtime 中解析并具备配置的鉴权；否则调用 findInitialModel，并可报告替代模型。虚拟选择由 model_change 记录，assistant 消息记实际应答的物理模型。thinking 先用显式选项。已有消息时，如有 thinking 记录则恢复，否则直接用全局/内建默认并补写；该旧会话分支跳过每模型设置。其他情况下才依次查每模型、全局/内建默认，最后按模型能力裁剪。SDK 将当前投影绑定到 Agent 初始 messages，在每次请求时读取设置并分派给 ModelRuntime.streamSimple。blockImages 在每次模型转换时生效，并合并连续相同占位文本。见 `src/core/sdk.ts:209–294,296–357,403–480`。

## 权限与配置的先后

CLI 先以 projectTrusted=false 读取全局 HTTP 代理；另一个启动设置对象在判定最终运行目录之前参与 sessionDir 选择。优先级是显式参数、环境变量、启动设置。目标会话 cwd 可与启动 cwd 不同，随后才构建运行时 settings、模型和扩展。见 `src/main.ts:637–640,714–738,774–861`。settings manager 在没有显式选项时默认 projectTrusted=true，因此 SDK 裸调与 CLI 的两阶段流程有不同的信任语义。见 `src/core/settings-manager.ts:331–383`、`src/core/sdk.ts:191–206`。

有受保护项目资源时，先以非信任状态发现全局、内联与显式 CLI 扩展，再作决策并重新使用对应设置。显式覆盖立即返回；没有需授权资源时保留已有拒绝，否则默认允许。有此类资源时先问 pre-trust 扩展，再查本地决定，然后用 always/never/ask；ask 缺 UI 或取消为 false。系统提示文件 SYSTEM.md 与 APPEND_SYSTEM.md 仅在项目获信任时选项目项，再回退全局；项目上下文文件由 noContextFiles 单独控制。项目授权影响加载行为，工具的文件能力另由宿主提供。见 `src/core/resource-loader.ts:541–566,686–694,1253–1279`、`src/core/project-trust.ts:48–98`。

1.6.1 将 showCacheMissNotices 拆为 cacheMisses、cacheWarming、compactionCosts、reasoningDrops。迁移只对旧布尔值做四项扩展，新对象里显式键获优先；之后逻辑删除旧键。缺省四项均 false，修改一个键只将该全局子键标记为修改。测试同时检查迁移后保存、项目值不会泄入全局、显式新值优先。见 `CHANGELOG.md:3–22`、`src/core/settings-manager.ts:412–424,1463–1473`、`src/core/settings-defaults.ts:56–61`、`test/settings-manager.test.ts:177–235`。

## JSONL 存储与上下文

SessionManager 在内存保存所有条目、ID 索引和活动 leaf。新会话先产生 header 和将来的文件路径；模型、思考等级和系统设置可一直只存在内存，出现首个 user 或 assistant 消息才用 wx 创建文件并刷入所有在场条目，之后逐项追加。写入异常回滚当前条目的内存索引和 leaf。多行首次写入没有整体文件事务保证，因此实现不能据内存回滚推定磁盘回滚。非空未换行的尾片在载入时经验证 header 后会补 LF，坏 JSON 行会跳过；读取器只保留解析为 JS 真值的条目，故开头的 null、false、0、空字符串也被略过；首个保留值必须是带字符串 id 的 session header。迁移将 v1 线性序列转为 id/parentId 树、v2 hookMessage 改为 custom。见 `src/core/session-manager.ts:286–350,619–675,1069–1112,1172–1235`。

分支定位只是移动 leaf。下一条追加有新 parent，旧树仍可取。在选定路径上，取最新 compaction，把该记录、firstKeptEntryId 起的保留条目和后续记录拼接；保留范围中过去的 system 消息被忽略，已压缩系统状态可来自 checkpoint。只让最新 compaction 贡献摘要。当前范围最晚的 context_edit 可隐藏目标或只替换内容，原始条目和统计仍可读取。测试包含二次压缩仍保留较老条目的反例。见 `src/core/session-manager.ts:390–465,476–585,1597–1647`、`test/session-context-edit.test.ts:36–194`。

自动压缩与手动压缩分别有入口。自动路径先排除已取消的普通检查和早于等于最新压缩时间的消息，对同模型判断上下文溢出或可恢复 length。一次恢复已耗尽时发出 compaction_end 失败；首次可恢复失败先持久隐藏选中 attempt，再压缩，成功后按返回值续轮。成功 stop 超额或超过阈值时压缩且不重做这条已完成回答。投影编辑使旧 usage 不再可靠，相应分支重新估算。见 `src/core/agent-session.ts:3121–3254`。后续需实核手动、自动故障触发后的磁盘与扩展副作用。

## RPC、print 和替换生命周期

RPC 帧只按 LF 分割，CRLF 去末尾一个 CR；使用 UTF-8 StringDecoder 处理字节切分，U+2028/U+2029 可留在 JSON 字符串中。EOF 时非空尾片仍交给回调；解绑移除监听器。RPC 输入每帧单独异步分派，应用应按请求 ID 匹配，并持续排空 stdout 以解除背压。坏 JSON 回 command=parse，扩展 UI 响应则按 id 完结等待项。见 `src/modes/rpc/jsonl.ts:10–55`、`src/modes/rpc/rpc-mode.ts:759–835`、`docs/rpc.md:35–85`。

prompt 先处理本地扩展命令；普通输入经过 input handler，再展开技能、模板。忙时需要 steer/followUp；闲时验证模型和鉴权。RPC 在 preflightResult 回调中回复 handled、queued 或 started，仅预检前失败发该 ID 的失败确认。agent_end 允许重试或补充工作；扩展 agent_before_settle、队列和恢复一并决定是否续跑。agent_settled 的扩展处理早于向公共订阅者广播，在其中发出的 prompt 延后处理。见 `src/modes/rpc/rpc-mode.ts:324–370,409–435`、`src/core/agent-session.ts:1143–1165,2083–2123,2177–2277`、`test/rpc-prompt-response-semantics.test.ts:230–283`。

print text 只打印最后 assistant 的 text 块；遇 length 仍打印文本，但发 stderr 并返回 1，error/aborted 打印原因、返回 1。json 模式先发可用 header，再订阅并绑定扩展，以免错过 session_start 回调产生的事件；注册与 stdout 背压相关的异步订阅并在退出前清理。RPC EOF 直接进入一次性 shutdown，解除订阅，等待 dispose；它不会像扩展请求的 shutdown 那样等待 activeCommands 或 idle。因此读取器交付 EOF 尾片不能保证尾命令得到完整响应。SIGTERM 是跳过 stdout flush 的特例，重复终止信号可强制退出。见 `src/modes/print-mode.ts:45–96,127–181`、`src/modes/rpc/rpc-mode.ts:376–398,729–756,817–835`。

runtime 替换先询问可取消的 before-switch/fork；例如 resume 在拆旧之前先打开目标并验证 cwd，随后等待旧工作 abort、发 shutdown、同步拆 UI、dispose，再创建新 runtime、rebind 及调用 withSession。新工厂失败发生在 teardown 之后，调用方不可假定旧会话仍可继续。退出时额外等待 modelRuntime.settleCredentialWrites，以免刷新凭据后过早退出。测试明确验证拆 UI 时旧 ctx 可读、重新绑定后旧 ctx 抛错。见 `src/core/agent-session-runtime.ts:152–242,245–278,434–443`、`test/agent-session-runtime-events.test.ts:159–207`。

### 已核对的 RPC 分派

`src/modes/rpc/rpc-mode.ts:401–725` 有 33 个命令分支。成功响应仅在 data 不为 undefined 时写该字段；null 有独立含义。未知命令回传原 type 以及错误说明。下表是分派端的行为，内部各服务仍有额外的参数及状态约束。

| 命令族 | 实际分派和边界 |
|---|---|
| prompt、steer、follow_up、abort、clear_queue | 接受、入队和本地拦截用 disposition；abort 等待 session.abort，clear_queue 返回被移除内容。 |
| get_state、get_messages、get_last_assistant_text、get_session_stats | 状态快照包含 sessionId、流/压缩标志、待处理数量；get_messages 取 session.messages。末条文本和统计分别由 session 计算。 |
| set_model、cycle_model、get_available_models、set_thinking_level、cycle_thinking_level、get_available_thinking_levels | 模型限定已知 available snapshot，set_model 用精确 provider/id，缺失返回 Model not found。两个 cycle 在无候选项时都返回 data:null。 |
| set_steering_mode、set_follow_up_mode、compact、set_auto_compaction、set_auto_retry、abort_retry | 设置类命令无成功 data。compact 等待手动压缩结果；abort_retry 请求终止重试。 |
| bash、abort_bash | 先发 user_bash 扩展事件，可直接返回已处理的 BashResult，或提供 operations 替换默认执行；正常执行继承请求 ID。 |
| new_session、switch_session、fork、clone、get_fork_messages、set_session_name | new/switch 转交可否决的 runtime。fork 默认取给定 user 条目前的位置，clone 使用当前 leaf 的 at 位置；空叶的 clone 有专门错误。会话名先 trim，全空失败。 |
| export_html、get_entries、get_tree、get_commands | export_html 返回实际输出路径。get_entries 的 since 为独占游标，未知 ID 报错，返回原始条目含已压缩内容；get_tree 附当前 leaf。commands 按扩展、模板、技能分三批追加，技能名有 skill: 前缀。 |

JSON 和 RPC 共享 toJsonEvent：message_update 只输出 usage 与增量，不发送 SDK 包含的累积 message/partial，toolcall_start 从当前块提取 id 和 toolName。协议写入者保留原 stdout，普通 process.stdout.write 重定向到 stderr；原始输出按 Promise 链串行，三类短暂写错（ENOBUFS/EAGAIN/EWOULDBLOCK）等 10 ms 后重试，其他错误触发退出码 1。进程级原始 drain 与独立的 TUI flushStdout（最多 1 秒）有不同的完成边界。见 `src/modes/json-event.ts:20–61`、`src/core/output-guard.ts:20–107`、`src/utils/flush-stdout.ts:1–22`。

## 扩展与工具的兼容边界

扩展模块加载区分源 TypeScript、打包内嵌和拆包 Node 的 jiti 解析策略。根 pi-ai 兼容视图保留旧 TypeBox 导出。宿主解析 default factory，等待 factory 完成才提交注册；抛错时丢弃本次注册并形成该扩展的加载错误。绑定前有些动作抛未初始化，provider 则可暂存；会话上下文失效时清除追踪的事件订阅。见 `src/core/extensions/loader.ts:52–114,164–245,587–684`。原样加载 `examples/extensions/hello.ts:5–26` 并调用 hello 是针对 TS、模块导出、工具 schema 和结果结构的首个移植探针。其他独立 workspace 的 manifest 仍为 1.5.2，分别依赖 ms、Gondolin、Anthropic SDK，各自需要单独验证包解析与宿主能力。

交互对话框将 blockedKind 交给终端 program status，select/input 默认 question，confirm 通过选择器默认 permission。取消隐藏或前台对话框必须释放组件和 abort listener，并按各自返回类型完成。见 `src/modes/interactive/interactive-mode.ts:2927–3015`、`test/interactive-mode-extension-dialogs.test.ts:136–158`。RPC 的异步 select、confirm、input 请求只携带 title、方法参数和 timeout；blockedKind 没有随这三类请求发出。提前取消不产生请求；超时删除等待项，迟到的响应无效。见 `src/modes/rpc/rpc-mode.ts:95–155,775–789`。

write 与 edit 共享按文件的队列，已存在的别名由 realpath 合并，缺失目标用绝对路径。注册串行保证入队顺序，异文件操作可并发。write 在各次 await 后检查 abort，因此可能已经落盘后才让调用方收到取消失败；同文件下一个操作必须等真正的 I/O 结束。见 `src/core/tools/file-mutation-queue.ts:16–60`、`src/core/tools/write.ts:57–88`、`test/file-mutation-queue.test.ts:176–273`。Rust 的任务取消和锁析构需保留这个顺序。

## Codemode、分类模型和 MCP

Codemode 的 worker 配额跨进程内会话共享，默认 2；等待者按到达顺序获准，等待最多 60 秒并计入脚本 deadline。QuickJS 堆上限 256 MiB；脚本内部分类与图像操作另有并发 4 的限制。预留在真正 worker 退出时归还；启动前取消或超时返回脚本尚未执行的错误。每次运行从活动分支的 codemode-store 自定义记录重建 JS Map；成功且有修改才追加 set/delete，失败脚本保留先前状态，成功返回值单独进入输出。这个提交规则适用于 store，本地工具的外部副作用需独立跟踪。见 `src/extensions/codemode/execute.ts:47–112,292–303,554–638`、`test/suite/agent-session-codemode.test.ts:690–730`。

`models.classify` 以 provider 与 id 在 classifier 注册表重新解析，检查 context，交给 ModelRuntime，计入 nested call、usage/cost，再把 provider 结果原样返回，因此 provider 给出的 responseId 可到达脚本。注册的 chat/image 同名选择不能移作 classifier，脚本收到不同错误；runtime 捕获 provider/鉴权/输入失败后转换为 classifier 结果。见 `src/extensions/codemode/execute.ts:760–835`、`src/core/model-runtime.ts:850–865`。发行日志提到 GitHub Copilot、Radius、OpenRouter，打通通用返回路径不足以验证每种 provider 实际发送的字节和价格。

MCP 在配置存在时加载客户端，getClient 复用打开中的 Promise；有 tools capability 才请求 tools/list，资源清单按需读取。传输断开清空 client，下一请求重连。建连时 HTTP 临时错误（含部分 TypeError）允许在 250、1000 ms 后再尝试；stdio 建连没有这组延迟。已连接的只读操作只对临时 McpHttpError 重发一次，普通工具调用直接报告该错误。明确 session expired 可用新会话重放一次，旧 client 脱离当前指针以允许其他在途请求自行恢复。401 的处理还取决于是否配置鉴权。关闭同时等待正在打开的 transport、当前 client 和凭据刷新写入。见 `src/extensions/mcp/runtime.ts:50–89,239–325,342–455`、`test/mcp-extension.test.ts:518–529,689–722`。

Bash 的结构化输出按自己的字节上限判断 truncated，再决定是否返回 full_output_path 或 full_output_error；工具 details 使用 fullOutputPath/fullOutputError，用户 bash 的截断说明优先显示可用文件路径，再显示保存错误。非零退出码保留结构化数据同时标记 isError。见 `src/core/tools/bash.ts:428–468`、`src/core/messages.ts:102–107`。

## 在线文档与 1.6.1 的三个差异

| 产品表面 | 按固定源码复刻 |
|---|---|
| CLI 配置目录 | 2026-11-27 获取的官网 CLI 参考将 `--agent-dir` 列为覆盖 `PI_CODING_AGENT_DIR` 的开关；固定版的产品 parser 将其纳入 unknownFlags，可由扩展认领。未注册时，正常启动在服务解析选项后给出未知参数错误。基准版本的配置目录来自非空环境变量或用户目录。仓库中另有性能分析脚本接受同名参数，由脚本为子进程设环境变量。证据为 `src/config.ts:609–635`、`src/cli/args.ts:249–270`、`src/core/agent-session-services.ts:99–125`、`src/main.ts:953–1005` 及仓库根 `scripts/profile-coding-agent-node.mjs:37,167`。[官网 CLI 的 Sessions 小节](https://docs.pi.dev/latest/cli#sessions) |
| 终端状态与恢复 | 固定版 TUI 的状态报告在 run、compaction、dialog、settled 时经 reporter→terminal 输出 OSC 7501。最新 docs 新增基于 OSC 7577 的终端重启恢复和 resume command；在本 tag 的 coding-agent/tui 自带源码、测试、公开 docs 以及入口中未定位该协议的生产者或 token 接线。外部扩展可自行写终端，不能据此推断内置支持。证据为 `src/modes/interactive/program-status-reporter.ts:40–114`、`docs/terminal-setup.md:223–235`、根 `packages/tui/src/program-status.ts:22–53`。[官网终端配置](https://docs.pi.dev/latest/terminal-setup#program-resume) |
| 安装遥测与 analytics | 此次官网 Settings 的 Updates and warnings 表列 enableAnalytics；环境变量表未列 PI_TELEMETRY。固定版的 `enableInstallTelemetry=true` 控制在首次安装/更新时发起的版本上报及部分 provider 归属头。在有已有消息的会话跳过 changelog 上报；PI_OFFLINE 非空跳过上报；请求用 5 秒 timeout 并吞掉失败。任意已定义 PI_TELEMETRY 值都覆盖设置，仅 1、true、yes（后两者忽略大小写）开启。关闭 attribution 后仍保留 detailed UA/version；独立更新查询受 PI_SKIP_VERSION_CHECK 控制。enableAnalytics 默认 false，首次设 true 时生成全局 trackingId。证据为 `src/core/telemetry.ts:3–13`、`src/core/client-identity.ts:10–16`、`src/core/settings-manager.ts:1067–1094`、`src/modes/interactive/interactive-mode.ts:1421–1450,1520–1536`、`src/utils/version-check.ts:97–108`。[官网设置](https://docs.pi.dev/latest/settings#updates-and-warnings)、[官网环境变量](https://docs.pi.dev/latest/environment-variables) |

## 工具文本、嵌套结果与系统提示

truncateHead 与 truncateTail 分别保留头尾，默认 2,000 行或 51,200 个 UTF-8 字节。首行本身太长时头部生成空内容及标志。尾部可保留最后一个超长行的完整 UTF-8 后缀。grep 的单行限制按 UTF-16 代码单元计，切点在一对代理项间时略去整个字符。嵌套工具的摘要另有 256 个调用、每项参数 8 KiB、合计参数 32 KiB 三个限制，截掉的参数按 JSON 编码的 UTF-8 长度计数；调用被排除出摘要时，实际 usage 仍由父结果累计。最终按模型归集费用时，assistant 的 responseModel 优先，独立 usage 记相应物理模型，带有用量的工具与摘要合为 Tools/summaries。见 `src/core/tools/truncate.ts:11–13,82–122,197–221,256–303`、`src/core/nested-tool-calls.ts:26–100,187–249`、`src/core/usage-totals.ts:63–98`。

模板只在完整的以 / 开头的命令名匹配时展开，对参数值不递归替换。显式空引号占一个参数位置；未闭合引号按字面处理。正常系统提示使用有序 sections；customPrompt 替换默认开场与工具说明，仍可带附录、项目上下文、技能、cwd。forceSystemPrompt 明确给值（包括空字符串）时取代整条提示。分段 diff 用 null 表示删除，属性缺失表示没有对应更新。见 `src/core/prompt-templates.ts:25–123,325–340`、`src/core/system-prompt.ts:128–203,216–227`。

## 范围与后续取证

本页固定以上调用链并按机器证据列出具体范围。资源包解析与构建安装、模型注册、全部设置/主题 schema、codemode/MCP 其余适配、HTML 导出、分享、平台进程树、交互组件、各语言示例及各 RPC 命令的端到端案例仍须逐文件核对。1.6.1 发布日志还列出 decision model responseId、完整输出失败原因与 provider HTTP 重试事件，不能单凭日志判定每条 adapter 的行为。后续先从上述 provider 的请求编码、计费以及输出故障案例向上追，随后使用 coverage 中其余 pending 行继续。以上案例均未执行。


## 文档和实际协议的差异

`get_last_assistant_text` 在无助手文本时，经 JSONL 编码得到 `data:{}`。`fork` 在默认 before 模式下允许使用非活动分支上的用户消息 ID。调用方要分别校验返回字段的存在性，以及从哪一个节点重建祖先链。[无文本 RPC](../behavior-contracts.md#codingrpcempty-assistant-text) · [跨分支 fork](../behavior-contracts.md#codingsessionfork-other-branch) · [官网与标签逐页复核](../official-docs-audit.md)
