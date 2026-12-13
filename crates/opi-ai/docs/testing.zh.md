# 离线测试 SDK 接入

[English](testing.md) · [SDK 快速开始](../README.zh.md#快速开始)

## 从脚本生成事件流

把 `test_support::faux::FauxProvider` 注册到应用使用的 `Models`。关闭默认
features 后仍可使用 Faux。默认模型是 `faux:faux-1`，可以从脚本化助手消息
生成文本、思考和工具参数增量。工厂执行前，响应回调会收到一条空标头的合成
200 响应。所有处理都在进程内完成。

用 `FauxResponse::factory` 根据选中的模型、请求或已发生的调用生成响应。
`set_responses` 替换队列，`append_responses` 在末尾追加。同一供应商的克隆
共享队列和计数。调用在分派时取走一步，队列耗尽时返回类型化流错误。
把 `FauxOptions::token_size` 的两端设为相同值可复现 ASCII 文本分块。

Faux 从会话历史估算用量，并按非空会话 ID 计算缓存读取和写入。同一供应商及其
克隆最多保留 1,024 条提示，提示与会话键的 UTF-8 数据合计最多 8 MiB。每次
写入重新计五分钟，达到上限时先淘汰最早写入的条目。提示与键超过字节预算时
跳过保留。`CacheRetention::Disabled` 跳过缓存读写。

等待 `Models::cleanup_session_resources(Some(session_id))` 清除指定会话的提示，
传 `None` 清除已注册 Faux 供应商的全部提示。同一个供应商句柄登记在多个集合时，
清理会作用于共享的缓存。清理后，已经由 Faux 分派的工厂仍可返回结果，对应写入
不会重新填充已清除的会话。

模拟响应的费用为零。使用 `Models::submit_deferred` 可以在同一个 Faux API 上
向任一已声明模型提交延期请求。句柄绑定提交时的模型和上下文。每次显式取回检查
一次状态，`pending_fetches` 在零等待和正等待预算下均按调用次数计数。首次就绪
取回时执行工厂并使用当时的缓存，后续就绪取回共享该结果。

远端取消须使用原作业的准确句柄。将句柄改成同 API 的另一个模型会被拒绝。
本地取消取回保留作业及工厂输入，可以再次取回。会话清理保留待定作业和已计算
结果。待定工厂在结算或作业取消前持有已准备的输入，纯值响应在提交后仅持有
回复和计量所需输入。

移除供应商会解除其路由。重新注册同一个仍存活的 Faux 实例可继续使用保存的
句柄。最后一个供应商所有者释放时会回收其余作业、结果和取消记录，句柄数据
可以单独保留。
同一集合中的不同供应商需要各自的 Deferred API ID。遇到冲突时，注册会在修改
路由前返回错误。

## 模拟一次响应

用 `test_support::MockProvider` 模拟模型事件，并运行应用原有的请求和响应代码。
`single_route_collection` 会准备一个可发起调用的 `Models`，附带测试用凭据
和一条 `mock-model` 聊天记录。

把下面的测试加到快速开始的 `src/main.rs`，再运行 `cargo test`。

```rust
#[cfg(test)]
mod tests {
    use opi_ai::message::assistant_content_text;
    use opi_ai::test_support::{MockProvider, single_route_collection, text_response};

    #[tokio::test]
    async fn reads_a_scripted_reply() {
        let provider = MockProvider::new("test", vec![text_response("ready")]);
        let models = single_route_collection(Box::new(provider));

        let reply = super::ask(&models, "test", "mock-model", "Is the build ready?")
            .await
            .expect("scripted reply");
        assert_eq!(assistant_content_text(&reply.content), "ready");
    }
}
```

每次预期的调用尝试对应一组响应事件。要测试错误或取消，用
`MockProvider::new_with_errors` 配合 `MockResponse::EventsThenError`
或 `HangingUntilCancelled`。延迟响应流程可用 `ScriptedDeferredBackend`
模拟等待中和已就绪的结果。

需要验证端点路径、请求头或请求体时，可以使用本地 HTTP 测试服务。
crate 的测试指南包含这些测试和外部包验证的运行方法。[贡献者测试指南](../tests/README.zh.md)
