# 官网与 1.6.1 的差异

Pi `ef4a1cfcca62` · 2026-11-27（Asia/Shanghai）

导航与正文链接发现了 42 个独立文档页。请求同一地址的 Markdown 表示后，35 页与标签文件逐字节相同，7 页不同。另取 settings、models、keybindings、theme 四份公开 schema，它们的响应字节与标签文件均相同。与设置页面同时取得的 settings schema 仍声明安装遥测字段，说明即使同一时刻，网页文字与可下载 schema 也要分别核对。所有地址、响应哈希、对应路径和阅读深度见 [官网证据](official-docs.json)。未取得绑定全站构建的 commit。

## 易影响复刻的观察点

| 线上主张 | 标签内执行边界 | 可复现的观察 |
|---|---|---|
| JSON 和 RPC 使用 LF 分帧 | StringDecoder 跨块保留未完成码点，仅 LF 分帧，可去行末 CR，EOF 可以交付未带 LF 的尾记录。另一方面 MCP stdio 的尾帧处理独立。 | 相同 Unicode、CRLF 和无 LF 尾片分别进入两种 reader。见 `coding.rpc.framing`、`mcp.stdio.lf`。 |
| RPC prompt 回复描述 disposition | 已受理和运行收尾有各自事件；扩展可以就地处理输入，另一次运行也可能在后续产生事件。 | `coding.rpc.prompt-preflight`；消费者按请求 ID 关联回复，另订阅 run events。 |
| 设置表介绍独立 notices | 标签运行时还处理旧布尔键，并保留新对象的显式值。 | `coding.settings.notices` 验证旧 true 和单项 false 同时存在时的结果。 |
| SDK 和 CLI 均有会话及资源 | CLI 给装配传入内置工厂，裸 SDK 的默认列表为空。项目资源加载还取决于 trust 及调用方设置。 | `coding.cli.sdk-resources`、`coding.trust.resolution`。 |
| 扩展可发起权限、问题和登录对话框 | TUI 编码 blockedKind 到 OSC 7501；同版 RPC 各个 dialog 的序列化字段有独立定义。 | `coding.tui.blocked-kind`、`coding.rpc.dialog-cancel`。 |
| MCP 能重连 | 已建立的 HTTP 会话里，同样是 502，资源读取与工具调用的重试不同；失效会话又有恢复分支。 | `mcp.retry.operation` 对照相同状态码下的请求次数。 |
| Codemode 脚本可保存 store | 脚本失败可以已产生工具调用或输出；store 写入的提交点另由会话控制。 | `codemode.branch.store`、`codemode.worker.release`。 |
| 压缩按预算为下一次请求恢复空间 | 固定实现采用严格大于，已编辑上下文不得直接沿用旧 usage。 | `session.compaction.threshold`。 |

上述 ID 的源码符号、测试定位和验收输入在 [行为契约](behavior-contracts.md) 与 [差分案例](conformance.md)。p2/p3 host、Chord 的文档/存储/重载、Rust daemon 和 evals 的内部协议另有包内资料，上述产品导航不覆盖它们。

## 逐页对照

| 页面 | 官网 Markdown 对标签文件 | 差异或已关联契约 |
|---|---|---|
| [cli-integration](https://docs.pi.dev/latest/cli-integration) | 字节一致 | `coding.cli.print-result`、`coding.cli.sdk-resources` |
| [cli](https://docs.pi.dev/latest/cli) | 有差异 | 线上新增 --agent-dir；标签 CLI 仍从 PI_CODING_AGENT_DIR 决定 agent 目录。 |
| [codemode](https://docs.pi.dev/latest/codemode) | 有差异 | 线上 generateImages 新增第三个 options 参数，包括 aspectRatio 和 size；标签文档为两个参数。 |
| [compaction](https://docs.pi.dev/latest/compaction) | 字节一致 | `session.compaction.threshold` |
| [configuration](https://docs.pi.dev/latest/configuration) | 字节一致 | `coding.trust.resolution` |
| [containerization](https://docs.pi.dev/latest/containerization) | 字节一致 | `coding.trust.resolution` |
| [custom-provider](https://docs.pi.dev/latest/custom-provider) | 字节一致 | `coding.telemetry.attribution` |
| [environment-variables](https://docs.pi.dev/latest/environment-variables) | 有差异 | 网页增加 --agent-dir 和 OSC7577_TOKEN，移去 PI_TELEMETRY，并进一步限定离线和版本检查的说明。 |
| [extensions](https://docs.pi.dev/latest/extensions) | 字节一致 | `coding.extensions.session-generation`、`extension.npm.duration` |
| [how-pi-works](https://docs.pi.dev/latest/how-pi-works) | 字节一致 | `agent.tools.order`、`coding.session.context-edit` |
| [json](https://docs.pi.dev/latest/json) | 字节一致 | `coding.rpc.framing`、`coding.cli.print-result` |
| [keybindings](https://docs.pi.dev/latest/keybindings) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [latest](https://pi.dev/docs/latest) | 字节一致 | `coding.cli.sdk-resources` |
| [llama-cpp](https://docs.pi.dev/latest/llama-cpp) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [mcp](https://docs.pi.dev/latest/mcp) | 字节一致 | `mcp.retry.operation`、`mcp.stdio.lf` |
| [message-types](https://docs.pi.dev/latest/message-types) | 字节一致 | `coding.session.context-edit` |
| [models-configuration](https://docs.pi.dev/latest/models-configuration) | 有差异 | thinkingFormat 的线上表去掉 ant-ling，并增列 supportsReasoningReplay；标签 compat schema 和 OpenAI Completions 仍有 ant-ling 分支。 |
| [models](https://docs.pi.dev/latest/models) | 有差异 | 线上图像示例传入第三个 options 参数；按 tag 的签名和测试设计复刻。 |
| [nvidia-rtx-llama-cpp](https://docs.pi.dev/latest/nvidia-rtx-llama-cpp) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [packages](https://docs.pi.dev/latest/packages) | 字节一致 | `extension.npm.duration` |
| [prompt-templates](https://docs.pi.dev/latest/prompt-templates) | 字节一致 | `coding.prompt.placeholders` |
| [providers](https://docs.pi.dev/latest/providers) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [quickstart](https://docs.pi.dev/latest/quickstart) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [rpc-commands](https://docs.pi.dev/latest/rpc-commands) | 字节一致 | `coding.rpc.prompt-preflight` |
| [rpc-extension-ui](https://docs.pi.dev/latest/rpc-extension-ui) | 字节一致 | `coding.rpc.dialog-cancel` |
| [rpc](https://docs.pi.dev/latest/rpc) | 字节一致 | `coding.rpc.framing`、`coding.rpc.prompt-preflight` |
| [sdk](https://docs.pi.dev/latest/sdk) | 字节一致 | `coding.cli.sdk-resources` |
| [security](https://docs.pi.dev/latest/security) | 字节一致 | `coding.trust.resolution` |
| [session-format](https://docs.pi.dev/latest/session-format) | 字节一致 | `coding.session.first-write`、`coding.session.context-edit` |
| [sessions](https://docs.pi.dev/latest/sessions) | 字节一致 | `coding.session.context-edit` |
| [settings](https://docs.pi.dev/latest/settings) | 有差异 | 线上设置表省略 enableInstallTelemetry；标签的代码和 schema 仍声明此项且默认 true。 |
| [shell-aliases](https://docs.pi.dev/latest/shell-aliases) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [skills](https://docs.pi.dev/latest/skills) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [slash-commands](https://docs.pi.dev/latest/slash-commands) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [terminal-setup](https://docs.pi.dev/latest/terminal-setup) | 有差异 | 线上增加终端未正常复位的恢复章节和 OSC 7577 resume。tag 已核实的是 OSC 7501 program status，两个协议的序列和用途不同。 |
| [termux](https://docs.pi.dev/latest/termux) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [themes](https://docs.pi.dev/latest/themes) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [tmux](https://docs.pi.dev/latest/tmux) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [tui](https://docs.pi.dev/latest/tui) | 字节一致 | `tui.overlay.focus`、`tui.status.osc7501` |
| [usage](https://docs.pi.dev/latest/usage) | 字节一致 | `coding.tui.blocked-kind` |
| [virtual-models](https://docs.pi.dev/latest/virtual-models) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |
| [windows](https://docs.pi.dev/latest/windows) | 字节一致 | 已定位对应标签文档，逐项实现核对待补 |


## 正文与实际行为的复核

以下条目记录通读或抽读后能够核实的主张。逐字节相同的文档也可能把某个行为描述得过宽，或把未定义字段写成 null。阅读范围、关联源码与尚未闭合的主张保留在官网账本中。

### latest

四种入口、会话和资源导航均在标签中有对应。工程用途举例和平台教程为导航目标。

对应页面与标签文档。[latest](https://pi.dev/docs/latest) · [`packages/coding-agent/docs/index.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/index.md)

### cli

官网第100–101行新增 --agent-dir；本标签 config.ts:630–635 读取 PI_CODING_AGENT_DIR 后回退默认目录，cli/args.ts 不消费 --agent-dir 为内建选项。--session-dir 是独立选项。main.ts:85–100,109–119 说明 pipe 会 trim，--mode text 在双 TTY 下仍进交互界面。包管理器变体更新、Radius 登录副作用以及每种 MCP 身份选项未逐条验证。

对应页面与标签文档。[cli](https://docs.pi.dev/latest/cli) · [`packages/coding-agent/docs/cli.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/cli.md)

### cli-integration

main.ts:109–124,695–699,911–946,1029–1080 显式 RPC/JSON 优先，其他情况下任一非 TTY 选 print。配置同时受 session cwd、trust 等影响。print-mode.ts:127–171 给 JSON 独立的头/事件路径；text 只看最后一条 assistant，error/aborted 失败，length 写出其文本并警告失败。RpcClient 通过 node 启动 CLI，以 ID 配对响应；rpc-mode.ts:409–435 在 preflight 回答。文档 66、76 行遗漏 handled 的界限：扩展可处理而无本轮 settled；rpc-client.ts:193–204,491–516 中 promptAndWait 订阅在先但忽略 disposition，无其他 run 时默认 60 秒后超时。不要把同步应答当完成。示例代码 15–35 用 dist/cli.js，tsconfig.json:76 包含 examples 全树。重命名涉及 package.json 的 bin/piConfig，config.ts:602–610,629–638 负责名称、目录及按名衍生的环境键。

对应页面与标签文档。[cli-integration](https://docs.pi.dev/latest/cli-integration) · [`packages/coding-agent/docs/cli-integration.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/cli-integration.md)

### configuration

分开核查系统提示、上下文、信任及 agent 路径。嵌套 linked worktree 会对同名祖先文件去重。配置说明的 reload 与每种插件目录仍须逐项串起。

对应页面与标签文档。[configuration](https://docs.pi.dev/latest/configuration) · [`packages/coding-agent/docs/configuration.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/configuration.md)

### custom-provider

同版 Markdown 字节相同。extensions/loader.ts:645–658 await 工厂。model-runtime.ts:970–998 合并非 undefined 配置，注销后重新组合；test/agent-session-dynamic-provider.test.ts:95–159 分启动、session_start 及运行中。test/model-runtime-images.test.ts:93–187 覆盖替换所有操作与单独显式注册 image/classifier。AI models.ts:75–100,196 与扩展 types.ts:2026 的 refresh 返回值不同：原生 publish 安装状态，旧式返回模型数组，provider-composer.ts:627–648 在 signal 未中止时先校验列表才写入。返回数组本身只更新本进程，若需持久化由刷新代码明确请求 publish.persist。resolve-config-value.ts:28–113,198–226 区分字符串展开和命令，登录面板 login-dialog.ts:153–198 分别控制复制代码及打开浏览器。文章对自定义 stream 的时序是扩展作者的实现义务；内建 OpenAI Completions 在 api/openai-completions.ts:380,398,556 先处理请求体和响应头，再等待原始事件 hook，AI lazy.ts:77–90 支持未发 start 的错误终帧。文末适配器验收列表为指导，未声称外部扩展已执行这些测试。

对应页面与标签文档。[custom-provider](https://docs.pi.dev/latest/custom-provider) · [`packages/coding-agent/docs/custom-provider.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/custom-provider.md)

### how-pi-works

CLI 的普通 Agent、工具回写顺序、活动分支及 JSONL 由对应实现佐证。TUI abort 后队列如何回填及 UI 的时序仍需完整核查。

对应页面与标签文档。[how-pi-works](https://docs.pi.dev/latest/how-pi-works) · [`packages/coding-agent/docs/how-pi-works.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/how-pi-works.md)

### json

print-mode.ts:80–96,127–144 在存在 header 时先写，订阅事件并等待输出背压。RPC 使用相同的 toJsonEvent，独立控制记录无 session 头。rpc/jsonl.ts:9–48 发 LF，接收端也允许 EOF 无 LF 的非空尾记录。json-event.ts:20–60 剥离 cumulative message 和 partial，给 toolcall_start 补 id/name；agent-loop.ts:424–465 的正常流只有内容事件以 message_update 发出，done/error 形成 message_end。durationMs 仅计 execute、取单调时钟差四舍五入，见 827–852,918–945。agent-session.ts:1110–1116,1143–1151,3367–3398,3895–3916,3920–3958 实现队列快照、settled、压缩及重试。文档第 122 行把 entry_appended 解释为扩展 pi.appendEntry；另有缓存预热、虚拟模型状态和边界 draft 的生产者（agent-session.ts:532–534,894–900,1089–1092）。RPC 的 bash 命令在扩展直接返回结果时没有 shell 输出分片（rpc-mode.ts:579–599）；真实执行时 agent-session.ts:4028–4037 传播每片。示例 jq 命令属于下游进程。

对应页面与标签文档。[json](https://docs.pi.dev/latest/json) · [`packages/coding-agent/docs/json.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/json.md)

### models

网站 209 行及 212–217 的调用增加可选 options 和 aspectRatio/size，标签 209、212–215 仍为两个脚本参数。codemode/execute.ts:757–765 只解构 [model,context]，832–846 只将宿主的 signal 传入底层调用，因此给标签版脚本第三个参数不会转发它的尺寸选项。运行时 key 优先级见 runtime-credentials.ts:26–30 与 provider-composer.ts:463–480；OpenAI OAuth 会过滤 classifier，Copilot OAuth 依据账号名单。simple-options.ts:37–49 合并层级采样参数，image-resize-core.ts:32–38 声明默认尺寸和质量。分类器成本归集到对应工具结果见 execute.ts:505–512,645–650,799–809。页面另有远端模型定价、限时、套餐授权、不同服务是否丢弃图片及 llama.cpp 实际部署行为；当前证据支持本地编码、鉴权和计量路径，尚未逐家确认以上服务主张。

对应页面与标签文档。[models](https://docs.pi.dev/latest/models) · [`packages/coding-agent/docs/models.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/models.md)

### prompt-templates

prompt-templates.ts:25–76,92–123 对开头引号、反斜线、未闭引号、默认与切片一次处理，插入值不再解析。150–172 用 basename 去 .md；无 description 时取首个非空正文行，超过 60 个 JS 长度单位则截短加省略号。argument-hint 是补全显示字符串，尖括号/方括号不会校验实参数。交互补全从 templates 装配名称/提示（interactive-mode.ts:867–872）。agent-session.ts:2182–2192,2221–2239 同名扩展命令先处理，否则 input hook 能消费/变换原文，随后展开。package-manager.ts:559–590,2578–2597,2701–2704,2756–2763 分开处理惯例目录的直接文件、清单模式与 trust；resource-loader.ts:654–659,911–925 加载并去重。显式给出的嵌套 Markdown 文件和递归扫描惯例目录是不同路径。

对应页面与标签文档。[prompt-templates](https://docs.pi.dev/latest/prompt-templates) · [`packages/coding-agent/docs/prompt-templates.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/prompt-templates.md)

### providers

同版 Markdown 字节相同。35 个主变量名称均出现在标签内的 AI provider 声明。anthropic.ts:27–69 区分存储 key、bearer、环境 key 与 WIF；google-vertex.ts:71 起、amazon-bedrock.ts:64 起检查各自凭证链。stored !command 的结果与失败均可进入进程缓存，auth-storage.ts:474 起在保存该命令时有意使它可重试；resolve-config-value.ts:185–216 的默认 shell 超时为 10 秒。openrouter.ts:24–61 只用 /models/user 过滤 chat，401/403/404 返回原目录，其余非成功响应抛错。radius.ts:26–99 区分默认和自定义 gateway 的缓存。尚未逐条核完 Azure endpoint/deployment 的所有组合、每种云平台环境下上游凭证交换和 OpenRouter 的全部启动/刷新触发点；目录文字一致不能替代这些行为证据。

对应页面与标签文档。[providers](https://docs.pi.dev/latest/providers) · [`packages/coding-agent/docs/providers.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/providers.md)

### rpc-commands

第765行称无文本回复 text:null，RpcResponse 的类型也这样写；agent-session.ts:4527–4549 实际返回 undefined，rpc-mode.ts:663–665 包成 {text}，jsonl.ts:10–11 的 JSON.stringify 在 wire 上产出 data:{}。客户端初始返回 undefined 有 test/rpc.test.ts:293–305 的断言。第612行将 fork 限于主动分支；API 使用 session-manager.ts:1434–1436 的全树 getEntry，agent-session-runtime.ts:281–335 允许任意既存 user 条目，并从显式目标的父链分叉。get_fork_messages 也枚举全会话有文字的 user 消息。get_entries 的 since 游标严格排除该项；clone 无 leaf 报错。统计遍历全会话，含工具、使用量、压缩及分支摘要。仍未逐一复核所有供应方模型示例、bash 溢出持久化错误、各类重试和预算发生时的事件轨迹。

对应页面与标签文档。[rpc-commands](https://docs.pi.dev/latest/rpc-commands) · [`packages/coding-agent/docs/rpc-commands.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/rpc-commands.md)

### rpc-extension-ui

rpc-mode.ts:96–155,157–315,775–788 使用 UUID 与匹配 id；取消 confirm 得 false，其他对话得 undefined。select/confirm/input 的 timeout 受 truthiness 判断，显式 0 不设定时器；预先取消不发请求。editor 没有 timeout 参数。notifyType、省略的 widgetPlacement 均可不出现在 JSON 上，info/aboveEditor 是使用方的默认语义，服务端没有补发默认文字。有效 setWidget 为数组或 undefined；运行时仅检查 Array.isArray，类型接口限制为 string[]。示例客户可自行忽略通知与显示位置。runner.ts:577–589,633–635 确认有 RPC UI，示例 clients 与 demo 的方法调用已核过。

对应页面与标签文档。[rpc-extension-ui](https://docs.pi.dev/latest/rpc-extension-ui) · [`packages/coding-agent/docs/rpc-extension-ui.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/rpc-extension-ui.md)

### sdk

同版 Markdown 字节相同。core/sdk.ts:191–212 自建 loader 并 reload，传入的 loader 须由调用方准备；裸 SDK 不装配 CLI 内置扩展。agent-session.ts:852–876 每次请求以 SessionManager 投影重建上下文，2177–2257 先处理扩展输入再决定是否入队。测试 suite/regressions/6363-agent-settled-event.test.ts:29–92 的一次自动重试可产生两次 agent_end、一次 agent_settled。dispose():void 在 agent-session.ts:1481–1501 主动中止并断开订阅；runtime 的 teardown 先 await abort 再 shutdown/dispose，重订阅随后发生，见 agent-session-runtime.ts:186–211。文中「replaceable 碰到另一扩展的同名项即省略」需要限定：resource-loader.ts:149–169 只收集非 replaceable 扩展的工具、命令和 flag，两个 replaceable 之间的同名项不因这一步被排除。14 个 SDK 样例文件存在，根 tsconfig.json:76–77 包含这些路径，本次未运行类型检查。

对应页面与标签文档。[sdk](https://docs.pi.dev/latest/sdk) · [`packages/coding-agent/docs/sdk.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/sdk.md)

### security

核对信任 override、受保护资源、pre-trust 扩展、已保存选择、无 UI 默认拒绝、sessionDir 时序及上下文载入。容器与 OS 权限表陈述宿主假设；专用设备与平台运行验证仍另列。

对应页面与标签文档。[security](https://docs.pi.dev/latest/security) · [`packages/coding-agent/docs/security.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/security.md)

### session-format

第66行的“no id/parentId”应区分会话 ID 和树节点 ID。header.id 是必需的会话 ID，无 parentId，也不参与树；网页自己的第69行示例有 id。默认会话 ID 用 UUIDv7；节点短 ID 碰撞 100 次后才改用完整 UUID。删除先确认，仅可删除非当前会话；trash 不成功且文件仍在才回退 unlink。firstKeptEntryId 允许指向压缩项自身；旧压缩无 systemMessage 时只投影 summary。context_edit 作用于当前路径，raw 历史不改。模型累计数读所有历史，usage 在树 UI 过滤。尾部示例是对整洁输入的简易 switch，未列 context_edit 或 session_info，不代表真实读取器的错误行容错。

对应页面与标签文档。[session-format](https://docs.pi.dev/latest/session-format) · [`packages/coding-agent/docs/session-format.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/session-format.md)

### sessions

核对活动分支、持久化及缺失 cwd 的 Continue/Fork/Cancel 提示。会话分享的目标、失败回退和 bug export 仍需逐一核实。

对应页面与标签文档。[sessions](https://docs.pi.dev/latest/sessions) · [`packages/coding-agent/docs/sessions.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/sessions.md)

### settings

官网删去 tag 第174行 enableInstallTelemetry，仍有另一项 enableAnalytics。settings-defaults.ts:27–33,56–71 显示前者 true、后者 false，四个 notices 默认 false、缓存预热 idle、codemode inlineBudget=3000；settings-manager.ts:1463–1472 只更新选定 notice。项目设置与 agent 目录之间还受项目授权和仅全局字段约束。settings-defaults.ts:7–25 可核两个 queue mode、压缩和重试的分层常数。尚未逐项核跨平台滚轮加速、图片缩放、外部编辑器回退、所有资源 glob 和更新命令替换的运行行为。

对应页面与标签文档。[settings](https://docs.pi.dev/latest/settings) · [`packages/coding-agent/docs/settings.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/settings.md)

### shell-aliases

utils/shell.ts:26–28,90–98,108–198 验证显式路径，不存在即报错；Unix 依次 /bin/bash、PATH、sh；Windows 按 Program Files、Git 自报安装根、PATH。传统 WSL bash.exe 可用 -s 从 stdin 送命令，因此文中“通常 -c”有实际例外。settings-manager.ts:1004–1007 取值时 normalizePath，支持 ~。tools/bash.ts:115–140,277–305 每次新建进程，内置工具将非空前缀和命令用一个 LF 连接。AgentSession.executeBash 第 4023–4037 行也这样连接；交互层可先让扩展短路命令或传 operations。退出后前缀的环境变化随子进程消失。文内 shopt/source 和 alias 的效果由所选 shell、启动文件和本地配置提供，POSIX sh 没有这个保证；未启动机器上的 shell。

对应页面与标签文档。[shell-aliases](https://docs.pi.dev/latest/shell-aliases) · [`packages/coding-agent/docs/shell-aliases.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/shell-aliases.md)

### slash-commands

逐名比较文档命令和静态命令表。/llama 与 /mcp 是默认扩展动态加入；补全把静态、模板、扩展与启用的 skill 命令汇合。所有命令副作用尚未逐一配对。

对应页面与标签文档。[slash-commands](https://docs.pi.dev/latest/slash-commands) · [`packages/coding-agent/docs/slash-commands.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/slash-commands.md)

### tmux

terminal.ts:302–343,416–425 发 Kitty 查询，收到无 Kitty 的设备响应或零 flags 后才激活 modifyOtherKeys；keys.ts:967–1020 区分 CSI-u、xterm 报文与未修饰回车。tui/keybindings.ts:143–144 和 coding-agent/core/keybindings.ts:18–23,67–70 核对默认 Shift+Enter、Enter、Windows/WSL Ctrl+Q 及其他平台 Alt+Enter。文内键位验证遗漏运行状态：interactive-mode.ts:4717–4746 空闲时 followUp 实为正常提交，流式时才排队，压缩中另有队列。上游 3.5 CHANGES 确认新增 extended-keys-format；3.2 更新写明能接收两种形式、输出 CSI-u，因此 53 行把旧版本一概归为 xterm 形式并不准确。参见 https://raw.githubusercontent.com/tmux/tmux/3.5/CHANGES 与 https://raw.githubusercontent.com/tmux/tmux/3.5/tmux.1 。末行所引 https://github.com/tmux/tmux/issues/4749 是 lnav 中调色板字符泄漏，跟帖报告升级开发提交后消失；不能独自证明 Pi 在所有终端上的复现与修复。外部终端、配置重启和设备行为均未实测。

对应页面与标签文档。[tmux](https://docs.pi.dev/latest/tmux) · [`packages/coding-agent/docs/tmux.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/tmux.md)

### virtual-models

同版 Markdown 字节相同。virtual-models.ts:110–165 按分支回溯选择与最后一次成功响应；170–218 以 off、图文、未知限制 0 作为默认，目录后续出现同名物理 chat 时由虚拟模型覆盖。model-runtime.ts:1006–1034 拒绝注册时已存在的物理 chat；1045–1081 拒绝路由至未知、其他虚拟或无鉴权的目标，实际 thinking level 被 clamp。agent-session.ts:881–907 在物理请求前写入新状态，按 JS 引用身份比较；若窗口不足，压缩后继续原路由。suite/virtual-models.test.ts:305–344 断言 user、continuation、direct、两条状态记录与无状态 direct；test/virtual-models.test.ts:288–356 复核恢复与回退。页中“每条 assistant 消息标记物理模型”适用于成功调度；当路由本身失败时，错误消息仍可标记虚拟模型，见 virtual-models.ts:104–110 和 model-runtime.ts:1061–1068。footer.ts:240–246 打印实际路由，interactive-mode.ts:6945–6954 按实际使用的 provider/model 汇总费用；示例 jev-router.ts:103–108 在首次成功编辑后切换阶段。

对应页面与标签文档。[virtual-models](https://docs.pi.dev/latest/virtual-models) · [`packages/coding-agent/docs/virtual-models.md`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/docs/virtual-models.md)
