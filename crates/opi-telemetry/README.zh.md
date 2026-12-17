# opi-telemetry

[English](README.md)

在 Rust 代码中记录操作耗时、事件和指标。把 `TelemetryContext` 传给需要观测的操作，即可用内存记录器在本地查看结果。调用方也可以传入 `TelemetryContext::noop()` 关闭记录，或接入应用已有的 tracing 订阅器。

## 记录第一条追踪

如果你的二进制项目与 `opi` 源码仓库同级，可在 `Cargo.toml` 中加入本地 `0.9.0` 依赖。下面的内存记录示例使用默认功能，可以离线运行。

```toml
[dependencies]
opi-telemetry = { path = "../opi/crates/opi-telemetry" }
```

把程序保存为 `src/main.rs` 并运行 `cargo run`。输出中，`search` 下面有一个子操作 `index.lookup`，子操作里记录了 `cache.hit` 事件。**Span** 表示一段有起止时间的操作，**事件**记录这段操作中某一时刻发生的事。

```rust
use opi_telemetry::{Attributes, SpanOptions};
use opi_telemetry::memory::Recorder;
use opi_telemetry::render::render_trace;
use opi_telemetry::store::TraceQuery;

fn main() -> opi_telemetry::Result<()> {
    let recorder = Recorder::default();
    let request = recorder.context().start_span(SpanOptions::new("search"))?;
    let lookup = request.context().start_span(SpanOptions::new("index.lookup"))?;
    lookup.span().add_event("cache.hit", &Attributes::new())?;
    lookup.finish(None)?;
    request.finish(None)?;

    for trace in recorder.find_traces(&TraceQuery::default()).traces {
        println!("{}", render_trace(&trace.spans));
    }
    Ok(())
}
```

想看怎样给 span 加属性并检查它是否结束，可在仓库根目录运行 `cargo run -p opi-telemetry --example record_request`。[示例源码](examples/record_request.rs)

## 传递上下文并结束 span

- 让执行业务的任务持有 `start_span` 返回的 `SpanOwner`。用 `owner.context()` 创建子操作。其他组件需要追加事件或属性时，可传给它们 `owner.span()` 的克隆。
- 成功时调用 `finish(None)`。出错时可用 `finish(Some(ErrorStatus { name, message }))` 记录错误。显式设置的 span 状态优先。直接丢弃 owner 会让这条记录停留在未结束状态。
- 同步工作可放在 `context.in_scope(|| ...)` 中，异步工作可用 `context.instrument(future).await`。任务做完后由持有者结束 span。
- 使用内存适配器跨进程追踪时，将 `owner.context().inject()?` 生成的映射随请求发送。接收方通过 `recorder.extract(carrier.as_ref())` 恢复父上下文，再创建子 span。两个操作有关联、又各自有父节点时可使用 `SpanLink`。

## 记录指标和查询追踪

用计数器统计缓存命中总数，用可增减计数器记录当前活跃的搜索数，用直方图记录延迟分布。三者都通过上下文取得。

```rust
use opi_telemetry::{Attributes, InstrumentDefinition, MetricKind, TelemetryContext};

fn record_hit(context: &TelemetryContext) -> opi_telemetry::Result<()> {
    let hits = context.metrics().counter(
        InstrumentDefinition::new("search.cache_hits", MetricKind::Counter),
    )?;
    hits.add(1.0, &Attributes::new())
}
```

`Recorder::find_traces` 返回已结束的 span。用 `TraceQuery` 设置筛选条件，或用 `get_trace` 按已知追踪 ID 查询。读取下一页时，沿用相同的筛选条件并传入上一页的游标。`find_metrics` 用于查询指标。记录器在其生命周期内把数据保存在内存中，适合测试和有明确结束时间的诊断。

## 观测模型请求

发送 `opi-ai` 请求前设置 `request.telemetry_context = Some(recorder.context())`。如果模型请求属于更大的操作，可以传入父 span 的 `context()`。

通过 `Models` 发出聊天请求后，可以在追踪中看到 `pi.ai.request`。获取延迟结果时会看到 `pi.ai.poll`。如果自行驱动底层 `ChatStream` 或已准备好的原始请求，请自行创建 span。模型请求记录了哪些字段、怎样解读 token 用量和费用，见[模型 SDK](../opi-ai/README.zh.md)和[用量与价格](../opi-ai/docs/cost-pricing.zh.md)。

## 接入应用的遥测后端

在依赖中启用 `features = ["tracing"]`，然后调用 `TelemetryContext::from_span(host_span)`，把操作挂到已有的 `tracing` span 上。订阅器、过滤和导出均由应用配置，关闭前应刷新导出器。选择可以安全导出的事件名称和属性，避免写入凭据和原始提示词。

编写自己的适配器时，可先查阅[后端 trait](src/backend.rs)，然后用[适配器测试用例](src/testing.rs)检查 span 的结束、事件，以及适配器支持的传播和指标功能。要查看与当前源码对应的 API 参考，请运行 `cargo doc -p opi-telemetry --no-deps --open`。

[MIT 许可证](LICENSE)
