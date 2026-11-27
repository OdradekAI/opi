# 依赖、平台和发行输入

Pi v1.6.1 · `ef4a1cfcca62` · 静态分析

仓库根的 `0.0.3`、12 个直接包的 `1.6.1`、p3 的 `0.0.1` 分属不同 manifest。发布脚本从 `packages/` 取一级非私有包并排序；测试中的嵌套二进制副本没有发布资格。根 `build` 按明确顺序构建 11 个库和 CLI，不构建 p2、p3、p2-mac 或私有 evals。CI 把 coding-agent、Chord、Durable 单列，other 枚举余下一级包，另跑 MCP conformance。

| 单元 | 版本 | 发布 | 运行依赖中的本仓包 |
|---|---|---|---|
| agent | 1.6.1 | 公开包 | pi-ai、pi-schema |
| ai | 1.6.1 | 公开包 | pi-schema、pi-telemetry |
| chord | 1.6.1 | 公开包 | pi-schema、pi-telemetry |
| codemode | 1.6.1 | 公开包 | 无 |
| coding-agent | 1.6.1 | 公开包 | pi-agent-core、pi-ai、pi-codemode、pi-mcp、pi-tui |
| durable | 1.6.1 | 公开包 | chord、pi-ai、pi-codemode、pi-schema、pi-telemetry |
| env | 1.6.1 | 公开包 | chord、pi-durable |
| evals | 1.6.1 | 私有 | 无 |
| mcp | 1.6.1 | 公开包 | 无 |
| schema | 1.6.1 | 公开包 | 无 |
| telemetry | 1.6.1 | 公开包 | 无 |
| tui | 1.6.1 | 公开包 | 无 |

## 解析证据

表中条目数包含 lock 格式自己的根或工作区记录。npm 的定位键是锁文件内的安装路径，同名依赖可以落在不同位置。字段 `version/resolved/integrity`、`dependencies`、`optionalDependencies`、`os/cpu/libc`、`license` 应从相应锁文件读取；没有声明许可证或校验值的记录保留缺口。开发依赖、peer 和 optional 的直接声明按 manifest 收在 [单元清单](evidence/units.json)，所有锁的计数与固定输入收在 [依赖证据](evidence/locks.json)。

| 锁的作用域及源码 | 格式 | 条目 |
|---|---|---:|
| [apps/p2-mac/Package.resolved](../../../../.pi/pi-1.6.1/apps/p2-mac/Package.resolved) | SwiftPM | 1 |
| [apps/p2/plugins/envs/sandbox/host-package-lock.json](../../../../.pi/pi-1.6.1/apps/p2/plugins/envs/sandbox/host-package-lock.json) | npm lock v3 | 15 |
| [flake.lock](../../../../.pi/pi-1.6.1/flake.lock) | Nix | 3 |
| [package-lock.json](../../../../.pi/pi-1.6.1/package-lock.json) | npm lock v3 | 470 |
| [packages/coding-agent/examples/extensions/custom-provider-anthropic/package-lock.json](../../../../.pi/pi-1.6.1/packages/coding-agent/examples/extensions/custom-provider-anthropic/package-lock.json) | npm lock v3 | 2 |
| [packages/coding-agent/examples/extensions/gondolin/package-lock.json](../../../../.pi/pi-1.6.1/packages/coding-agent/examples/extensions/gondolin/package-lock.json) | npm lock v3 | 15 |
| [packages/coding-agent/examples/extensions/with-deps/package-lock.json](../../../../.pi/pi-1.6.1/packages/coding-agent/examples/extensions/with-deps/package-lock.json) | npm lock v3 | 3 |
| [packages/coding-agent/install-lock/package-lock.json](../../../../.pi/pi-1.6.1/packages/coding-agent/install-lock/package-lock.json) | npm lock v3 | 123 |
| [packages/env/daemon/Cargo.lock](../../../../.pi/pi-1.6.1/packages/env/daemon/Cargo.lock) | Cargo | 55 |

根锁用于重建整个 workspace；coding-agent 的 install-lock 单独约束正式安装器。示例的锁仅约束该示例，p2 的 sandbox host 有自己的锁。归档根锁去掉了 30 个上游条目的 libc 限制，涉及按平台选择的可选包。已核对包路径集合、版本和 integrity 字段；实际安装选择需用相应包管理器和 Linux libc 组合验证。

Nix 在构建时按 `nix/model-catalog.json` 下载固定 typed catalog，校验 SHA-256，再 hydrate、offline build 并用本地 tarball 覆盖 install-lock 中的内部包。在线 API 返回的 1,851 项分属 43 个 provider，摘要与 pin 相同。生成器只处理当前 provider 列表，先写临时目录，验证后替换数据目录；删除旧目录与 rename 之间存在失败窗口。`validateOnly` 仅做暂存验证。Nix 表达式还固定 Node 22、fd、ripgrep，Linux 引入剪贴板工具和 XCB。flake 声明 Linux/macOS 各两种架构，Nix CI 构建矩阵只有 Linux 两种和 Apple Silicon。

`pi-env` 的独立 Cargo crate 版本为 0.1.0，2024 edition。Windows 通过 windows-sys 使用 Job Object 等系统接口，Unix 使用 libc。发布工作流产出两种架构的 Linux musl、Android、Darwin 和 Windows daemon。TUI 的平台组件另由各系统源码、构建脚本与预编译 Node addon 配合。p2-mac 依靠 SwiftPM 的 Sparkle 2.10.1，固定 revision 见上表。p2 语音服务 Dockerfile 指定 Python 3.12、sherpa-onnx、onnxruntime、NumPy 等版本并在构建时获取权重，其中有移动的模型引用。

根 LICENSE 声明 MIT；`packages/schema/THIRD_PARTY_NOTICES`、各锁的许可证字段和随附原生/字体/模型资料各有自己的来源。包图表述 Pi 的依赖关系，尚待逐一核查第三方内部实现和独立再分发条款。
