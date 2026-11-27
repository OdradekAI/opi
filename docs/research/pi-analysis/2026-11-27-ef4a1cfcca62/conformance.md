# 差分验收设计

原版 oracle 为 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe` 对应的本地字节树 `422ea00d25158df755e7b135be9dbac55a40311757d684db638d0b7c5b1ba9f6`。本表给出可执行的输入和观察点。Pi 原版录制与 Rust 比较均尚未执行。跨语言对象身份用同一次运行中的相等关系表示。

## case.agent.proxy.eof

取 proxy.test.ts 的无换行终帧和缺终帧两个响应，包含多字节 UTF-8 文本。

对同一响应改变读取边界；分别保留或去掉最后一个终止事件。

**预期**　完整尾帧正常收尾；无终帧时 result() 返回 stopReason=error 和固定连接关闭说明。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#agentproxyeof)。

## case.agent.run.settlement

假流返回一个 done；第一个 agent_end 监听器等待栅栏，第二个追加日志。

阻塞第一个监听器时调用 waitForIdle 并提交第二个 prompt；观察后释放栅栏。

**预期**　第二个 prompt 拒绝，idle 等待；第二个监听器执行后 idle 才兑现，isStreaming=false。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#agentrunsettlement)。

## case.agent.tools.hook-arguments

echo 的 schema 要求 value 为 string，模型发送 {value:'hello'}；beforeToolCall 将 args.value 改成数字 123。

捕获 execute 实参并消费至 agent_end。

**预期**　实际执行一次，参数值为 number 123。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#agenttoolshook-arguments)。

## case.agent.tools.order

令假模型同一批返回 A、B，各工具用两个独立 Promise 压住。

两个 execute 都进入后先释放 B，再释放 A；记录 end 及 result 消息。

**预期**　tool_execution_end[B,A]；两个 toolResult 的 message_end 顺序 [A,B]，都在两工具的执行结束之后。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#agenttoolsorder)。

## case.agent.tools.truncated

假模型先返回 stopReason=length，含两个参数合法的只读计数工具 A、B；第二轮返回普通文本。

记录 execute 次数、执行事件、工具结果和下一次模型请求。

**预期**　执行次数为 0；A、B 各产生 start/end 与一个 isError=true 的工具结果；下一次请求可见两个结果。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#agenttoolstruncated)。

## case.ai.adapters.anthropic-prefer

lookup(prefer) 与 named(require) 同时声明；session=s；首请求回 400 invalid_request_error / The compiled grammar is too large，后续回正常 SSE。

记录初次和二次尝试。再调用同 session、other session；对照首 HTTP 回应前触发 AbortSignal 及首响应为 200 后报同文 SSE error。

**预期**　严格标记矩阵 [true,true]→[省略,true]→[省略,true]→[true,true]。只在实际降级时有 anthropic_strict_tools_fallback。取消只发一次并 aborted；SSE error 只发一次，最终 error。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersanthropic-prefer)。

## case.ai.adapters.anthropic-replay

三份成功历史：thinking='work',signature=' '；thinking='',signature='signed'；redacted=true,signature='opaque'。

同模型分别以 allowEmptySignature false/true 捕获下一轮 messages；切换模型后重复。

**预期**　默认非空 work 回放为 text；开关启用后回放为 thinking 且 signature=''。signed 的空块保留；redacted 回放 opaque data。模型三元组不匹配时上述 thinking 块全部去掉。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersanthropic-replay)。

## case.ai.adapters.billed-total

以 catalog 各组成金额合计 1 构造 usage，分别注入 non-BYOK 报 0、BYOK 报 0.1+upstream 0.9、BYOK 仅报 0.1 且无详情。

在 OpenRouter 命中的 Chat/Anthropic 流交付 usage，核对 totalFromProvider 及各成本组成。

**预期**　三者总额为 0、1、1，来源标志依次 true、true、false。覆盖只写 total 与来源标志。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersbilled-total)。

## case.ai.adapters.chat-eof

mock 单帧 content='complete answer', finish_reason=null，然后 EOF；另一份有工具块后 EOF。

对 supportsFinishReason=true/false 分别消费；另输入 finish_reason=content_filter。

**预期**　要求 finish_reason 时返回 error 和 Stream ended without finish_reason；关闭要求后，文本得到 stop，有调用得到 toolUse。content_filter 有 rawStopReason 与 provider error。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadapterschat-eof)。

## case.ai.adapters.chat-history

历史 A 为 thinkingSignature JSON 数组附 encrypted detail；B 只保留某 toolCall.thoughtSignature 的同一旧格式 encrypted detail 对象。

对同模型两份历史分别构造下一轮 Chat Completions 请求，捕获 assistant。

**预期**　两者均发同一 reasoning_details 数组；与 choices.delta 同时出现的普通 reasoning 字段优先级为 reasoning_content、reasoning、reasoning_text，正常思考先于同一 delta 的可见文本。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadapterschat-history)。

## case.ai.adapters.google-eof

两端 fake fetch 依次给 0 个 chunk、只有 promptFeedback(PROHIBITED_CONTENT)、CONTINUATION+continuationToken、一个文本块后 AbortSignal。

每种输入均读取最终事件、原始原因、错误消息和请求次数。

**预期**　空流为 error，含 0 chunks；单独反馈为 prompt blocked 以及原因。CONTINUATION 只请求一次，length，rawStopReason=CONTINUATION。观察到 signal 的错误终态为 aborted。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersgoogle-eof)。

## case.ai.adapters.google-mode

同一 require 工具、模型 gemini-3.1-pro-preview、gemini-2.5-pro 及别名 argon-latest+supportsStrictMode=true；工具参数为对象。

分别运行两适配器的 payload 捕获；对支持 strict 的输入改变 toolChoice 为 auto、any、none。

**预期**　3.x 与开启覆盖的别名支持 VALIDATED，显式 any/none 改用 ANY/NONE。2.5 未覆盖时 require 失败；不传工具时不发 tools/toolConfig。工具声明使用 parametersJsonSchema，无逐工具 strict 字段。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersgoogle-mode)。

## case.ai.adapters.google-replay

Gemini 3 成功历史里工具 a 带 'AAAAAAAAAAAAAAAAAAAAAA=='、工具 b 无签名、空文本/空思考携同样有效签名；对照非 base64 及跨模型消息。

对两个适配器转换历史，在 model turn 的 parts 中按调用逐项核对。

**预期**　签名只在来源及校验均通过的 part 上出现，无签名工具原样回送，空且带有效签名的块保留；跨模型清除签名。Gemini 3 带调用 id。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersgoogle-replay)。

## case.ai.adapters.google-tool-parts

给 GenAI 与 Vertex 两个 functionCall parts 同 id='x'、名 'read'、参数分别 {n:1}/{n:2}，candidate.finishReason='STOP'；对照第二个缺 id。

捕获事件、最终 output 的两个调用，按 first occurrence 为生成时间/计数分配占位符。

**预期**　第一个调用保留 x，第二个为不同的本地 id。各自一组 start→delta(JSON.stringify(args))→end；整个响应 rawStopReason='STOP', stopReason='toolUse'。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersgoogle-tool-parts)。

## case.ai.adapters.responses-replay

同模型成功历史含 function read(call_1|fc_1)、custom codemode(call_2|ctc_2)；reasoning rs_a 的 output_item.done 缺 encrypted_content，response.completed 给 cipher；对照 done 已给 first。

消费流保存 assistant，再以相同模型串行提交下一请求；重放工具集合支持 codemode grammar。

**预期**　传回整份 type:reasoning item，加密值为 cipher（已给 first 则为 first）。两个调用均为 status=completed、call_id=call_1/call_2，项 id=fc_1/ctc_2。grammar 为 input 字符串，function 为字符串化 arguments。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersresponses-replay)。

## case.ai.adapters.responses-terminal

mock SSE 添加 read(call_1|fc_1)，发参数 delta 后直接 response.completed；另喂只有 output_text.delta 的 EOF 及 incomplete(max_output_tokens/content_filter)。

按 wire 顺序送入 stream，等待 .result()，记录最终事件和 rawStopReason。

**预期**　缺 output_item.done 的 toolUse 返回 error 与 call id；普通 EOF 返回缺 terminal 的 error。incomplete.max_output_tokens 映射 length，incomplete.content_filter 映射 error 并保留原始原因。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersresponses-terminal)。

## case.ai.adapters.usage-anthropic

采用同 tag 的 claude-opus-4-8 固定价格，message_start 写缓存 1M，5m=600k/1h=400k，message_delta 没有输入用量。对照去掉 TTL 细分。

回放成功 SSE，比较 cacheWrite、cacheWrite1h、cost.cacheWrite；另在 message_start 后中断并带 abort 信号。

**预期**　两种情况下 cacheWrite 都是 1M；有细分的 cost.cacheWrite 7.75，否则为 6.25；缺值 delta 保留初值，已消费 message_start 后的 abort 保留初始 usage 与 responseId 并结束为 aborted。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersusage-anthropic)。

## case.ai.adapters.usage-google

对各自的 fake generateContentStream 注入 STOP，usageMetadata: promptTokenCount=20,cachedContentTokenCount=7,candidatesTokenCount=5,thoughtsTokenCount=3,totalTokenCount=29。

分别执行转换和本地估价；以每百万 input/output/cacheRead/cacheWrite 全 1 为 fixture 费率。

**预期**　input=13,output=8,reasoning=3,cacheRead=7,cacheWrite=0,totalTokens=29。按组成估算成本为 28/1M，按容差比较；Google 不校正人为不一致的 totalTokenCount。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersusage-google)。

## case.ai.adapters.usage-openai

两种 API 分别 mock 对应格式：prompt/input=100，completion/output=5，cached=50，cache_write=30，reasoning=2；provider total 人为置 999。

Chat 先以 chunk.usage，再以仅 choice.usage；Responses 送 completed 终态。记录内部 usage。

**预期**　共同 input=20,output=5,cacheRead=50,cacheWrite=30,reasoning=2。Chat totalTokens=105，Responses totalTokens=999；原生 total 缺失时后者为 0。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadaptersusage-openai)。

## case.ai.adapters.wire-strict

函数 check，参数 {s:string}；分别传默认、prefer、require 和 grammar(Lark，唯一必填字符串 s)；切换 supportsStrictMode、supportsOpenAIGrammarTools。

在两种适配器用 onPayload 收集最终工具声明；对 require+unsupported 记录结果与请求次数。

**预期**　支持 strict 时默认 false、prefer true。禁用支持时 prefer 省略 strict，require 在发请求前失败。Responses 函数字段平铺，Chat 放在 function 内；启用 grammar 时 Responses 格式平铺，Chat 为 custom.format.grammar；关闭 grammar 能力时按普通函数处理。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiadapterswire-strict)。

## case.ai.classifier.openai-decision

假 fetch 恒返 504；配置 maxRetries=2，输入 state={v:1}, questions={ok:{type:'bool',instructions:'choose',criteria:{true:'ok',false:'no'}}}。 传入 apiKey='test'。

调用 openai-decisions，记录次数、请求体、onResponse 与结果。

**预期**　只有一次 POST，input 是 state 的 JSON 字符串；问题为 predicate，instructions 包含两项含义；onResponse 收到 504 后结果为 error。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiclassifieropenai-decision)。

## case.ai.classifier.pi-decision

仅传入原测试的 questions.approved 与原 state，指定 apiKey='test'、本地假 fetch；先返回 responseId='r1', usage={input:3,output:1}, answers={approved:{type:'bool',probability:1.1}}。

通过注入 fetch 返回 200；再把 probability 改为 1 并重复。

**预期**　首个结果 stopReason=error、answers={}、responseId=r1 且保留 usage；第二个 stopReason=stop 并返回概率 1。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#aiclassifierpi-decision)。

## case.build.catalog.hydrate

在临时副本预置旧数据；以固定 pin 的目录作为输入。反例删除必需 provider 或用空数组替换。

正常输入先 validateOnly，再两次实际生成并比较摘要；对错误输入捕获错误并比较原目录。

**预期**　相同输入生成同一组数据字节；校验模式保留原目录。缺 provider 或空清单在替换前失败，旧数据可见。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#buildcataloghydrate)。

## case.build.release.selection

构造 ai、tui、private evals、无 manifest 的 notes、ai/binaries/darwin-arm64/package.json。

执行发布选择函数，比较目录、包名和版本。

**预期**　返回 ai、tui 两项，顺序固定；嵌套 manifest 不得产生重复发布项。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#buildreleaseselection)。

## case.chord.reload.cycle

采用 reload-cycle.test.ts 首例 v1 provider、工作屏障、v2 raised provider 与 fresh 对象。

启动 v1 工作，等待已到屏障 reload 到 v2 后释放屏障 记录错误及是否走满 drain 超时

**预期**　错误 code=unavailable、reason=reload_cycle，message 含 app.f(fresh) → app.p；在 drain 上界前完成。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#chordreloadcycle)。

## case.chord.store.batch

用 apply-batch.test.ts 的 everyKind() 与 commits() 获取 outbox。构造 [all[0],all[2]] 以及另一副本中 updateWhere.count 加 1 的序列。

分别送入独立空副本 读取 lastSeq，再发完整正确批次

**预期**　两副本错误后 lastSeq=0；跳序的副本随后可完整应用，行数不符的副本拒绝完整批次（invalid/args）。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#chordstorebatch)。

## case.codemode.branch.store

空分支先执行 store("x",1); return 1，再执行 store("x",2); text("before"); throw Error("failed")，随后执行 return load("x")。

每次执行后读取会话自定义条目与工具输出 复用同一活动分支执行读取脚本

**预期**　只有成功写 x=1 的脚本追加该键差量。失败脚本保留 before 及错误输出。最后读得 1。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodebranchstore)。

## case.codemode.declaration.char-budget

对象只有可选整数属性 n，minimum 为 1；预算分别为 20 和 10。

用两个预算调用 schemaToType

**预期**　分别返回 { n?: number; } 和 unknown。

**比较**　`exact-bytes`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodedeclarationchar-budget)。

## case.codemode.image.mime-signature

data:image/png;base64,UklGRgAAAABXRUJQ，内容是 WebP 签名。

调用 image 并读取输出记录

**预期**　输出为 type=image,data=UklGRgAAAABXRUJQ,mimeType=image/webp。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodeimagemime-signature)。

## case.codemode.inline.interrupt-budget

inline backend；interruptBudget=1000、timeoutMs=Infinity；原有 portable 套件中指令与 promise jobs 两个计算夹具。

分别执行原套件的两种计算夹具 检查结果与错误文本；另用 tick 工具的分段 fixture 检查跨调用累计

**预期**　前两种返回 ok=false、kind=timeout，消息指出 interrupt budget of 1000；分段 fixture 在多于一次 tick 后同类失败。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodeinlineinterrupt-budget)。

## case.codemode.options.first-line

第一行 // @options: {"max_output_tokens":0,"timeout_ms":1500}，CRLF 后跟 text(1)；另给 timeout_ms=0 及第二行 options 两种反例。

分别调用解析入口，保留 code 与 error

**预期**　正常 code 是以 LF 开头的 text(1)，两个数值均保留；零超时与第二行 directive 各自被拒绝，后者给出第 2 行。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodeoptionsfirst-line)。

## case.codemode.remote.output-batch

recordingRemote；脚本依次输出整数 0 至 4999 后返回字符串 ok。

收集 execute 的输出，并统计 exchange 次数

**预期**　结果 ok=true,value=ok；5000 条记录，最后一条为 console=true 的文本 4999；exchange 次数不超过 6。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemoderemoteoutput-batch)。

## case.codemode.remote.silent-rpc

remote stub 的 execute 直接返回已完成 Promise，脚本为 return 1。

创建 RemoteCodemodeSandbox 执行脚本，等候 result

**预期**　ok=false、kind=sandbox、message=Remote sandbox returned before the script settled。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemoderemotesilent-rpc)。

## case.codemode.replay.order

复用 deterministic.test.ts 的双 wait(a,b) 及 Promise.all 脚本，固定开始时间与种子。

等两个调用与首个 idle 先给 a 送 seq=2，再给 b 送 seq=1 记录脚本输出和 idle 序列

**预期**　返回数组 ["b","a"]；可观察 idle 为 [[0,2],[1,2]]。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodereplayorder)。

## case.codemode.store.snapshot-copy

初始 obj={a:1}；读取后把副本 a 改 2，将 kept={b:1} 写入，再把原对象 b 改 2。

读取 obj 和 kept 的字段并检查 storeWrites

**预期**　两次读取字段均为 1；成功的 storeWrites.set 仅有 kept:{b:1}，delete 为空数组。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodestoresnapshot-copy)。

## case.codemode.worker.release

text("partial"); await tools.hang()；hang 记录 signal 后挂起，暂挂 worker 的终止完成事件。

确认挂起工具已启动 取消执行并收集结果 向旧 worker 注入晚到的 done，再触发 exit

**预期**　退出前结果已是 ok:false、kind:aborted；保留 partial 输出和 cancelled 调用，工具信号被取消；late done 不改变结果，worker release 仅随 exit 发生。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codemodeworkerrelease)。

## case.coding.cli.print-result

用受控 session 提供最终 assistant，依序 text='a'、thinking='b'、text='c'，stopReason=length。

以 print 模式完成一次 prompt，分开采集 stdout/stderr 与状态码。 切换 stopReason=aborted，errorMessage='cancelled' 后复测。

**预期**　length 时 stdout 为 a\nc\n，stderr 含截断原因，退出码 1；aborted 时 stderr 含 cancelled，不输出这两个 text 块，退出码 1。两者均等待宿主 dispose 与 stdout flush。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingcliprint-result)。

## case.coding.cli.sdk-resources

隔离 agentDir、无扩展的临时目录 X，其中 .pi/settings.json 设 notices.cacheMisses=true；用 SessionManager.inMemory(X) 和可控模型。

仅向 createAgentSession 提供上述 manager、agentDir、模型。检查 sessionManager 身份、cwd、settings 和已加载的 CLI 命名内置扩展。 对比显式装入 builtInExtensions 的资源加载器，避免共享受测目录以外的全局扩展。

**预期**　裸 SDK 保留传入的内存 manager，基于 X 取设置和 cwd，四个 CLI 工厂不会由默认 loader 自动出现。显式装配的工厂可按对应配置和替换规则参与装载。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingclisdk-resources)。

## case.coding.commands.discovery

使用一个含内置 /model、额外扩展命令 x、同名扩展 model、模板 p 和 skill s 的 TUI fixture，禁用和启用 skill 命令各一次。

取得四组候选；检查 /model、/x、/p、/skill:s 来源与出现次数。

**预期**　内置 model 仅出现一次。x 和 p 均出现；启用时额外出现 skill:s。模板/扩展/技能在基础列表的次序由 createBaseAutocompleteProvider 的入参决定；具体搜索排序由查询词决定。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingcommandsdiscovery)。

## case.coding.config.agent-directory

隔离目录 A、B，设 PI_CODING_AGENT_DIR 为 A，普通启动参数 --agent-dir B，扩展注册列表为空。

分别调用 getAgentDir()、parseArgs，再将 unknownFlags 交给没有注册该 flag 的服务选项流程。

**预期**　getAgentDir() 为 A 的规范路径；parser 得到 unknownFlags['agent-dir']='B'，服务报告 Unknown option: --agent-dir。flag 不改变 A。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingconfigagent-directory)。

## case.coding.context.worktree

在临时主仓和其内部 linked worktree 的根各放 AGENTS.md，内容不同；在 worktree/src 调用加载器，agentDir 单设，其他祖先无指令。

读取上下文序列；再移除 worktree 的 context 重试。

**预期**　首轮只得到 worktree 版本；次轮恢复主仓版本。其他无关祖先仍可贡献各自指令。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingcontextworktree)。

## case.coding.extensions.hello

从固定包直接复用 examples/extensions/hello.ts，准备工具输入 {name:'Lin'}。

在绑定宿主中加载未修改扩展；查找 hello 并按其声明执行一次，记录最终结果。

**预期**　注册的工具名 hello，名称参数为字符串；返回 content=[{type:'text',text:'Hello, Lin!'}] 与 details={greeted:'Lin'}。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingextensionshello)。

## case.coding.extensions.replaceable

在隔离资源目录中分别装配两个可替换、都注册 /x 的扩展；再加入一个普通扩展注册相同命令。

reload 后从 getExtensions() 读取路径序列。额外以普通扩展只注册名为 x 的工具作对照。

**预期**　只有两个可替换扩展时两者均保留；普通扩展注册 /x 时它们都被排除。普通扩展只注册工具 x 时不同类别互不覆盖。比较加载列表，后续 runner 如何选择同名 handler 属另一观察点。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingextensionsreplaceable)。

## case.coding.extensions.session-generation

两套隔离会话；扩展持有旧 ctx；记录 session_before_switch/session_shutdown、beforeSessionInvalidate、rebindSession、withSession。

第一次 before_switch 返回 cancel=true，再取消该拦截执行合法切换。 在 beforeSessionInvalidate 和切换完成后读取旧 ctx.cwd，在 withSession 读取新 ctx.cwd。

**预期**　首次流程只触发 before_switch，目标维持原会话。成功流程先 shutdown，再 beforeSessionInvalidate，再 rebind、withSession；在同步拆卸阶段可读旧 cwd，切换后旧 ctx 访问抛 stale 错误，新 ctx 可用。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingextensionssession-generation)。

## case.coding.prompt.placeholders

模板 t 的正文为 <$1>|<${1:-none}>|<$2>|<${@:2}>，命令 /t "" "$1"。

让 expandPromptTemplate 解析命令、匹配 t、展开参数。 把 t 改为不存在的名字后再展开同一消息。

**预期**　结果为 <>|<none>|<$1>|<$1>，参数中原样的 $1 不再递归展开。未知模板保留原输入。

**比较**　`exact-bytes`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingpromptplaceholders)。

## case.coding.rpc.dialog-cancel

RPC 扩展在绑定后调用 select('Pick',['yes'],{blockedKind:'permission',timeout:20})，在原始请求超时后发送同 ID 的 value 响应。

捕获并检查请求字段、最终返回值和迟到响应后的所有输出；对已提前 abort 的 confirm 重试。

**预期**　select 请求有 type/id/method/title/options/timeout，缺省 blockedKind；超时返回 undefined，迟到响应不发额外响应。提前取消的 confirm 返回 false，不写请求。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpcdialog-cancel)。

## case.coding.rpc.empty-assistant-text

对新建无消息会话发送 {"id":"t","type":"get_last_assistant_text"}。再在历史里放一条文本为「 a 」的正常回答，分别追加一条只有工具调用的异常结束或一条正常结束的空白回答。

捕获 stdout，按 LF 解析 JSON；检查 data 是否自有 text 属性。随后读取同版 RpcClient 的返回值。

**预期**　初始 data 为 {}、没有 text 属性；最近一轮无文本且非正常 stop 时向前找到 a，正常 stop 的空白回答则得到 {}。输入 id 均被回显。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpcempty-assistant-text)。

## case.coding.rpc.entries-cursor

准备三个已知条目的分支，ID 依序为 A、B、C，其中 C 为 compaction，另备无效 ID Z。

发送 get_entries，再用 since=B、since=C、since=Z 分别请求，按请求 id 收集结果。

**预期**　未传 since 时得到 A、B、C；since=B 得到 C；since=C 得到空列表。三者均回 leafId=C。since=Z 返回失败、原 id 及 Entry not found: Z。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpcentries-cursor)。

## case.coding.rpc.framing

将 {"t":"甲\u2028乙\u2029"} 的两个转义改成实际字符，追加 CR LF 与无末尾换行的 {"t":"尾"}。

按 UTF-8 字节每个位置拆成两块，再逐字节发送给行读取器并结束流。 分别用空流和只有 LF 的流重复。

**预期**　每种切分得到同样两个 JSON 文本；汉字与两个 Unicode 分隔符保留。空流无帧，单 LF 得到一个空字符串。

**比较**　`exact-bytes`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpcframing)。

## case.coding.rpc.handled-wait

空闲会话。扩展就地处理 prompt；没有后台 run 或其他命令制造 settled。分别调用 prompt 和 promptAndWait，将超时设为 30ms，使用受控时钟。

记录 prompt disposition、started/settled 事件和等待器结果。

**预期**　单独 prompt 得 handled。promptAndWait 没有收到 settled 时在 timeout 后拒绝，消息以前缀 Timeout collecting events. 开头。若另一个 run 先发 settled，订阅按事件类型可以提前完成。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpchandled-wait)。

## case.coding.rpc.prompt-preflight

无鉴权测试宿主，注册 /handled 空命令，按次送 {id:'h',type:'prompt',message:'/handled'} 和 {id:'e',type:'prompt',message:'hello'}；第二轮带受控假模型。

记录 id=h、e 的响应与 agent_start。 带假模型启动 hello，在流挂起时依次发一个普通 prompt 和一个 streamingBehavior=followUp 的 prompt；释放模型屏障。

**预期**　h 恰好一次 handled，无模型运行；无鉴权普通输入一次失败。有鉴权首条 started，忙时无入队方式失败，有 followUp 时 queued；成功预检之后无第二个同 ID 的失败确认。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingrpcprompt-preflight)。

## case.coding.session.context-edit

按顺序加入 user A，user B，compaction('S', B,100)，针对 B 的 replacement=null，再替换为 {content:'C'}。

读取 raw B 和模型投影。 切分支到 B 并重建投影，再在该分支添加 user D。

**预期**　原叶子的模型投影为 S、C，raw B 仍为 B。切到 B 得 A、B，新 D 的 parentId 为 B；原分支的 S 和编辑仍在原始历史中。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingsessioncontext-edit)。

## case.coding.session.first-write

空临时目录中创建持久会话 S；追加 model_change 和 thinking_level_change，再追加 user 消息 x。

检查追加消息前的路径存在性、首条消息后的行顺序。 另创会话，在其预分配路径放置内容为 occupied 的文件，记录旧 leaf，再首次追加消息。

**预期**　路径在初始化后可查但文件尚未创建；首次 user 后 header、设置与消息都落盘。占位文件不被覆盖，追加抛错，未成功的消息不是后续条目的 parent。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingsessionfirst-write)。

## case.coding.session.fork-other-branch

创建有共同根、两条不同分支的已保存 JSONL，当前 leaf 为 B，另一分支包含父节点 P 和用户节点 U。允许 before_fork，且 U 的父节点非空。

RPC 请求 fork(U)，读新会话树、选中文本和原文件。

**预期**　新会话包含通往 P 的祖先路径，不含 U 和 B 的专属节点；RPC 成功帧 data.text 为 U 的文本。原文件可继续打开。未知 ID 或 before 形式的非 user 行会报无效 entry。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingsessionfork-other-branch)。

## case.coding.settings.notices

全局设置 {"showCacheMissNotices":true,"notices":{"cacheWarming":false}}，项目设置为空。

读取 getNotices()，执行 setNotice('reasoningDrops',false)，等待 flush()，重读全局 JSON，再次打开设置。 用空全局文件和项目级 cacheMisses=true 重试 setNotice('cacheWarming',false)。

**预期**　首次读取四个值依次为 cacheMisses=true、cacheWarming=false、compactionCosts=true、reasoningDrops=true。保存后旧键消失，reasoningDrops=false；第二组全局只写 notices.cacheWarming=false。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingsettingsnotices)。

## case.coding.shell.command-prefix

本地 POSIX Bash，配置前缀 echo prefix-output，命令 echo command-output，连续运行两次；另在同配置下调用 executeBash。

分别调用内置工具及 executeBash，记录每次传给 operations 的完整命令和可见 stdout

**预期**　每次传入 echo prefix-output\necho command-output；每次输出均先含 prefix-output 行再含 command-output 行。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingshellcommand-prefix)。

## case.coding.system.prompt-sections

cwd=/tmp/x，customPrompt='P'，appendSystemPrompt='A'；第二次省略 appendSystemPrompt；第三次显式 forceSystemPrompt=''。

生成前两次 prompt state 并对 sections 求 diff，随后生成第三次的 state。

**预期**　前两次均含未包标签的 preamble=P、cwd 段；只有第一次有 addendum。diff 用 null 标记 addendum 删除；第三次只得 {content:''}。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingsystemprompt-sections)。

## case.coding.telemetry.attribution

隔离设置 enableInstallTelemetry=true，enableAnalytics=false；在 fake OpenRouter provider 捕获 identity，替换所有 fetch 为内存记录。

先清除 PI_TELEMETRY，再设为 'unexpected'、'YES'，逐次取得 identity。 在空会话且无 lastChangelogVersion 的交互初始化中测试 PI_OFFLINE 非空时是否发出 report-install。

**预期**　identity 均保留 detailed UA 和 VERSION；attribution 在未设置、'YES' 时启用，在 'unexpected' 时为 null。离线时没有 report-install；设置 enableAnalytics 与该判定独立。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingtelemetryattribution)。

## case.coding.terminal.status

在 mock Terminal 设置会话名 T，依次发送 agent_start、assistant error 原因 'A\nB'、后续 assistant stop、agent_settled(aborted:false)。

记录 setProgramStatus，重复 report。 单次失败无成功重试、单次用户取消两种情形分别重试。

**预期**　成功重试的终态 done，附 T；单次失败终态 error 并只附 A；用户取消终态 idle。重复同状态无额外上报，assistant 正文不出现在报文中。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingterminalstatus)。

## case.coding.tools.mutation-order

临时文件，受控 writeFile 让写入 'first\n' 停在写盘前，第二个写入为 'second\n'。

第一项到达屏障后 abort 并发起第二项，观察第二项 writeFile 是否已进入；释放第一项屏障。 对同一现存文件的规范路径与符号链接重复。

**预期**　屏障关闭时第二项不能进入写操作。第一项可有磁盘副作用并以 Operation aborted 拒绝，第二项随后完成，最终字节为 second\n。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingtoolsmutation-order)。

## case.coding.tools.text-units

grep 行分别为 499 或 498 个 a 后接 😀tail；另给 truncateHead 与 truncateTail 相同输入 '😀x'，maxBytes=4。

分别以 maxChars=500 对 grep 行求 truncateLine；分别调用读取头和尾的字节限制器。

**预期**　499 个 a 的样本裁掉整个 emoji，498 个 a 的样本保留整个 emoji，两者都附 ... [truncated]；头返回空内容及 firstLineExceedsLimit=true，尾回 x 并标 lastLinePartial=true。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingtoolstext-units)。

## case.coding.trust.resolution

两个空目录 A 和 B；A 无受保护资源且保存 false；B 有 .pi/settings.json，未保存决策，全局 defaultProjectTrust=ask，宿主 hasUI=false。

分别解析 A、B；为 B 加一个受信任全局 project_trust 处理器返回 {trusted:'yes',remember:true} 后重试。 对同一 B 显式传 trustOverride=false 重试。

**预期**　A、B 首次均 false。全局处理器允许且写入 B 决策；显式 false 立即生效。作用域包括资源加载；普通进程文件访问使用其自身权限。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingtrustresolution)。

## case.coding.tui.blocked-kind

交互模拟终端，调用 select('Choose',['yes'],{blockedKind:'permission'})，再打开 confirm('First','prompt',{signal})。

记录 programStatus.setBlocked，按回车选 yes；触发 confirm 的 abort，记录返回值。

**预期**　select 上报 kind=permission，message=Choose 并返回 yes；confirm 的 signal 取消返回 false。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#codingtuiblocked-kind)。

## case.durable.storage.group-order

open(3) 创建一个 SessionImpl 和该 Session 内三个 ConversationId a/b/c；存储先挂起 a 的写入。

b、c 更新不同的文档；确认回调已运行；再放行 a。单独用同一测试的 leaked entry id 查询。

**预期**　b、c 回调完成时发布数为零，其提交 Promise 仍挂起；释放 a 后三项 Promise 依 a,b,c 完成，最后两次物理写入分别含一个、两个逻辑提交，三个独立 seq 递增。另一用例里未发布的 leaked id 在发布前不兑现。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#durablestoragegroup-order)。

## case.durable.tools.recovery

测试的 SQLite 临时路径 + blockingTool('work')；faux 使用 [call('work'),DONE]。

提交 go，等待首次 details({run:1}) 持久化且 started 兑现。 关闭并以同一路径重开，读取原 submission 直到完成，检查结果。

**预期**　状态 done，state.runs 为 1；结果 isError=true、details.run=1，保留此前 run 1 与中断诊断。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#durabletoolsrecovery)。

## case.env.frame.binary

测试原帧 RESULT, id=7, json={a:1}, payload=[0,255,10]。

按每个切分点送入 TS 解析器；Rust 读完整帧；分别在长度字段第 2 字节和 body 中途截断 EOF。

**预期**　完整帧还原 ID 和原字节；Rust 首种截断返回 Ok(None)，第二种报 UnexpectedEof。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#envframebinary)。

## case.env.transport.session

采用 connection.test.ts 假 daemon，子孙继续持有管道；保存旧 session ID。

发送 lstat 后触发 daemon 退出；待新 info() 握手，再指定旧 session ID 请求。

**预期**　在途请求以 lost=true、code=unknown 失败；旧 session 的 request 在本地失败，新 daemon 收不到它。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#envtransportsession)。

## case.evals.harness.restore-env

PI_EVAL_VARIANT=with_docs、PI_EVAL_ARTIFACT_DIR=/tmp/artifacts，保存原 HOME，传入临时 home 和 agentDir。

调用 applyIsolatedEnvironment 观察临时环境后调用 restore 并复核原值

**预期**　临时 HOME 和 PI_CODING_AGENT_DIR 与输入一致，两个 PI_EVAL_* 暂时缺席；恢复后原变量和值复原。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#evalsharnessrestore-env)。

## case.evals.plan.variant-order

单例 Add model > adds the model，文件 evals/models.docs.eval.ts，模型 fixture/model，两轮。

parseDiscoveredCases 后建计划 重复一次同名发现结果再尝试解析

**预期**　首次顺序 [(without_docs,1),(with_docs,1),(with_docs,2),(without_docs,2)]；重复身份时抛 Duplicate eval case identity。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#evalsplanvariant-order)。

## case.evals.report.incomplete

同一套件有两个计划配对，第一对两侧均 scored；第二对只有 control scored。

构造 observation 并调用 summarizeEvalObservations 检查该套件 headline 和全局 blockedPairs

**预期**　totalPairs=2，eligiblePairs=1，blockedPairs=1；controlPassRate、treatmentPassRate、lift 均为 null，失败原因记录缺少 treatment，保留运营汇总。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#evalsreportincomplete)。

## case.evals.report.session-model-mismatch

task.model=fixture/model，匹配案例和正常 harness run，但 usage.model=other，报告携带原生会话文本。

读取该任务的 Vitest 报告 检查 outcome 与 variant/sessions 下保存的 session.jsonl

**预期**　outcome=errored，无模型使用指标；session.jsonl 的字节与输入 artifact 相同，目录名为身份元组 JSON 的 SHA256。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#evalsreportsession-model-mismatch)。

## case.evals.tui.footer-score

builtInStatusLine="tokens used 42.2%/272k"；无扩展错误；三个 observation 的 contextWindow=272000，percent 依次 42.2、65、120，renderedOutput 仅含各自正确的十格条和 42%、65%、100% 文本。

将这组结构传给 ContextFooterJudge 读取 score 与 retainedPercent

**预期**　score=1；retainedPercent 小于 100；三组正确百分比及有效上下文是独立的必要条件。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#evalstuifooter-score)。

## case.extension.bus.reentry

注册回调 A，写 A0 后触发嵌套 B，等待一个受控 Promise 后写 A1；B 回调同步写 B0。

emit A，返回后写 R，释放 Promise 并清空监听；再 emit。

**预期**　前缀 A0,B0,R，之后才出现 A1；清空后的新 emit 无回调。一个拒绝的 handler 进入自己的异常处理。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#extensionbusreentry)。

## case.extension.npm.duration

保留 with-deps 示例原文件，用已锁 ms 2.1.3，先传 duration='2 days'，再传 duration='nope'。

经宿主正常 loader 和 factory 注册工具，以同一组参数运行并观察扩展 execute 的返回或抛错。

**预期**　成功文本为 2 days = 172800000 milliseconds，details 为 {}。无效输入由 execute 抛 Invalid duration: "nope"。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#extensionnpmduration)。

## case.mcp.oauth.refresh-stale

模拟凭证库已轮换到 a2/r2，输入上一次 a1 请求收到的 401 challenge；onChallenge 记录参数。

对旧请求调用 onUnauthorized 等待 settled 及 token()，记录向代理 token 端点的刷新次数

**预期**　challenge 传到宿主；锁内发现 a2 与旧 a1 不同，刷新次数为 0；无临期条件时 token() 返回 a2。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#mcpoauthrefresh-stale)。

**适用条件**　库中 a2 仍有效超过 30,000ms，有 refresh token；传入的 challenge 没有 insufficient_scope。

**样本来源**　由 packages/mcp/src/oauth/auth-provider.ts:62–66 的锁内 stale guard 推导。test/auth-provider.test.ts:47–55 仅为有效当前 token 被刷新的对照。

## case.mcp.progress.timeout

内存服务；slow 调用超时 50ms，40ms 返回 progress、80ms 返回 done；独立客户端 initialize 超时 5ms。

启动 fake clock，发带 onProgress 的 slow 调用 分两次各推进 40ms 独立发起永不回答的 initialize，推进 5ms

**预期**　slow 返回 done 并获一次 progress 回调；另一个客户端以 McpTimeoutError 结束初始化，未发送 notifications/cancelled。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#mcpprogresstimeout)。

## case.mcp.result.missing-content

tools/call 回应依次为 {"structuredContent":false} 与 {"content":"x"}。

消费第一条结果 消费第二条结果并记录错误类别和信息

**预期**　第一条返回 {"structuredContent":false,"content":[]}；第二条以 Invalid MCP tools/call result 失败。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#mcpresultmissing-content)。

## case.mcp.retry.operation

内存桩对第一次 resources/read docs://a 与 tools/call echo 各发 502 后可成功；另一桩对旧会话发 McpSessionExpiredError。

分别调用资源读取和 echo 并记录请求次数 另开实例，两个 echo 并发遇会话过期后共用重开连接

**预期**　502 变种读取发两次并成功、工具发一次并失败。过期变种每一失败操作可重试一次，两项均成功，包含最初连接共打开两次。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#mcpretryoperation)。

## case.mcp.stdio.lf

CRLF 结尾的 JSON-RPC 2.0 响应 id=1，result.text 为 héllo 🌍；后接空行、bad 加 LF、有效的 id=2 响应但无 LF。

以每一种字节切分位置分两次喂入 调用 end()，保存消息与错误的顺序

**预期**　只产出 id=1 的完整 Unicode 响应；bad 各输入变种均报解析错误，最后非空尾片产生 incomplete JSON-RPC message 错误。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#mcpstdiolf)。

## case.models.catalog.same-id

给同一 provider 安排两个同 ID、不同名称的 chat 以及同 ID 的 classifier。另造含两个 API 分组、各有相同 ID chat 的数据对象。

分别比较生成阶段的分类型输出、公开 all 格式和直接 flattenChatModelCatalog 的结果。

**预期**　生成 chat 列表保留首个名称，all 另含同 ID 的 classifier；人为构造的重复分组在运行时 chat 表中保留后一个名称。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#modelscatalogsame-id)。

## case.p2.server.selection

在内置根声明 b，在用户根声明 a、b、c；测试宿主选内置 b，设置 telemetry=false。

打开服务；观察选中集合与 telemetry 数据库打开次数；运行中改设置，再重启。

**预期**　选择结果 a,b,c 且 b 取内置实现；禁用时没有 telemetry store，打开中的实例保留其启动值；下次启动重新读取。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p2serverselection)。

## case.p2.voice.preroll

16 kHz float32，给 extend 的快照为 detected=1000、snap_start=0；当前段从 900 开始，previous_end=850，preroll=250。历史数组使用索引作样本。

调用 extend 并记录样本；分别以 preroll=0、有预卷以及没有快照再测。

**预期**　有预卷时在段前加 850..899，共 50 点；无预卷或无快照时返回原段。每次消费清空快照，无重复音频。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p2voicepreroll)。

## case.p2mac.bridge.theme

同源主 frame 与同源子 frame 各发 {type:'theme'}；用主 frame 发带非法 preference 的 set-theme。

比较每个 reply 和偏好的变化；再从主 frame 发送合法值 dark。

**预期**　子 frame 得到 piHost: not allowed here；非法值返回 piHost: invalid preference；均不改变偏好。主 frame 的合法值返回 dark。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p2macbridgetheme)。

## case.p3.config.port

新建命名实例 two。再分别以空配置、port 为 0、65535、65536、字符串 8789 的配置打开。

读取 keptPort，再从同一目录重新启动一个正常实例，读取 pi.json 和 status 端口。

**预期**　无配置的新命名实例先返回 0；正常启动把获得的端口留在 pi.json，下次沿用。65535 可读取，0、65536 和字符串触发配置错误。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p3configport)。

## case.p3.supervisor.crash

三个受控子进程，A 直接退出 1，B 发一条 IPC 后退出 1，C 发消息后退出 0。

逐例启动 supervisor，记录子进程启动次数和间隔；让 B 连续迅速失败，再测试运行满 60 秒后失败。

**预期**　A 与 C 都只启动一次；B 的快速连续失败使等待从 1 秒翻倍，最高 30 秒。满 60 秒后发生的故障将当次等待重置为 1 秒。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p3supervisorcrash)。

## case.p3.worker.idle-close

活动 worker，延迟完成一个模拟 store commit，分别触发 idle close 和外部 shutdown。

记录 settled、闭包的 IPC 发送回调、host.close、store.close、进程退出；在另一轮让清理悬挂。

**预期**　idle 正常路径先完成提交、后发送 closed，再关闭资源；收到 closed 的瞬间允许资源仍在关闭。shutdown 路径不要求 closed。悬挂时可在 3 秒强制以 0 退出。

**比较**　`event-partial-order`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#p3workeridle-close)。

## case.schema.coercion.optional-null

schema 为 object，a、b 均 string，required=['b']；输入 {a:null,b:null}。

同一实例先 validate 再 parse；比较原输入、结果与错误路径。

**预期**　严格验证失败；parse 成功值只有 b，内容为字符串 'null'；原对象仍含两个 null。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#schemacoercionoptional-null)。

## case.session.compaction.threshold

reserveTokens=16384、contextWindow=32768；依次给 16384 与 16385 个 context token，再禁用压缩。构造已有 usage 的分支并追加 context_edit。

比较 shouldCompact 返回值，检查编辑后的估算是否继续采用原 usage。

**预期**　阈值相等返回 false，超出 1 返回 true；关闭压缩总为 false。新编辑晚于最近有效 usage 时，估算结果的 lastUsageIndex 为 null，usageTokens=0。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#sessioncompactionthreshold)。

## case.settings.install-telemetry.env

设置值 true；分别传空字符串、'YES'、'on'，并测变量完全不存在。

在受控空环境读取 isInstallTelemetryEnabled，记录布尔值和设置读取次数。

**预期**　空、YES、on、未设置分别得到 false、true、false、true。前三项不读 SettingsManager。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#settingsinstall-telemetryenv)。

## case.telemetry.noop.admission

外层回调先设置 admitted=true，内层返回 span；另造对象 E 作为同步 throw 的值。

调用 startSpan 后、await 前检查 admitted；检查内外 span 身份；然后观测 E。

**预期**　同步可见 admitted，内外句柄相同且冻结；Promise 以同一 E 拒绝。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#telemetrynoopadmission)。

## case.telemetry.render.order

使用测试的冻结数组 [root,z(parent=root),a(parent=root),other]，所有时间相同且 duration=10ms。

渲染并按 UTF-8 比较字符串。

**预期**　root (10ms)
  z (10ms)
  a (10ms)
other (10ms)

**比较**　`exact-bytes`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#telemetryrenderorder)。

## case.telemetry.store.visibility

使用独立 InMemoryTelemetryContext，span 'root' 设 status=ok，await gate，然后 throw 同一 Error E。

gate 前比较 getSpans() 与 findTraces()；释放 gate 并捕获异常，再次查询。

**预期**　进行中时快照 settled=false 且 traces 为空；结束后仍以 E 拒绝，存储可见且 status 为 ok。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#telemetrystorevisibility)。

## case.tools.truncate.head-tail

单行 A猫B，maxBytes=3、maxLines=10。另传带末尾 LF 的单行 x。

分别对这两条文本使用 truncateHead 与 truncateTail，核对 UTF-8 字节、标志和原行数。

**预期**　A猫B 共 5 字节。head 为空并置 firstLineExceedsLimit；tail 只保留 B 且 lastLinePartial=true。x 后有 LF 时 totalLines 为 1。

**比较**　`mixed`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#toolstruncatehead-tail)。

## case.tui.keyboard.modified-enter

setKittyProtocolActive(false)；输入 ESC [ 27;2;13~、ESC [ 27;5;13~、ESC [ 27;3;13~ 以及单字节 CR。（ESC 后无空格。）

逐一调用 matchesKey 与对应预期键比较；调用 parseKey 确认三个修饰键名称

**预期**　三个序列依次识别 shift+enter、ctrl+enter、alt+enter；CR 匹配普通 enter。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#tuikeyboardmodified-enter)。

## case.tui.overlay.focus

VirtualTerminal(80,24)，editor 当前获焦，叠一可见 nonCapturing overlay。

创建并刷新；记录 focus 显式 handle.focus() 后再 handle.hide()，记录每步目标

**预期**　创建时 editor 保持焦点；显式 focus 后 overlay 获焦，移除后回到 editor。

**比较**　`state-effects`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#tuioverlayfocus)。

## case.tui.status.osc7501

分别输入 blocked/app=pi/kind=permission/message="Allow bash?" 及 working/app="my app"/kind=auth/message=2000 个 é。

调用格式化并捕获原始字节 解析第二个报告的 msg base64

**预期**　第一帧字段顺序 state、app、kind、msg，使用 ST 终止；第二帧没有 app 与 kind，msg 解码为正好 1024 个 é。

**比较**　`exact-bytes`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#tuistatusosc7501)。

## case.tui.width.flag

六个空格、连字符、一个空格及 🇨；另比较单字符 🇨 与 🇨🇳。

分别调用 visibleWidth 对列表行调用 wrapTextWithAnsi(width=9)，逐行测宽

**预期**　三个原始宽度分别为十、二、二；换行结果恰有两行，宽七和二。

**比较**　`json-structure`。只比较上述具名字段、顺序和副作用。样本来源见 [契约证据](behavior-contracts.md#tuiwidthflag)。
