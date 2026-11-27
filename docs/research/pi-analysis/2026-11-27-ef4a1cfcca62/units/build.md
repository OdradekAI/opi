# 根工具、CI 和发布

Pi `ef4a1cfcca62`。根 workspace 包含 12 个一级包、两个 npm 应用以及四个明确声明的嵌套示例。p2-mac 是 SwiftPM 应用。141 个 package.json 还包括插件、fixtures 和安装器专用清单。根 README 列出的包是介绍性选集。仓库中的 Rust daemon 在 packages/env/daemon，macOS、Linux 与 Windows 的 TUI addon 在 packages/tui/native，p2 还带 Python 语音服务、终端 WASM 与浏览器资源。[独立单元及归属](../evidence/units.json)

`scripts/package-workspaces.mjs` 递归枚举 manifest 用于开发工具，忽略 dist 和 node_modules。`scripts/release-packages.mjs` 仅枚举一级非 private 包。两者的路径集合不同，回归测试明确要求忽略嵌套的旧二进制副本。build:offline 仍需要已准备的 model data；标签 Git tree 没有生成的 providers/data，用户归档也没有。经 SHA-256 核验的发行源 tar 带 44 个额外文件，分别为各 provider 的数据与 manifest。启动脚本按归档属性使用 CRLF。下载过的发行 tar 只作字节检查。部署、安装或发布均无执行记录。[发行源归档脚本](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/scripts/create-source-archive.sh) · [归档与标签的逐项对照](../evidence/archive-comparison.json)

CI 在 Linux Node 22 上分流测试，另有 env daemon、Nix、独立二进制、p2 cloud、p2-mac nightly 等工作流。test.sh 以 env -i 建临时 home 和 npm/git 设置，保留指定平台变量和 Rust 工具链的位置，退出时检查目录归属后清理；它表达上游测试的隔离条件。脚本及 fixtures 仅作静态取证。仓库自身的 .pi/extensions、prompts、skills、.husky 和 GitHub 维护流程保留在清单内，属于这个源码项目的开发环境，不能直接推导发布 CLI 的默认行为。[根测试脚本](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/test.sh) · [依赖与平台](../dependencies.md)

macOS Intel 在 flake 中独立固定 nixpkgs，Nix CI 实际构建三种平台并在 Linux x64 评估所有系统。最终平台验收应包括构建和真实启动。外部权重/服务、发布签名验证和全部辅助脚本的分支仍需独立核对。
