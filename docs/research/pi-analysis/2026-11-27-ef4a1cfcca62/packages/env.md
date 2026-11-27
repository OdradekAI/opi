# env · 连接代际、二进制帧与远程环境

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

包导出 SSH 部署和主机密钥接口、Connection、RemoteExecutionEnv、进程、终端与 watcher 句柄。Rust daemon 是独立 Cargo 单元，manifest 名 pi-env，crate 版本 0.1.0，npm 包版本 1.6.1。daemon/Cargo.toml 分平台依赖，sys/unix.rs、sys/windows.rs 分别承载平台操作。发布包声明可含 bin，开发时 build:daemon 用 Cargo；TS 常规 build 单独编译客户端。

## 请求、生命周期与失败

`packages/env/src/connection.ts:229–289,332–399` 的 Connection 在首次调用才启动一个进程并握手。同步标记绑定本次 token，然后 hello 协商 protocol=1；失败的启动不会缓存到下一次重试。client 每 5 秒 ping，收到任何字节刷新 lastSeen，超过 30 秒沉默收束；启动会话等待有独立 60 秒超时。info 的 signal 在启动时只取消该等待，共用启动继续。已发送请求收到取消时，先发 cancel 帧，等待最多 1 秒。宽限期内 daemon 仍可交付结果。超时则只移除此 ID 并拒绝，迟到响应丢弃。见 `connection.ts:13–24,291–325,466–477`。

已就绪 daemon 的 exit 足以结束会话，即使后代仍持有管道。清除 ready 和在途请求、结束 stdin，并给未决请求返回失联错误。新请求可重连，有 session 参数的老句柄先匹配代际，失配直接 lost。显式 Connection.close 永久关闭这个 Connection。断线时远端写入有无发生需独立核对。`connection.ts:254–270,366–371,401–414`，`test/connection.test.ts:208–222`。

## 分帧与行接口

`src/connection.ts:119–132,416–476` 和 `daemon/src/frame.rs:5–99` 定义方向不同的编解码器。大端 u32 长度后依次是 u8 类型、u32 请求 ID、u32 JSON 字节数、UTF-8 和原始 payload。体长 9 至 16 MiB，含头的整帧比该体长多 4 字节。TS 写 JSON 时将值中的孤立 surrogate 规范为 U+FFFD；结果 payload 复制到独立 Uint8Array。Rust 的零长 JSON 映成空对象，坏 JSON 映成 Null 交给上层；TS 接收端遇到空/坏 JSON 或非对象整条连接失败。Rust 读长度头时遇到 UnexpectedEof 会返回 None，即使只收到了部分前缀；长度有效而 body 不全时返回 I/O 错误。复刻需要分别对两个方向做分片验收。

`src/remote-env.ts:294–345` 中 readLine 用位置读和增量 decoder，以 LF 标终止。每次 read 完再次检查 abort，在更新 offset 前可放弃本次字节。没有 LF 的最后文本标 terminated=false；下一次返回 undefined。1.6.1 为超长行改为只扫新增分块；见 CHANGELOG:3–7。契约 `env.transport.session`、`env.frame.binary` 使用受控假会话与内存字节，不需远端系统。

协议文档还区分 Unix 进程组、Windows job object 及其后代回收范围。本文已核对 TS 连接与 Rust 帧边界；Windows PTY、SSH 部署和主机密钥、输出窗口和各文件操作仍需追到平台实现与差分测试。
