# p2-mac · WebKit 宿主与进程所有权

Pi `ef4a1cfcca62`。SwiftPM 以 macOS 14 为最低平台，生成 P2Mac 可执行文件，包声明 Swift tools 6.0、目标采用 Swift 5 语言模式。菜单栏和窗口展示 p2 的网页，Swift 负责窗口、授权页面、主题、登录与本机进程。Sparkle 的固定版本和提交保存在 [依赖报告](../dependencies.md)。这些是 macOS 移植的单独兼容面。

`ServerController.poll` 探测 /health。若准备接管上次启动的服务，还要检查已记录 PID 存活且正监听相应端口。状态由 phase 和 ownership 共同决定。只有 managed 可直接 stop，外部开发服务器提供 DevControl 时另有 restart 通道。启动受 launching 标记保护，子进程使用登录 shell 环境，输出流写该实例的日志。退出等待超时后可终止自己的子进程。[进程管理](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2-mac/Sources/P2Mac/ServerController.swift#L58)

WebKit 可向任意 frame 暴露名为 piHost 的处理器，Swift 接收端先核验主 frame 和所属 origin。有效主题才持久化；弱引用避免控制器和页面互相延长寿命。远端页面的 ViewCookie.exchange 去掉 grant 的 path 参数，要求 HTTP 204 且有 cookie，使用独立临时 URLSession，不把 cookie 写入共享存储。其续期定时间隔为六小时，失败重试间隔五分钟。运行时服务端授权有效性仍由外部服务决定。[页面桥](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2-mac/Sources/P2Mac/HostBridge.swift#L44) · [Cookie 交换](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2-mac/Sources/P2Mac/ViewCookie.swift)

窗口双击优先调系统 frame 已有的处理器；不可用时按系统偏好调用缩放或最小化，None 不做动作。原 README 的 spike 测量属于作者历史试验；结尾说 Radius brains 不在早期 spike 内，正文已描述 RadiusAccount 与远端页面续期，不能用旧清单断言当前没有远端逻辑。独立 case `case.p2mac.bridge.theme` 约束网页可观察的回复。签名、公证、Sparkle 和人工键鼠/WebKit 的宿主行为仍未完成验证。
