use opi_ai::schema::{CompileOptions, Draft, compile, compile_tool_schema, compile_with_options};
use serde_json::json;

#[test]
fn closed_tool_shape_keeps_validation_and_coercion_contract() {
    let schema = json!({
        "type": "object",
        "properties": {
            "count": {"type": "integer", "minimum": 1},
            "label": {"type": "string", "minLength": 2},
            "tags": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["count", "label", "tags"],
        "additionalProperties": false
    });
    let compiled = compile(schema.clone()).unwrap();
    let fallback = compile_with_options(
        schema,
        CompileOptions {
            schemas: serde_json::Map::from_iter([("unused".into(), json!({}))]),
            ..Default::default()
        },
    )
    .unwrap();
    let valid = json!({"count": 7, "label": "work", "tags": ["sdk"]});
    assert!(compiled.check(&valid).unwrap());
    assert!(
        !compiled
            .check(&json!({"count": 0, "label": "work", "tags": ["sdk"]}))
            .unwrap()
    );
    assert!(
        !compiled
            .check(&json!({"count": 7, "label": "work", "tags": ["sdk"], "extra": true}))
            .unwrap()
    );
    assert_eq!(
        compiled
            .coerce(&json!({"count": "7", "label": "work", "tags": ["sdk"]}))
            .unwrap(),
        valid
    );
    for value in [
        valid,
        json!({"count": 0, "label": "work", "tags": ["sdk"]}),
        json!({"count": "7", "label": "work", "tags": ["sdk"]}),
        json!({"count": 7, "label": "", "tags": []}),
        json!({"count": 7, "label": "work", "tags": [1]}),
        json!({"count": 7, "label": "work", "tags": ["sdk"], "extra": true}),
    ] {
        assert_eq!(
            compiled.check(&value).unwrap(),
            fallback.check(&value).unwrap()
        );
        assert_eq!(
            compiled.coerce(&value).unwrap(),
            fallback.coerce(&value).unwrap()
        );
    }
}

#[test]
fn tool_schema_uses_fast_path_without_changing_public_contract() {
    let schema = json!({
        "type": "object",
        "properties": {"path": {"type": "string"}},
        "required": ["path"],
        "additionalProperties": false
    });
    let compiled = compile_tool_schema(schema.clone()).unwrap();
    let fallback = compile_with_options(
        schema,
        CompileOptions {
            schemas: serde_json::Map::from_iter([("unused".into(), json!({}))]),
            ..Default::default()
        },
    )
    .unwrap();
    for value in [json!({"path": "src/lib.rs"}), json!({"path": 7}), json!({})] {
        assert_eq!(
            compiled.check(&value).unwrap(),
            fallback.check(&value).unwrap()
        );
        assert_eq!(
            compiled.coerce(&value).unwrap(),
            fallback.coerce(&value).unwrap()
        );
    }
}

#[test]
fn unsupported_keywords_and_draft7_fall_back_without_widening() {
    let schemas = [
        json!({"type": "object", "properties": {"id": {"type": "string", "pattern": "^[a-z]+$"}}, "required": ["id"], "additionalProperties": false}),
        json!({"type": "object", "properties": {"id": {"type": "string", "format": "uuid"}}, "required": ["id"], "additionalProperties": false}),
        json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"], "additionalProperties": false, "minProperties": 2}),
    ];
    for schema in schemas {
        let modern = compile(schema.clone()).unwrap();
        let draft7 = compile_with_options(
            schema,
            CompileOptions {
                draft: Draft::Draft7,
                ..Default::default()
            },
        )
        .unwrap();
        for value in [
            json!({"id": "abc"}),
            json!({"id": "123"}),
            json!({"id": "abc", "extra": 1}),
        ] {
            assert_eq!(modern.check(&value).unwrap(), draft7.check(&value).unwrap());
        }
    }
}
