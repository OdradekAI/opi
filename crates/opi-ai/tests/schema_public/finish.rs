//! Pi 1.6.1 reference and coercion edge cases outside the official draft fixtures.

use opi_ai::schema::{
    CompileOptions, CompiledSchema, Draft, SchemaError, ToolArgumentOutcome, UnresolvedRefs,
    compile, compile_with_options, validate_tool_arguments,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("../data/pi-1.6.1-schema-finish.json")).unwrap()
}

fn drafts(case: &Value) -> Vec<&str> {
    case["drafts"].as_array().map_or_else(
        || vec!["7", "2020-12"],
        |drafts| drafts.iter().map(|draft| draft.as_str().unwrap()).collect(),
    )
}

fn compiled(case: &Value, draft: &str) -> Result<CompiledSchema, SchemaError> {
    compile_with_options(
        case["schema"].clone(),
        CompileOptions {
            draft: if draft == "7" {
                Draft::Draft7
            } else {
                Draft::Draft202012
            },
            schemas: case["schemas"].as_object().cloned().unwrap_or_default(),
            unresolved_refs: if case["reject"] == true {
                UnresolvedRefs::Reject
            } else {
                UnresolvedRefs::Throw
            },
            ..Default::default()
        },
    )
}

fn diagnostics(schema: &CompiledSchema, input: &Value) -> Vec<Value> {
    schema
        .errors(input)
        .unwrap()
        .into_iter()
        .map(|error| json!([error.instance_path, error.keyword, error.reason]))
        .collect()
}

fn emit(group: &str, id: &Value, draft: &str, observed: Value) {
    println!(
        "SCHEMA_FINISH {}",
        json!({"group":group,"id":id,"draft":draft,"observed":observed})
    );
}

#[test]
fn document_keys_follow_url_serialization_and_fragment_policy() {
    for case in fixture()["references"].as_array().unwrap() {
        for draft in drafts(case) {
            let observed = match compiled(case, draft) {
                Ok(schema) => Value::Array(
                    case["inputs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|input| {
                            let valid = schema.check(input).unwrap();
                            assert_eq!(diagnostics(&schema, input).is_empty(), valid);
                            Value::Bool(valid)
                        })
                        .collect(),
                ),
                Err(SchemaError::UnresolvedRef { .. }) => json!("unresolved"),
                Err(SchemaError::Uri { .. }) => json!("uri"),
                Err(error) => panic!("{} {draft}: {error}", case["id"]),
            };
            assert_eq!(observed, case["expected"], "{} {draft}", case["id"]);
            emit("references", &case["id"], draft, observed);
        }
    }
}

#[test]
fn errors_render_trusted_literals_and_bounds_without_instance_values() {
    for case in fixture()["diagnostics"].as_array().unwrap() {
        for draft in drafts(case) {
            let schema = compiled(case, draft).unwrap();
            let input = &case["input"];
            let failures = diagnostics(&schema, input);
            assert!(!schema.check(input).unwrap());
            assert!(!format!("{failures:?}").contains("DO_NOT_ECHO_INSTANCE"));
            let observed = Value::Array(failures);
            assert_eq!(observed, case["expected"], "{} {draft}", case["id"]);
            emit("diagnostics", &case["id"], draft, observed);
        }
    }
}

#[test]
fn tool_errors_keep_structured_literals_and_arguments_redacted() {
    let schema = compile(json!({
        "properties":{
            "object":{"const":{"key":"PRIVATE_SCHEMA_OBJECT"}},
            "items":{"enum":[["PRIVATE_SCHEMA_ARRAY"],{"key":"PRIVATE_SCHEMA_ENUM"}]}
        }
    }))
    .unwrap();
    let input = json!({"object":{"key":"PRIVATE_RAW_ARGUMENT"}, "items":[]});
    let direct = diagnostics(&schema, &input);
    assert!(format!("{direct:?}").contains("PRIVATE_SCHEMA_OBJECT"));
    let ToolArgumentOutcome::Invalid { failures } =
        validate_tool_arguments(&schema, &input, None).unwrap()
    else {
        panic!("tool arguments must fail validation");
    };
    assert!(!format!("{failures:?}").contains("PRIVATE_"));
    assert_eq!(failures.len(), 2);
    assert_eq!(
        (&*failures[0].instance_path, &*failures[0].reason),
        ("/object", "expected an object")
    );
    assert_eq!(
        (&*failures[1].instance_path, &*failures[1].reason),
        ("/items", "expected one of [an array,an object]")
    );
}

#[test]
fn coercion_keeps_reference_context_and_does_not_widen_types() {
    for case in fixture()["coercions"].as_array().unwrap() {
        for draft in drafts(case) {
            let schema = compiled(case, draft).unwrap();
            let input = &case["input"];
            let before = input.clone();
            let normalized = schema.coerce(input).unwrap();
            let valid = schema.check(&normalized).unwrap();
            assert_eq!(input, &before);
            assert_eq!(normalized, case["normalized"], "{} {draft}", case["id"]);
            assert_eq!(
                valid,
                case["valid"].as_bool().unwrap(),
                "{} {draft}",
                case["id"]
            );
            emit(
                "coercions",
                &case["id"],
                draft,
                json!({
                    "normalized":normalized, "valid":valid, "errors":diagnostics(&schema, &normalized)
                }),
            );
        }
    }
}

#[test]
fn recursive_union_reuses_conversion_across_rejected_arms() {
    let sample = &fixture()["recursive"];
    let depth = sample["depth"].as_u64().unwrap() as usize;
    for draft in drafts(sample) {
        let schema = compiled(sample, draft).unwrap();
        let mut input = json!({"x":1});
        for _ in 0..depth {
            input = json!({"c":input});
        }
        let input = json!({"s":input});
        let mut expected: Vec<_> = (0..=depth)
            .map(|level| json!([format!("/s{}/a", "/c".repeat(level)), "required", "missing"]))
            .collect();
        expected.push(json!([
            format!("/s{}/x", "/c".repeat(depth)),
            "type",
            "expected object, got integer"
        ]));
        for _ in 0..2 {
            let normalized = schema.coerce(&input).unwrap();
            assert_eq!(normalized, input);
            assert!(!schema.check(&normalized).unwrap());
            assert_eq!(diagnostics(&schema, &normalized), expected);
        }
        emit(
            "recursive",
            &json!("rejected-union"),
            draft,
            Value::Array(expected),
        );
    }
}

#[test]
fn deep_constant_diagnostics_use_the_heap_for_comparison_and_rendering() {
    let depth = 10_000;
    let mut literal = json!(1);
    let mut input = json!(2);
    for _ in 0..depth {
        literal = Value::Array(vec![literal]);
        input = Value::Array(vec![input]);
    }
    let schema = compile(Value::Object(
        [("const".to_owned(), literal)].into_iter().collect(),
    ))
    .unwrap();
    let failure = schema.first_error(&input).unwrap().unwrap();
    assert_eq!(failure.keyword, "const");
    assert_eq!(
        failure.reason,
        format!("expected {}1{}", "[".repeat(depth), "]".repeat(depth))
    );
    while let Value::Array(mut values) = input {
        input = values.pop().unwrap();
    }
    assert_eq!(input, json!(2));
}
