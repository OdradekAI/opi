# Codemode 的宿主执行、分支存储与确定性重放

快照 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。包运行脚本并把工具调用交给宿主。包 manifest 分出默认 Node worker、portable、Cloudflare、worker、声明和源码入口，QuickJS WASI 依赖锁在 3.6.2。会话选取可调用工具、共享 worker 配额、持久化和向模型展示的输出由 coding-agent 扩展组装。

## 两种运行入口

`CodemodeSandboxBase.execute` 对工具表取快照，每次新建 Execution 与独立 VM。库默认超时 300,000 ms。脚本异常进入结果 `ok:false`，close 后再 execute 则返回拒绝的 Promise。`start` 在调用时校验非负有限起始时间、32 位无符号种子及工具别名唯一性，默认无限超时；调用者提供执行声明、接收调用、使用 `deliver(seq,now,id,outcome)` 作答。已关闭时 start 同步抛错。见 `packages/codemode/src/runtime/execution.ts:49,460–573`。

受控运行中应答可先到后处理。序号须为未用的正整数；时间须有限，调用必须仍待决。序列化返回值发生在登记序号和删除待决调用之前，无法序列化可用有效答案再试一次。原测试给 a 先送 seq=2，再给 b 送 seq=1，脚本实际期望的完成顺序是 b、a。VM 指纹、种子、虚拟时间与调度均属于重放条件。见同文件 260–298、519–555，`packages/codemode/test/deterministic.test.ts:159–177`。

## 完成、取消与计费边界

Execution 先安装定时器和取消监听器，再启动 VM。通道返回前产生的回复暂存。第一个终止事件决定结果，后续消息被忽略。超时、取消、崩溃、脚本报错均可保留此前已产生的 output 与 calls。finish 向未完成调用发 abort，随后清理待决记录。主机已完成的外部工具副作用没有回滚机制。成功结果携带可序列化的 storeWrites；扩展从活动分支构造输入 store，成功且有写入时追加自定义会话条目，失败时只呈现错误输出。见 `packages/codemode/src/runtime/execution.ts:206–257,330–447` 和 `packages/coding-agent/src/extensions/codemode/execute.ts:603–641`。

默认 Node launcher 每次对同一 WASM 模块启动独立 worker/VM。stop 先设置共享 interrupt 标志，再请求 terminate 和 unref。执行结果可以先到达，真正退出时才释放 worker 配额。原测试让 terminate 持续待决，检查一次终止请求、已取消的工具和仍可读取的 partial 输出。扩展在进程范围 FIFO 调度，默认同时 2 个，`PI_CODEMODE_MAX_WORKERS` 每次读取，只接受正整数。等待至多 60 秒且计入脚本 deadline。分配后迟到的启动还需核对预留资格。见 `packages/codemode/src/runtime/host.ts:20–73`、`packages/codemode/test/worker-lifetime.test.ts:71–149`、`packages/coding-agent/src/extensions/codemode/execute.ts:58–110,554–610`。

**Rust 约束。** 将脚本完成、宿主工具收到取消、执行器实际退出分开记录。若在结果返回时解锁 worker 配额，延迟退出可能突破进程并发上限。若等待所有外部工具退出才返回，调用方观察到的取消延迟又会改变。

## 第一行 options 与数字边界

`parseCodemodeSource` 扫描后的任一非首行以 `// @options:` 开头都会报带行号的错误，扫描按 LF 切分。合法首行被替换为空行，以保留脚本原始行号。只有 max_output_tokens 和 timeout_ms 被接受；前者允许 0，需为非负 JS 安全整数，后者限于 1 至 2147483647。Rust 解析器需保留数字边界和换行行为，错误发生在启动 VM 之前。实现与测试见 `packages/codemode/src/source.ts:52–94,101–124`、`packages/codemode/test/source.test.ts:13–43,48–76`。

## 后端如何中断工作

| 后端 | CPU 持续运行时 | 等待宿主工具时 | 停止的可观察时点 |
| --- | --- | --- | --- |
| Node worker | 另一线程的宿主可触发 deadline，设置 SharedArrayBuffer 中的中断位并请求 worker 终止。 | 宿主取消正在等待的调用。 | 返回结果与 worker 真正退出可相隔一段时间；进程生命周期还取决于运行时。 |
| Inline | QuickJS 回调累计轮询。默认允许 100,000 次，下一次得到 timeout。执行时一般栈限 256 KiB，独立 worker 默认 512 KiB。 | 当前线程让出后挂钟与外部取消监听可运行，已用轮询数继续累加。 | 回调先排入 microtask，避免在 VM 正在跑时重入；已收到终态后的轮询会要求中断。 |
| Remote | runner 复用 inline VM，预算取客户端请求与服务端允许值的较小者。可选的 VM 堆上限也在服务端钳制。 | 每次执行打开一个 RPC，工具仍在调用方运行；调用方取消时给等待中的 exchange 回 stop。 | 调用方得到结果后，下个交换点才能通知正在计算的远端。纯计算终止还取决于本地轮询或部署平台限制。 |

QuickJS 对指令自行轮询，VM 清理 promise jobs 时再每 50 个检查一次。将 timeoutMs 设为 Infinity 仅停用宿主挂钟。Cloudflare 示例的 CPU 配额为 60,000 ms，Durable Object 默认每次 VM 堆上限 32 MiB、轮询 100,000 次，三者的单位和生效方各异。Cloudflare 服务端在达到 1,000 条或 1,048,576 个输出字符时刷批，call、idle 和终态也能让已有输出随同送出。5000 次 console 输出的测试期望最多 6 批，静默提前结束的 RPC 为 sandbox error。见 `packages/codemode/src/runtime/inline.ts:39–111`、`packages/codemode/src/runtime/vm.ts:153–179,238–250`、`packages/codemode/src/runtime/remote.ts:88–119,135–192,199–263`、`packages/codemode/src/cloudflare.ts:31–38,61–75`、`packages/codemode/examples/cloudflare/sandbox/wrangler.jsonc:9–12` 和 `packages/codemode/test/portable.test.ts:36–158`。

## VM 可见值与格式

手写的 `PRELUDE_SOURCE` 在每台新 VM 初始化时执行，宿主另行解码跨界消息。图片接受 base64 数据，删除空白后从前导字节识别 PNG、JPEG、GIF、WebP；传入声明 PNG 但字节是 WebP 时输出 MIME 为 image/webp。输出计数按 JS UTF-16 长度对 text、console 和图片 data 累积，限 16,777,216 个单位、100,000 项。第一次超出即结束脚本并保留此前的输出；脚本内部捕获该异常也无法把结果改为成功。工具与 globals 均在宿主端执行，只有工具记入 calls。普通 execute 中别名冲突保留先声明者；手控 start 对重名预先报错。README 的 globals 示例 `image(ref)` 占用保留名，注册会被 checkGlobals 拒绝。见 `packages/codemode/src/runtime/prelude-source.ts:34–48,199–225,344–357,378–430`、`packages/codemode/src/runtime/execution.ts:49–62,152–165,516–553`、`packages/codemode/test/sandbox.test.ts:97–130,318–341,489–503,640–668`、`packages/codemode/README.md:47–55`。

store 对键和值的 JSON 长度以 UTF-16 单位计量，单值上限 262,144，总量含所有键为 1,048,576。写入 undefined 记为删除；读到的是重新解析的副本，之后原地修改不影响 store。exit 成功保留写入，脚本失败可保留输出。无待决宿主调用且 promise jobs 耗尽的未完成脚本在 drain 当下失败，无须等到 deadline。见 `packages/codemode/src/runtime/prelude-source.ts:275–334,433–443,477–522`、`packages/codemode/src/runtime/vm.ts:238–250` 和 `packages/codemode/test/sandbox.test.ts:206–228,423–470,577–591`。

重放初始化的 WASI 墙钟由 seed 导出，随后实时时钟与单调时钟分别取逻辑时间以及相对 startedAt 的差值；收到倒退的时间取较大值。确定性模式固定 UTC，关闭 WEAK_REF；started 指纹包含两个引擎版本、预加载源码按 UTF-16 计算的 8 位十六进制 FNV-1a、确定性格式版本、堆栈与轮询限制。只匹配脚本和工具回复不足以判定可重放。见 `packages/codemode/src/runtime/vm.ts:69–123,160–180,201–227,310–321` 和 `packages/codemode/test/deterministic.test.ts:356–410`。

`renderDeclarations` 输出供模型阅读的 TypeScript 声明。局部 JSON Pointer 做 URI 与 ~0/~1 解码，递归、远端、错误转义或超过全次渲染 32 次展开的引用降为 unknown。对象属性排序，重复 union 成员合并；有字符预算时先去掉约束标签再尝试渲染，仍过长则整个类型降为 unknown。工具输入默认预算 16,000 个单位；单个过长标签会省略。给整数 n 最小值 1 的对象预算 20 和 10，原测试分别期望单行对象和 unknown。见 `packages/codemode/src/declarations.ts:7–33,45–113,125–204,264–329` 及 `packages/codemode/test/declarations.test.ts:185–213,231–247`。

### 复刻验收范围

本次逐段审读包内全部 35 个文件，包括 worker fixtures、三后端共用的行为测试、两份 Wrangler 配置和历史记录。Rust 实现可先等价比较 JSON 结构、字节序列、可见事件偏序和执行器归属，再以真实 Node、Bun 或 Workers 任务验证系统调度。QuickJS WASM、云平台运行时、真实 worker 退出延迟和跨部署资源消耗仍是包外条件。
