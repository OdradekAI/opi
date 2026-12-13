//! Run the builder and format matrix through the public Rust SDK.

use opi_ai::schema::{
    CompileOptions, CompiledSchema, FormatCheck, FormatChecks, builders as b, compile,
    compile_with_formats, compile_with_options, standard_formats,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

fn errors(schema: &CompiledSchema, input: &Value) -> Vec<Value> {
    schema
        .errors(input)
        .unwrap()
        .into_iter()
        .map(|error| json!([error.instance_path, error.keyword, error.reason]))
        .collect()
}

fn observe(schema: &CompiledSchema, input: &Value) -> Value {
    let check = schema.check(input).unwrap();
    let diagnostics = errors(schema, input);
    let coerced = schema.coerce(input).unwrap();
    let parsed = if schema.check(&coerced).unwrap() {
        json!({"ok": true, "value": coerced})
    } else {
        json!({"ok": false, "errors": errors(schema, &coerced)})
    };
    json!({"check": check, "errors": diagnostics, "coerced": coerced, "parse": parsed})
}

fn format_rows(
    schema: &Value,
    inputs: impl IntoIterator<Item = (String, Value)>,
    predicate: Option<&FormatCheck>,
    selected_formats: Option<FormatChecks>,
) -> Vec<Value> {
    let mut validators = vec![
        ("default", compile(schema.clone()).unwrap()),
        (
            "disabled",
            compile_with_formats(schema.clone(), false).unwrap(),
        ),
        (
            "standard",
            compile_with_formats(schema.clone(), true).unwrap(),
        ),
    ];
    if let Some(formats) = selected_formats {
        let options = CompileOptions {
            formats,
            ..Default::default()
        };
        validators.push((
            "custom",
            compile_with_options(schema.clone(), options).unwrap(),
        ));
    }
    let supplied = compile_with_options(
        schema.clone(),
        CompileOptions {
            formats: standard_formats(),
            ..Default::default()
        },
    )
    .unwrap();
    inputs
        .into_iter()
        .map(|(id, input)| {
            let direct = predicate
                .zip(input.as_str())
                .map(|(check, text)| check(text));
            let target = if predicate.is_some() {
                json!({"bucket/~": [input]})
            } else {
                input
            };
            let modes: Map<_, _> = validators
                .iter()
                .map(|(mode, schema)| ((*mode).to_owned(), observe(schema, &target)))
                .collect();
            assert_eq!(observe(&supplied, &target), modes["standard"], "{id}");
            json!({"id": id, "direct": direct, "modes": modes})
        })
        .collect()
}

fn int() -> Value {
    b::int(Map::new())
}

fn string() -> Value {
    b::str(Map::new())
}

fn boolean() -> Value {
    b::bool(Map::new())
}

fn tree() -> Value {
    b::recursive("Tree", |reference| {
        let mut schema = b::obj(
            [
                ("name", string().into()),
                ("children", b::arr(reference, Map::new()).into()),
            ],
            Map::new(),
        );
        schema["$id"] = json!("Replaced");
        schema
    })
    .unwrap()
}

fn builder_schemas(cases: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    let options = |id: &str| cases[id]["options"].as_object().unwrap().clone();
    let plain = |id: &str| cases[id]["json_declaration"].clone();
    vec![
        ("str", b::str(options("str"))),
        ("num", b::num(options("num"))),
        ("int", b::int(options("int"))),
        ("bool", b::bool(options("bool"))),
        ("nul", b::nul(options("nul"))),
        ("unknown", b::unknown(options("unknown"))),
        ("lit", b::lit(json!(2), options("lit"))),
        (
            "one_of",
            b::one_of(
                vec![json!("auto"), json!(2), json!(true), Value::Null],
                options("one_of"),
            ),
        ),
        ("union", b::union(vec![int(), boolean()], options("union"))),
        (
            "tagged-union",
            b::union(
                vec![
                    b::obj(
                        [
                            ("kind", b::lit(json!("text"), Map::new()).into()),
                            ("text", string().into()),
                        ],
                        Map::new(),
                    ),
                    b::obj(
                        [
                            ("kind", b::lit(json!("count"), Map::new()).into()),
                            ("count", int().into()),
                        ],
                        Map::new(),
                    ),
                ],
                Map::new(),
            ),
        ),
        ("nullable", b::nullable(int(), options("nullable"))),
        ("arr", b::arr(int(), options("arr"))),
        ("tuple", b::tuple(vec![string(), int()], options("tuple"))),
        ("empty-tuple", b::tuple(vec![], Map::new())),
        ("empty-union", b::union(vec![], Map::new())),
        ("empty-one-of", b::one_of(vec![], Map::new())),
        ("map", b::map(int(), options("map"))),
        (
            "obj",
            b::obj(
                [
                    (
                        "count",
                        b::int(Map::from_iter([("default".into(), json!(3))])).into(),
                    ),
                    ("enabled", boolean().into()),
                    ("label", b::opt(string())),
                    ("out", b::opt(b::nullable(int(), Map::new()))),
                ],
                options("obj"),
            ),
        ),
        (
            "obj-open",
            b::obj([("count", b::opt(int()))], options("obj-open")),
        ),
        ("obj-empty", b::obj::<&str>([], Map::new())),
        (
            "obj-keys",
            b::obj(
                [
                    ("11", int().into()),
                    ("label", b::opt(string())),
                    ("2", int().into()),
                    ("z", boolean().into()),
                ],
                Map::new(),
            ),
        ),
        (
            "obj-proto-key",
            b::obj([("__proto__", int().into())], Map::new()),
        ),
        (
            "optional-wrapper",
            b::obj([("field", b::Property::Optional(int()))], Map::new()),
        ),
        ("recursive", tree()),
        (
            "recursive-resources",
            b::obj(
                [
                    (
                        "chain",
                        b::recursive("List", |reference| {
                            b::obj(
                                [
                                    ("value", int().into()),
                                    ("next", b::nullable(reference, Map::new()).into()),
                                ],
                                Map::new(),
                            )
                        })
                        .unwrap()
                        .into(),
                    ),
                    ("tree", b::opt(tree())),
                ],
                Map::new(),
            ),
        ),
        ("bytes", plain("bytes")),
        ("bigint", plain("bigint")),
        ("unsafe", plain("unsafe")),
    ]
}

fn main() {
    let fixture_file = std::env::args_os().nth(1).expect("fixture JSON path");
    let fixture: Value = serde_json::from_slice(&std::fs::read(fixture_file).unwrap()).unwrap();
    let registry = standard_formats();
    let standard: Vec<_> = fixture["formats"].as_object().unwrap().iter().map(|(name, inputs)| {
        let schema = json!({"type": "object", "properties": {"bucket/~": {"type": "array", "items": {"format": name}}}});
        let inputs = inputs.as_object().unwrap().clone();
        json!({"id": name, "rows": format_rows(&schema, inputs, Some(&registry[name]), None)})
    }).collect();
    let format_options: Vec<_> = fixture["format_options"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, case)| {
            let predicate: FormatCheck = Arc::new(|value| value.starts_with("T-"));
            let selected = [
                ("date".into(), predicate.clone()),
                ("ticket".into(), predicate),
            ]
            .into();
            let inputs = case["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, input)| (index.to_string(), input.clone()));
            json!({"id": id, "rows": format_rows(&case["schema"], inputs, None, Some(selected))})
        })
        .collect();

    let cases = fixture["builders"].as_object().unwrap();
    let schemas = builder_schemas(cases);
    assert!(
        schemas
            .iter()
            .map(|(id, _)| *id)
            .eq(cases.keys().map(String::as_str))
    );
    let builders: Vec<_> = schemas
        .into_iter()
        .map(|(id, schema)| {
            let schema_json = serde_json::to_string(&schema).unwrap();
            let plain = serde_json::from_str(&schema_json).unwrap();
            let validator = compile(schema).unwrap();
            let plain = compile(plain).unwrap();
            let rows: Vec<_> = cases[id]["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|input| {
                    let observed = observe(&validator, input);
                    assert_eq!(observe(&plain, input), observed, "{id}");
                    observed
                })
                .collect();
            json!({"id": id, "schema_json": schema_json, "rows": rows})
        })
        .collect();
    let b::Property::Optional(optional_schema) = b::opt(int()) else {
        panic!("opt returned required")
    };
    println!(
        "{}",
        json!({
            "format_names": registry.keys().collect::<Vec<_>>(), "optional_schema": optional_schema,
            "standard": standard, "format_options": format_options, "builders": builders,
        })
    );
}
