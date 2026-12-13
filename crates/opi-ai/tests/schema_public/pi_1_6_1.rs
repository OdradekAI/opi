//! Public Schema traces replayed against the pinned npm packages.

use std::sync::Arc;

use opi_ai::schema::{
    CompileOptions, ToolArgumentOutcome, builders as b, compile, compile_tool_schema,
    compile_with_formats, compile_with_options, equal, standard_formats, validate_tool_arguments,
};
use serde_json::{Map, Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("../data/pi-1.6.1-schema-contract.json")).unwrap()
}

#[test]
fn iri_ipv_future_cutoff_uses_utf16_code_units() {
    let prefix = "http://[v1.a]/";
    let schema = json!({"type": "string", "format": "iri"});
    let annotation = compile(schema.clone()).unwrap();
    let asserted = compile_with_formats(schema, true).unwrap();
    let formats = standard_formats();
    for (length, accepted) in [(2047, true), (2048, false)] {
        let tail = length - prefix.len();
        let ascii = format!("{prefix}{}", "a".repeat(tail));
        let astral = format!("{prefix}{}{}", "😀".repeat(tail / 2), "a".repeat(tail % 2));
        for iri in [ascii, astral] {
            let input = json!(iri);
            assert_eq!(iri.encode_utf16().count(), length);
            assert!(annotation.check(&input).unwrap());
            assert_eq!(formats["iri"](&iri), accepted, "{length} UTF-16 code units");
            assert_eq!(asserted.check(&input).unwrap(), accepted);
            assert_eq!(asserted.coerce(&input).unwrap(), input);
            let errors = asserted.errors(&input).unwrap();
            assert_eq!(errors.len(), usize::from(!accepted));
            if let Some(error) = errors.first() {
                assert_eq!(error.keyword, "format");
                assert_eq!(error.reason, "expected format iri");
            }
        }
    }
}

fn tool_result(schema: &opi_ai::schema::CompiledSchema, input: &Value) -> Value {
    match validate_tool_arguments(schema, input, None).unwrap() {
        ToolArgumentOutcome::Valid { mut normalized } => {
            let trace = json!({ "ok": true, "value": normalized });
            if let Some(object) = normalized.as_object_mut() {
                object.clear();
            }
            trace
        }
        ToolArgumentOutcome::Invalid { failures } => {
            let error = &failures[0];
            json!({ "ok": false, "path": error.instance_path, "keyword": error.keyword })
        }
        ToolArgumentOutcome::ArgumentsError => panic!("all fixture values are parsed JSON"),
    }
}

#[test]
fn formats_and_tool_arguments_use_the_selected_checks_without_mutation() {
    let fixture = fixture();
    let formats = fixture["formats"].as_object().unwrap();
    assert_eq!(formats.len(), 21);
    assert_eq!(standard_formats().len(), formats.len());
    for (name, inputs) in formats {
        let schema = json!({
            "type": "object",
            "properties": { "bucket/~": { "type": "array", "items": { "format": name } } }
        });
        let default = compile(schema.clone()).unwrap();
        let disabled = compile_with_formats(schema.clone(), false).unwrap();
        let enabled = compile_with_formats(schema.clone(), true).unwrap();
        let tool = compile_tool_schema(schema).unwrap();
        for (index, sample) in inputs
            .as_array()
            .unwrap()
            .iter()
            .chain([&json!(42)])
            .enumerate()
        {
            let input = json!({ "bucket/~": [sample] });
            let before = serde_json::to_vec(&input).unwrap();
            let expected = index != 1;
            let default_ok = default.check(&input).unwrap();
            let disabled_ok = disabled.check(&input).unwrap();
            let enabled_ok = enabled.check(&input).unwrap();
            assert!(default_ok && disabled_ok, "{name}");
            assert_eq!(enabled_ok, expected, "{name}: {sample}");
            let error = enabled.first_error(&input).unwrap();
            if let Some(error) = &error {
                assert_eq!(error.instance_path, "/bucket~1~0/0");
                assert_eq!(error.keyword, "format");
                assert_eq!(error.reason, format!("expected format {name}"));
            }
            let tool = tool_result(&tool, &input);
            assert_eq!(tool["ok"], expected, "{name}");
            assert_eq!(serde_json::to_vec(&input).unwrap(), before);
            println!(
                "SCHEMA {}",
                json!({
                    "group": "formats", "id": name, "input": sample, "default": default_ok,
                    "disabled": disabled_ok, "enabled": enabled_ok, "tool": tool,
                    "errors": error.into_iter().map(|e| json!([e.instance_path,e.keyword,e.reason])).collect::<Vec<_>>()
                })
            );
        }
    }

    let prefix = "OPS-".to_owned();
    let check = Arc::new(move |input: &str| input.starts_with(&prefix));
    let custom = compile_with_options(
        json!({"format": "ticket"}),
        CompileOptions {
            formats: [("ticket".into(), check as opi_ai::schema::FormatCheck)].into(),
            ..CompileOptions::default()
        },
    )
    .unwrap();
    let omitted = compile(json!({"format": "ticket"})).unwrap();
    let unregistered = compile_with_formats(json!({"format": "ticket"}), true).unwrap();
    for (input, expected) in [
        (json!("OPS-42"), true),
        (json!("other"), false),
        (json!(42), true),
    ] {
        let observed = custom.check(&input).unwrap();
        assert_eq!(observed, expected);
        assert!(omitted.check(&input).unwrap());
        assert!(unregistered.check(&input).unwrap());
        println!(
            "SCHEMA {}",
            json!({
                "group":"custom","id":"ticket","input":input,"enabled":observed,
                "default":omitted.check(&input).unwrap(),"unregistered":unregistered.check(&input).unwrap()
            })
        );
    }
}

#[test]
fn references_resolve_offline_and_tool_rejection_is_local() {
    let cases = fixture();
    for case in cases["references"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let original = &case["schema"];
        let inputs = case["inputs"].as_array().unwrap();
        let before = serde_json::to_vec(&case).unwrap();
        let standalone = compile_with_options(
            original.clone(),
            CompileOptions {
                schemas: case["schemas"].as_object().cloned().unwrap_or_default(),
                ..CompileOptions::default()
            },
        );
        let direct = match standalone {
            Ok(check) => {
                let verdicts: Vec<_> = inputs
                    .iter()
                    .map(|value| check.check(value).unwrap())
                    .collect();
                match id {
                    "registered-false-schema" => assert_eq!(verdicts, [false]),
                    "target-coercion-preserves-transcript" => {
                        assert_eq!(verdicts, [false, true, false, false])
                    }
                    _ => assert_eq!(verdicts, [true, false], "{id}"),
                }
                json!({ "ok": true, "verdicts": verdicts })
            }
            Err(error) => {
                assert!(
                    matches!(
                        id,
                        "dangling-at-escaped-property"
                            | "unregistered-external"
                            | "registered-null-is-malformed"
                    ),
                    "{id}: {error}"
                );
                json!({ "ok": false })
            }
        };
        let tool = if case["tool"] == true {
            let schema = compile_tool_schema(original.clone()).unwrap();
            let outputs: Vec<_> = inputs
                .iter()
                .map(|value| tool_result(&schema, value))
                .collect();
            match id {
                "dangling-at-escaped-property" => {
                    assert_eq!(outputs[0]["value"], json!({}));
                    assert_eq!(
                        outputs[1],
                        json!({"ok":false,"path":"/a~1b~0","keyword":"$ref"})
                    );
                    assert_eq!(outputs[2]["value"], json!({"other":true}));
                }
                "unregistered-external" => {
                    assert_eq!(outputs[0], json!({"ok":false,"path":"","keyword":"$ref"}))
                }
                "target-coercion-preserves-transcript" => {
                    assert_eq!(outputs[0]["value"], json!({"count":42,"label":"null"}));
                    assert_eq!(outputs[1]["value"], inputs[1]);
                    assert_eq!(
                        outputs[2],
                        json!({"ok":false,"path":"/maybe_count","keyword":"type"})
                    );
                    assert_eq!(
                        outputs[3],
                        json!({"ok":false,"path":"/count","keyword":"type"})
                    );
                }
                _ => panic!("unexpected tool test {id}"),
            }
            Some(outputs)
        } else {
            None
        };
        assert_eq!(serde_json::to_vec(&case).unwrap(), before);
        println!(
            "SCHEMA {}",
            json!({"group":"references","id":id,"direct":direct,"tool":tool})
        );
    }
}

#[test]
fn builders_emit_plain_json_and_enforce_the_declared_shape() {
    let empty = Map::new;
    let field = b::str(
        [
            ("minLength".into(), json!(1)),
            ("default".into(), json!("x")),
        ]
        .into_iter()
        .collect(),
    );
    let schema = b::obj(
        [
            ("name", field.into()),
            (
                "mode",
                b::one_of(vec![json!("read"), json!("write")], empty()).into(),
            ),
            ("label", b::opt(b::nullable(b::str(empty()), empty()))),
            (
                "pair",
                b::tuple(vec![b::str(empty()), b::int(empty())], empty()).into(),
            ),
            ("flags", b::map(b::bool(empty()), empty()).into()),
        ],
        empty(),
    );
    let tree = b::recursive("Tree", |self_ref| {
        b::obj(
            [
                ("name", b::str(empty()).into()),
                ("children", b::arr(self_ref, empty()).into()),
            ],
            empty(),
        )
    })
    .unwrap();
    let open = b::obj(
        [("a", b::opt(b::num(empty())))],
        [("open".into(), json!(true))].into_iter().collect(),
    );
    let tagged = b::union(
        vec![b::lit(json!("first"), empty()), b::nul(empty())],
        empty(),
    );
    let good = json!({"name":"x","mode":"read","pair":["tag",1],"flags":{"ready":true}});
    let mut extra = good.clone();
    extra["extra"] = json!(1);
    let mut too_many = good.clone();
    too_many["pair"] = json!(["tag", 1, 2]);
    let mut missing = good.clone();
    missing.as_object_mut().unwrap().remove("name");
    let mut nullable = good.clone();
    nullable["label"] = Value::Null;
    let required_error = compile(schema.clone())
        .unwrap()
        .first_error(&missing)
        .unwrap()
        .unwrap();
    assert_eq!(
        (&*required_error.instance_path, &*required_error.keyword),
        ("/name", "required")
    );
    println!(
        "SCHEMA {}",
        json!({
            "group":"builders", "id":"missing-required", "error":[required_error.instance_path, required_error.keyword, required_error.reason]
        })
    );
    let observation = [
        (
            "closed-object",
            schema,
            vec![
                (good, true),
                (extra, false),
                (too_many, false),
                (missing, false),
                (nullable, true),
            ],
        ),
        (
            "open-object",
            open,
            vec![(json!({"extra":true}), true), (json!({"a":"b"}), false)],
        ),
        (
            "recursive-tree",
            tree,
            vec![
                (
                    json!({"name":"root","children":[{"name":"leaf","children":[]}]}),
                    true,
                ),
                (
                    json!({"name":"root","children":[{"name":1,"children":[]}]}),
                    false,
                ),
            ],
        ),
        (
            "union",
            tagged,
            vec![
                (json!("first"), true),
                (Value::Null, true),
                (json!("other"), false),
            ],
        ),
        ("any-json", b::unknown(empty()), vec![(json!([1, 2]), true)]),
        (
            "bytes-are-not-json-arrays",
            json!({"type":"bytes","maxLength":2}),
            vec![(json!([1]), false), (json!("x"), false)],
        ),
    ];
    for (id, schema, inputs) in observation {
        let before = serde_json::to_vec(&inputs).unwrap();
        let serialized = serde_json::to_vec(&schema).unwrap();
        let compiled = compile(serde_json::from_slice(&serialized).unwrap()).unwrap();
        let verdicts: Vec<_> = inputs
            .iter()
            .map(|(value, expected)| {
                let verdict = compiled.check(value).unwrap();
                assert_eq!(verdict, *expected, "{id}: {value}");
                verdict
            })
            .collect();
        assert_eq!(serde_json::to_vec(&inputs).unwrap(), before);
        println!(
            "SCHEMA {}",
            json!({"group":"builders","id":id,"schema":schema,"verdicts":verdicts})
        );
    }
}

#[test]
fn structural_equality_uses_json_values_and_keeps_exact_native_integers() {
    let pairs = [
        (
            json!({"a":[1,2],"b":true}),
            json!({"b":true,"a":[1.0,2]}),
            true,
        ),
        (json!([1, 2]), json!([2, 1]), false),
        (json!({"0":1}), json!([1]), false),
        (json!(true), json!(1), false),
        (Value::Null, Value::Null, true),
    ];
    for (index, (left, right, expected)) in pairs.into_iter().enumerate() {
        let observed = equal(&left, &right);
        assert_eq!(observed, expected);
        println!(
            "SCHEMA {}",
            json!({"group":"equality","id":index,"equal":observed})
        );
    }
    assert!(!equal(
        &json!(9007199254740993_u64),
        &json!(9007199254740992_u64)
    ));
}
