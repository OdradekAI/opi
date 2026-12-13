# opi_ai::schema

[简体中文](README.zh.md) · [opi-ai](../../README.md)

Validate JSON data against a schema, find the field that failed, or check the arguments a model supplied for a tool. Compile a declaration your application trusts once, then reuse the resulting `CompiledSchema` for each input.

## Validate your first value

Schema is a module of `opi-ai`. It works with the crate's default features disabled and needs no model credentials. For a binary project next to this source checkout, add these dependencies.

```toml
[dependencies]
opi-ai = { path = "../opi/crates/opi-ai", default-features = false }
serde_json = "1"
```

Save this as `src/main.rs` and run `cargo run`. The first search passes. The second prints `/limit (minimum)`, so the caller can point to the field that needs fixing.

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

`check` returns `Ok(true)` or `Ok(false)` for an ordinary validation result. Use `errors` for a list of diagnostics or `first_error` for just the first. Each diagnostic has a JSON Pointer (`instance_path`), a failed `keyword` and a human-readable `reason`. The root pointer is the empty string. Handle `Err(SchemaError)` separately, for example if a schema reference cannot be resolved at compilation.

## Build a declaration in Rust

Use `serde_json::json!` for a literal declaration or `schema::builders` to compose one from Rust functions. This helper builds the same search schema as the example above.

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

| To describe | Use |
| --- | --- |
| Scalars, constants or a list of allowed values | `str`, `int`, `num`, `bool`, `nul`, `lit`, `one_of` |
| Required and optional fields | `obj` with a required value (`.into()`) or `opt(value)`. Objects are closed by default. |
| Lists, fixed tuples and dictionaries | `arr`, `tuple`, `map` |
| Alternatives, nullable values and recursive types | `union`, `nullable`, `recursive` |

Builders return ordinary `serde_json::Value` declarations, which you can pass to `compile` or use as a tool's `input_schema`. To obtain a Rust struct, validate the JSON and then deserialize it into your chosen type.

## Select a draft, formats and references

`compile` defaults to Draft 2020-12. To validate a Draft 7 schema, select the draft explicitly. The choice applies to referenced documents as well. `format` is an annotation by default. Enable the standard string checks with `compile_with_formats(schema, true)`, or choose the draft and format table together.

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

For schemas that reference other documents, put those documents in `CompileOptions::schemas` under their URI. Compilation resolves them locally. By default an unresolved reference fails compilation.

## Use a schema for tool arguments

Keep streamed fragments for display. Once the call is complete, use the registered declaration to check the final arguments.

1. At registration, call `compile_tool_schema`. It enables the standard formats.
2. Pass the compiled schema, parsed arguments and the transport's parse-error marker to `validate_tool_arguments`. It converts a copy and validates the result. For example an integer field can accept `"42"` and return the JSON number `42`.
3. Use `ToolArgumentOutcome::Valid { normalized }` for the host's authorization decision. `Invalid` includes field diagnostics. `ArgumentsError` means the transport could not parse the arguments. Neither outcome permits execution.

For general data, `CompiledSchema::coerce` also returns a copy. Validate the copy before consuming it. For a complete tool-handler example and reference options, see [tool validation and JSON Schema](../../docs/utilities.md) and the [Agent guide](../../../opi-agent/README.md).
