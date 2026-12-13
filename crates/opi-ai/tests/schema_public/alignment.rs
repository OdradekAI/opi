//! Public traces for the Pi 1.6.1 Schema reference and validation contracts.

use opi_ai::schema::{
    CompileOptions, Draft, SchemaError, ToolArgumentOutcome, ValidationError, compile,
    compile_tool_schema, compile_with_formats, compile_with_options, validate_tool_arguments,
};
use serde_json::{Value, json};

fn cases() -> Value {
    serde_json::from_str(include_str!("../data/pi-1.6.1-schema-alignment.json")).unwrap()
}

#[test]
fn named_resources_are_indexed_only_at_schema_keywords() {
    for case in cases()["references"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let observed = observe_reference(case, Draft::Draft202012);
        assert_eq!(observed, case["expected"], "{id}");
        println!(
            "ALIGNMENT {}",
            json!({"group":"references","id":id,"observed":observed})
        );
    }
}

#[test]
fn draft_seven_ignores_every_ref_sibling_when_indexing_and_checking() {
    for case in cases()["drafts"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let seven = observe_reference(case, Draft::Draft7);
        let modern = observe_reference(case, Draft::Draft202012);
        assert_eq!(seven, case["expected7"], "{id}");
        assert_eq!(modern, case["expected2020"], "{id}");
        println!(
            "ALIGNMENT {}",
            json!({"group":"drafts","id":id,"draft7":seven,"draft2020":modern})
        );
    }
}

#[test]
fn dynamic_reference_selects_the_first_matching_resource_in_scope() {
    for case in cases()["dynamic"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let observed = observe_reference(case, Draft::Draft202012);
        assert_eq!(observed, case["expected"], "{id}");
        println!(
            "ALIGNMENT {}",
            json!({"group":"dynamic","id":id,"observed":observed})
        );
    }
}

fn observe_reference(case: &Value, draft: Draft) -> Value {
    let result = compile_with_options(
        case["schema"].clone(),
        CompileOptions {
            draft,
            schemas: case["schemas"].as_object().cloned().unwrap_or_default(),
            ..CompileOptions::default()
        },
    );
    match result {
        Ok(validator) => json!(
            case["inputs"]
                .as_array()
                .expect("compiled case needs inputs")
                .iter()
                .map(|input| validator.check(input).unwrap())
                .collect::<Vec<_>>()
        ),
        Err(SchemaError::UnresolvedRef { .. }) => json!("unresolved"),
        Err(SchemaError::Regex { .. }) => json!("regex"),
        Err(error) => panic!("{}: {error:?}", case["id"]),
    }
}

#[test]
fn tool_failures_include_all_ordered_paths_without_echoing_arguments() {
    let fixtures = cases();
    let fixture = fixtures["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["tool"] == true)
        .unwrap();
    let value = &fixture["input"];
    let before = value.clone();
    let tool = compile_tool_schema(fixture["schema"].clone()).unwrap();
    let ToolArgumentOutcome::Invalid { failures } =
        validate_tool_arguments(&tool, value, None).unwrap()
    else {
        panic!("expected invalid arguments");
    };
    let observed = error_rows(&failures);
    assert_eq!(json!(observed), fixture["expected"]);
    assert!(
        !serde_json::to_string(&observed)
            .unwrap()
            .contains("DO_NOT_ECHO_INSTANCE")
    );
    assert_eq!(*value, before);
    println!(
        "ALIGNMENT {}",
        json!({"group":"tool-errors","id":fixture["id"],"errors":observed})
    );
}

#[test]
fn direct_errors_report_only_relevant_failures_in_order() {
    for case in cases()["diagnostics"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let schema = compile_with_formats(case["schema"].clone(), true).unwrap();
        let input = &case["input"];
        let before = input.clone();
        let errors = schema.errors(input).unwrap();
        let observed = error_rows(&errors);
        assert_eq!(json!(observed), case["expected"], "{id}");
        assert_eq!(schema.check(input).unwrap(), errors.is_empty(), "{id}");
        assert_eq!(
            schema.first_error(input).unwrap().as_ref(),
            errors.first(),
            "{id}"
        );
        assert_eq!(*input, before, "{id}");
        println!(
            "ALIGNMENT {}",
            json!({"group":"diagnostics","id":id,"errors":observed})
        );
    }
    let schema = compile(json!({"$ref":"#"})).unwrap();
    assert_eq!(schema.errors(&json!(1)), Err(SchemaError::NoProgress));
    let schema = compile(json!({"required":["first"],"$ref":"#"})).unwrap();
    assert_eq!(
        error_rows(&schema.errors(&json!({})).unwrap()),
        vec![json!(["/first", "required", "missing"])]
    );
}

fn error_rows(errors: &[ValidationError]) -> Vec<Value> {
    errors
        .iter()
        .map(|error| json!([error.instance_path, error.keyword, error.reason]))
        .collect()
}

#[test]
fn single_items_are_wrapped_converted_and_then_validated() {
    for case in cases()["arrays"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let schema = compile_with_options(
            case["schema"].clone(),
            CompileOptions {
                draft: if case["draft"] == "7" {
                    Draft::Draft7
                } else {
                    Draft::Draft202012
                },
                ..CompileOptions::default()
            },
        )
        .unwrap();
        let input = &case["input"];
        let before = input.clone();
        let normalized = schema.coerce(input).unwrap();
        assert_eq!(normalized, case["normalized"], "{id}");
        let errors = schema.errors(&normalized).unwrap();
        let paths: Vec<_> = errors
            .iter()
            .map(|error| json!([error.instance_path, error.keyword]))
            .collect();
        assert_eq!(
            paths.as_slice(),
            case["errors"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
            "{id}"
        );
        assert_eq!(
            schema.check(&normalized).unwrap(),
            errors.is_empty(),
            "{id}"
        );
        if case["tool"] == true {
            let tool = compile_tool_schema(case["schema"].clone()).unwrap();
            match validate_tool_arguments(&tool, input, None).unwrap() {
                ToolArgumentOutcome::Valid { normalized: got } => {
                    assert!(errors.is_empty(), "{id}");
                    assert_eq!(got, normalized, "{id}");
                }
                ToolArgumentOutcome::Invalid { failures } => {
                    assert_eq!(failures, errors, "{id}");
                    assert!(!format!("{failures:?}").contains("DO_NOT_ECHO_INSTANCE"));
                }
                ToolArgumentOutcome::ArgumentsError => panic!("unexpected parse error in {id}"),
            }
            assert_eq!(
                validate_tool_arguments(&tool, input, Some("parse failed")).unwrap(),
                ToolArgumentOutcome::ArgumentsError
            );
        }
        assert_eq!(*input, before, "{id}");
        println!(
            "ALIGNMENT {}",
            json!({"group":"arrays","id":id,"normalized":normalized,"errors":paths})
        );
    }
    let schema = compile(json!({"type":"array","items":{"type":"integer"}})).unwrap();
    assert_eq!(
        schema.coerce(&json!(9_007_199_254_740_993_u64)).unwrap(),
        json!([9_007_199_254_740_993_u64])
    );
}
