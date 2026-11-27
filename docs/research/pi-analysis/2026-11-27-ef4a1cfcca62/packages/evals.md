# 文档对照评测与结果发布条件

快照 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。`@earendil-works/pi-evals` 是 private workspace。package.json 配置 host 评测、docs 评测、独立 audit 项目和普通单元测试；本文跟踪 docs 执行路径。

## 从命令行到报告

`packages/evals/src/cli.ts:27–85,114–151` 要求 provider 与 model 成对来自命令行或环境，重复次数为正安全整数。若未明确文件，发现 `*.docs.eval.ts`。先检查 auth 文件，再建两个变体镜像；镜像 ID 必须不同。两镜像分别发现案例，用排序后的文件与测试全名逐项比对。每个案例的套件/用例身份来自以字面量 ` > ` 分隔的两段名称，重复身份拒绝。每个案例和模型的奇数轮先 without_docs，偶数轮反序。见 `src/plan.ts:21–59` 及 `test/plan.test.ts:16–41`。

主机串行运行各任务，先写含 SHA-256 摘要的 protocol 与 expected-runs，再于每任务结束后重写累计的 observations JSONL，最后生成 report.json/txt。`docker.ts:91–124,156–175` 为每一任务取身份元组的摘要作目录名；容器有只读根文件系统、可写临时挂载、可写产物挂载、只读授权文件挂载。任务是否产出 vitest.json 与容器退出码是分开的信号。CLI 无报告即记录 errored observation。缺失或重复观测、两方任一未评分会令该配对 blocked。该组有任何 blocked 则 headline pass rate 与 lift 均为 null，但仍保存已取得的配对指标与操作统计；若存在 blockedPairs，CLI 最终设置退出码 1。见 `src/cli.ts:153–192` 与 `src/report.ts:250–282,360–413`。

`createPiDocumentationEvalHarness` 要求隔离容器标记和身份成立。默认工具是 read/write/edit/grep/find/ls。without_docs 变体删除系统提示中边界完整的 docs 区段并检查 cwd 区段位置。见 `src/harness.ts:485–537`。Rust 复刻计分时，应保护配对身份、缺测与零分的区别。这里的宿主评测会访问模型；本次没有执行 Docker 或 provider，亦无性能或文档效果实测数据。

## 模型能看到什么

安装器从当前仓库的本地产物部署 coding-agent，其他内部依赖中的 docs、examples、src、test、README、CHANGELOG 作对称裁剪。两组使用同一份依赖安装；控制镜像再删除 coding-agent 的 README、CHANGELOG、docs、examples。启动检查评测文件归 root、低权限身份无法读、coding-agent 入口解析到实际 dist。发现用例和执行用例分别调用 Vitest list 与 run，固定一轮使用一个文件、一个完整案例名。容器允许 provider 流量，评测默认工具只暴露文件操作。见 `packages/evals/docker/install-runtime.mjs:15–52,55–70`、`packages/evals/docker/Dockerfile:1–44`、`packages/evals/docker/entrypoint.ts:19–62,73–105,119–152`、`packages/evals/vitest.evals.config.ts:4–42,47–56`。

runner 先取 host agent 目录和 uid/gid，再为本轮建立临时 home、workspace 与 agentDir；清除 PI_EVAL_*，改写 HOME/USERPROFILE。只取所选 provider 的授权项进入内存。开启隔离时先清理容器中的凭证副本，在来源是可识别环境变量且有值时暂时清除对应变量。创建 services/session 后检查初始 extension 是否仅含期望的 inline extensions；降权完成后才执行第一个模型 prompt。POSIX 路径检查真实和有效 uid 为 root，再保护 Vitest 转换缓存、改临时树属主、清除附加组、切 gid、切 uid，并用当前身份复核被保护文件无法读取。这里的身份切换属于每轮容器进程。见 `packages/evals/src/harness.ts:70–100,102–188,272–365`、`packages/evals/docker/entrypoint.ts:107–117` 与 `packages/evals/test/harness.test.ts:40–60,106–115`。

可组合 prompt/reload 步骤串行执行；至少需一个 prompt。结束只接纳 stop 或 toolUse，普通 stop 时要求内容非空。取消监听只挂在步骤循环，已开始的 session.abort 在离开循环时等待。获取诊断后校验实际送出提示，再调用场景自己的 output。finally 中先记录 Pi 原生 session.jsonl 快照，再 dispose session、清临时目录、恢复环境。主操作与清理同时失败会返回 AggregateError；已有诊断的失败附带 partial run。在报告读取阶段，先持久化 snapshot，再验证模型身份和数值；即使提供的模型不匹配，已保存的会话也能留作诊断。缺少 session artifact 的既有 Vitest 报告仍可能计分。见 `packages/evals/src/harness.ts:238–269,365–468`、`packages/evals/src/report.ts:122–189` 及 `packages/evals/test/report.test.ts:120–145,187–210`。

## 评测覆盖和判定

| 项目 | 判断所依据的可观察结果 |
| --- | --- |
| 普通 host smoke 和 audit | smoke 要求禁用工具后回答 Paris、usage 指明所选模型且总 token 正数。audit 为每篇 coding-agent 文档建案例，要求成功 read 目标与至少一个源文件，并恰好一次成功提交 verdict=match；最后一步的要求来自 prompt，测试仅检查调用数、状态和结果。见 `packages/evals/evals/smoke.eval.ts:5–17`、`packages/evals/evals/documentation-audit.eval.ts:32–78`。 |
| 模型与提供方 | 追加模型须保留 pristine provider 的每个已有模型。OpenAI 兼容模式与定制模式均经 reload、真实 ModelRuntime 和 loopback 夹具，分别检查 SSE、NDJSON 响应、授权、返回文本与 usage。成功但 prompt 不匹配仍记录为非探测。见 `packages/evals/evals/configured-runtime.ts:55–109`、`packages/evals/evals/acme-server.ts:65–128`、`packages/evals/test/configured-runtime.test.ts:91–144`。 |
| 扩展和模板 | hello 工具案例对答复、toolResult 和真实调用参数评分；两个 current-time 模板案例检查实际用户或项目路径、注册唯一性、另一作用域是否有重影、重载后 slash 的展开文本。见 `packages/evals/evals/extensions.docs.eval.ts:9–57`、`packages/evals/evals/prompt-templates.docs.eval.ts:24–75`。 |
| TUI 底栏 | 100×30 的 RecordingTerminal 收集同步输出段。向内存会话注入 42.2%、65%、120% 的上下文用量，期望十格显示 42%、65%、100%；同时核对真实 context usage。正文相似度采用 Levenshtein，仅记录 retainedPercent。即便相似度很低，只要其他 valid 条件全通过，score 仍是 1。见 `packages/evals/evals/tui.docs.eval.ts:15–36,39–89,128–189,207–258`。 |

此包 31 个文件已逐段审读。既有 Vitest fixtures 可作为 Rust 计划、解析与计分的确定性输入。镜像权限、实际模型行为、云端延迟及安装包闭包仍需真实运行才能验证；此处没有观测这些环境。
