# 信任、数据流和隔离边界

Pi `ef4a1cfcca62`。本页描述本版授予的权限和应保留的防护语义。上游以执行 Pi 的本地用户为基本权限边界。模型输出和仓库文本可能影响后续操作，扩展是加载进进程的代码。主要资产包括会话、provider 凭据、进程环境、工作目录、MCP 会话、P2/P3 的本机身份与持久化数据。[上游安全模型](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/SECURITY.md)

| 数据从哪里来 | 代码作出的决定 | 复刻应怎样观察 |
|---|---|---|
| cwd 中的项目配置和资源 | 显式 trust override 优先。空目录自动选择时仍尊重已保存的拒绝。需授权的资源走 pre-trust 扩展、已有决定、策略与 UI。sessionDir 在最终信任结果前参与会话定位，AGENTS 上下文另由 context 配置控制。 | 给有/无受保护资源的临时目录分别设置保存决策与无 UI 的 ask，比较资源加载和 SDK 对外的状态。`coding.trust.resolution`、`coding.cli.sdk-resources`。 |
| 扩展工厂、工具回调及传入的 session context | Jiti/宿主映射为扩展提供 Pi SDK 与 Node 能力；会话切换使部分旧 context 操作失效。用户安装的扩展、CLI 的显式扩展、QuickJS 脚本有不同的宿主能力。 | 原样加载无害的 hello 和 with-deps，再让扩展保留旧句柄，观察注销、结果及资源释放。`extension.npm.duration`、`coding.extensions.session-generation`。 |
| QuickJS 内的脚本、间接 tool 与 MCP | 脚本只能通过提供的绑定发起宿主操作。已发生的文件操作、工具响应与 codemode store 的提交分别追踪；MCP HTTP session-expired 和普通重试的规则不同。 | 以纯内存受控工具捕获取消、重复调用次数、出错前已提交的内容，检查权限决定仍由宿主拥有。[Codemode](packages/codemode.md) · [MCP](packages/mcp.md) |
| Provider auth、模型身份、诊断和本机会话 | 提交给相应 provider 的请求、写入本地 JSONL、安装/update 遥测与 opt-in analytics 是不同数据流。标签保留 enableInstallTelemetry，并允许 PI_TELEMETRY 覆盖。 | 对替身 fetch 检查各类请求、身份头与设置组合；正式 key、用户会话和真实网络请求均非验收输入。`coding.telemetry.attribution`。 |
| p2/P2Mac 的页面和进程 | p2 仅启动单一数据目录 owner；WKWebView bridge 对消息来源独立判断。P3 的本地私有目录、SQLite 权限和 worker principal 也需要各自校验。 | 测主 frame 与子 frame 的主题回复，比较状态是否变动；验证旧实例/worker 的退出不会误关闭外部实例。[p2-mac](units/p2-mac.md) · [p3](units/p3.md) |
| 发行包、原生组件与模型资料 | 包选择、依赖锁、预编译件和动态模型目录各有身份。发行源 tar 的 SHA-256 已核对；Nix typed catalog 的字节也已单独与 pin 比对。 | 安装器验收需恢复正确平台与锁，至少区分 root lock、install-lock 与当前宿主已经存在的 node_modules。[归档证据](evidence/archive-comparison.json) |

尚未穷尽会话导出/分享的每一种上传、远端 OAuth 与 SSH 的平台凭据后端、所有插件的权限规则和第三方依赖公告。本报告没有进行主动攻击测试或给出安全认证结论。
