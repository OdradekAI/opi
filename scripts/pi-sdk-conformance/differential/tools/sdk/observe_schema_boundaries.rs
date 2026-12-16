//! Observe conversion and validation through the same public Rust SDK as a downstream caller.

use opi_ai::schema::{CompileOptions, CompiledSchema, Draft, SchemaError, compile_with_options};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

fn read(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn engine_error(error: SchemaError) -> Value {
    let message = error.to_string();
    match error {
        SchemaError::InvalidSchema { path } => {
            json!({"status":"error","kind":"invalid_schema","path":path,"message":message})
        }
        SchemaError::Regex { path, .. } => {
            json!({"status":"error","kind":"regex","path":path,"message":message})
        }
        _ => json!({"status":"error","kind":"other","message":message}),
    }
}

fn ok(value: impl Into<Value>) -> Value {
    json!({"status":"ok","value":value.into()})
}

fn diagnostics(schema: &CompiledSchema, value: &Value) -> Result<Vec<Value>, SchemaError> {
    schema.errors(value).map(|errors| {
        errors
            .into_iter()
            .map(|error| json!([error.instance_path, error.keyword, error.reason]))
            .collect()
    })
}

fn converted(value: Value) -> Value {
    let serialized = serde_json::to_string(&value).expect("serialize normalized value");
    let number = value.as_number().map(|number| {
        let representation = if number.is_i64() {
            "i64"
        } else if number.is_u64() {
            "u64"
        } else {
            "binary64"
        };
        (
            representation,
            format!("{:016x}", number.as_f64().unwrap().to_bits()),
        )
    });
    let mut traced = ok(value);
    traced["json"] = serialized.into();
    if let Some((representation, number_bits)) = number {
        traced["representation"] = representation.into();
        traced["number_bits"] = number_bits.into();
    }
    traced
}

fn parse(schema: &CompiledSchema, input: &Value) -> Result<Value, SchemaError> {
    let value = schema.coerce(input)?;
    let failures = diagnostics(schema, &value)?;
    Ok(if failures.is_empty() {
        converted(value)
    } else {
        json!({"status":"invalid","diagnostics":failures})
    })
}

fn observe(id: &Value, draft: &Value, schema: &Value, input: &Value) -> Value {
    let options = CompileOptions {
        draft: match draft.as_str() {
            Some("7") => Draft::Draft7,
            Some("2020-12") => Draft::Draft202012,
            _ => panic!("unknown draft {draft}"),
        },
        ..Default::default()
    };
    let validator = match compile_with_options(schema.clone(), options) {
        Ok(validator) => validator,
        Err(error) => return json!({"id":id,"draft":draft,"compile":engine_error(error)}),
    };
    json!({
        "id": id, "draft": draft, "compile": {"status":"ok"},
        "check": validator.check(input).map(ok).unwrap_or_else(engine_error),
        "errors": diagnostics(&validator, input).map(ok).unwrap_or_else(engine_error),
        "coerce": validator.coerce(input).map(converted).unwrap_or_else(engine_error),
        "parse": parse(&validator, input).unwrap_or_else(engine_error),
    })
}

fn main() {
    let plan = read(Path::new(
        &std::env::args_os().nth(1).expect("boundary manifest"),
    ));
    let mut groups = HashMap::new();
    let mut rows = Vec::new();
    for case in plan["bignum"].as_array().expect("bignum cases") {
        let path = case["path"].as_str().expect("fixture path");
        let groups = groups.entry(path).or_insert_with(|| read(Path::new(path)));
        let group = &groups[case["group"].as_u64().unwrap() as usize];
        let test = &group["tests"][case["item"].as_u64().unwrap() as usize];
        rows.push(observe(
            &case["id"],
            &case["draft"],
            &group["schema"],
            &test["data"],
        ));
    }
    let declared = read(Path::new(
        plan["declarations"].as_str().expect("declarations path"),
    ));
    for case in declared.as_array().expect("declaration cases") {
        rows.push(observe(
            &case["id"],
            &case["draft"],
            &case["schema"],
            &case["input"],
        ));
    }
    println!("{}", Value::Array(rows));
}
