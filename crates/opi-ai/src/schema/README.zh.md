# opi_ai::schema

[English](README.md) · [opi-ai](../../README.zh.md)

用 JSON Schema 校验数据、定位不合规的字段，也可以检查模型传给工具的参数。选用应用信任的声明，编译一次，后续输入都可以复用同一个 `CompiledSchema`。

## 校验第一份数据

Schema 是 `opi-ai` 的公开模块。关闭 crate 的默认功能也能使用，无需模型凭据。如果你的二进制项目与当前源码仓库同级，在 `Cargo.toml` 中加入下面的依赖。

```toml
[dependencies]
opi-ai = { path = "../opi/crates/opi-ai", default-features = false }
serde_json = "1"
```

把下面的程序保存为 `src/main.rs`，运行 `cargo run`。第一份搜索参数通过校验。第二份会打印 `/limit (minimum)`，调用方可以据此提示用户修改字段。

```rust
use opi_ai::schema::{SchemaError, compile};
use serde_json::json;

fn main() -> Result<(), SchemaError> {
    let search = compile(json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "minLength": 1 },
            "limit": { "type": "integer", "minimum": 1 }
        },
        "required": ["query"],
        "additionalProperties": false
    }))?;

    assert!(search.check(&json!({ "query": "rust" }))?);
    for issue in search.errors(&json!({ "query": "rust", "limit": 0 }))? {
        println!("{} ({})", issue.instance_path, issue.keyword);
    }
    Ok(())
}
```

一般的校验结果为 `Ok(true)` 或 `Ok(false)`。用 `errors` 获取诊断列表，只需要第一条时用 `first_error`。每条诊断包含 JSON Pointer（`instance_path`）、未满足的关键字（`keyword`）和可读原因（`reason`）。空字符串表示根节点。`Err(SchemaError)` 需要单独处理，例如编译时无法解析引用。

## 在 Rust 中构造声明

固定结构可以直接写成 `serde_json::json!`，需要在代码里组合字段时可用 `schema::builders`。下面的函数与前面的搜索示例生成相同的声明。

```rust
use opi_ai::schema::builders::{int, obj, opt, str};
use serde_json::{Map, Value, json};

fn search_schema() -> Value {
    obj(
        [
            ("query", str(Map::from_iter([("minLength".into(), json!(1))])).into()),
            ("limit", opt(int(Map::from_iter([("minimum".into(), json!(1))])))),
        ],
        Map::new(),
    )
}
```

| 要描述的值 | 可用构造器 |
| --- | --- |
| 标量、常量、枚举值 | `str`、`int`、`num`、`bool`、`nul`、`lit`、`one_of` |
| 必填和可选字段 | 在 `obj` 中用 `.into()` 加入必填字段，用 `opt(value)` 加入可选字段。对象默认拒绝额外字段。 |
| 数组、定长元组、字典 | `arr`、`tuple`、`map` |
| 多种可选结构、可空值、递归类型 | `union`、`nullable`、`recursive` |

构造器返回普通的 `serde_json::Value`，既可以交给 `compile`，也可以直接作为工具的 `input_schema`。需要 Rust 结构体时，先校验 JSON，再反序列化为应用选择的类型。

## 选择草案、格式和引用

`compile` 默认采用 Draft 2020-12。要使用 Draft 7，请显式指定。所选草案也适用于引用的文档。`format` 默认作为注解。用 `compile_with_formats(schema, true)` 可开启标准字符串格式校验。也可以同时选择草案和格式表。

```rust
use opi_ai::schema::{CompileOptions, Draft, SchemaError, compile_with_options, standard_formats};
use serde_json::json;

fn check_email() -> Result<(), SchemaError> {
    let schema = compile_with_options(
        json!({ "type": "string", "format": "email" }),
        CompileOptions {
            draft: Draft::Draft7,
            formats: standard_formats(),
            ..Default::default()
        },
    )?;
    assert!(!schema.check(&json!("missing-domain"))?);
    Ok(())
}
```

当声明引用其他文档时，把文档按 URI 放入 `CompileOptions::schemas`。编译过程在本地解析引用，默认遇到无法解析的引用会返回错误。

## 校验工具参数

流式片段适合显示进度。等模型提交完整调用，再用注册时的声明检查最终参数。

1. 注册工具时调用 `compile_tool_schema`，它会启用标准格式校验。
2. 把编译后的声明、解析后的参数和传输层的解析错误标记传给 `validate_tool_arguments`。它在副本上转换并校验参数。例如，整数字段可以接受字符串 `"42"`，得到 JSON 数字 `42`。
3. 收到 `ToolArgumentOutcome::Valid { normalized }` 时，把归一化参数用于宿主授权。`Invalid` 包含字段诊断，`ArgumentsError` 表示传输层未能解析参数。这两种情况都应停止执行。

处理一般数据时，`CompiledSchema::coerce` 也会返回副本，请先校验再使用。完整工具示例与更多引用选项见[工具参数校验与 JSON Schema](../../docs/utilities.zh.md)和 [Agent 使用手册](../../../opi-agent/README.zh.md)。
