use opi_ai::schema::{self, CompiledSchema};
use serde_json::{Value, json};

fn observed_value(value: &Value) -> Value {
    json!({
        "value": value,
        "serialization": {"text": serde_json::to_string(value).unwrap()},
    })
}

fn diagnostics(validator: &CompiledSchema, value: &Value) -> Vec<Value> {
    validator
        .errors(value)
        .unwrap()
        .into_iter()
        .map(|error| json!([error.instance_path, error.keyword, error.reason]))
        .collect()
}

fn observe(validator: &CompiledSchema, input: &Value) -> Value {
    let before = observed_value(input);
    let check: bool = validator.check(input).unwrap();
    let errors = diagnostics(validator, input);
    assert_eq!(check, errors.is_empty());
    let coerced: Value = validator.coerce(input).unwrap();
    let converted = observed_value(&coerced);
    let parsed = if validator.check(&coerced).unwrap() {
        json!({"ok": true, "output": converted})
    } else {
        json!({"ok": false, "errors": diagnostics(validator, &coerced)})
    };
    assert_eq!(observed_value(input), before);
    json!({"input": before, "check": check, "errors": errors, "converted": converted, "parsed": parsed})
}

fn main() {
    let raw = std::fs::read(std::env::args_os().nth(1).unwrap()).unwrap();
    let fixture: Value = serde_json::from_slice(&raw).unwrap();
    let mut groups = serde_json::Map::new();
    for (id, group) in fixture.as_object().unwrap() {
        let Some(schema) = group.get("schema") else {
            continue;
        };
        let validator = schema::compile(schema.clone()).unwrap();
        let rows: serde_json::Map<String, Value> = group["inputs"]
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(name, test)| test.get("json").map(|input| (name, input)))
            .map(|(name, input)| (name.clone(), observe(&validator, input)))
            .collect();
        groups.insert(
            id.clone(),
            json!({"schema_json": {"text": serde_json::to_string(schema).unwrap()}, "rows": rows}),
        );
    }

    let integers = schema::compile(schema::builders::arr(
        schema::builders::int(serde_json::Map::new()),
        serde_json::Map::new(),
    ))
    .unwrap();
    let value = integers.coerce(&json!(["42", u64::MAX])).unwrap();
    assert!(integers.check(&value).unwrap());
    let typed: Vec<u64> = serde_json::from_value(value).unwrap();
    let too_wide = json!([256]);
    assert!(integers.check(&too_wide).unwrap());
    let missing = json!({});
    let null = json!({"field": null});
    let no_field: Option<&Value> = missing.get("field");
    let null_field: Option<&Value> = null.get("field");
    println!(
        "{}",
        json!({
            "groups": groups,
            "runtime": {
                "typed_integers": typed.iter().map(u64::to_string).collect::<Vec<_>>(),
                "too_wide_for_vec_u8": serde_json::from_value::<Vec<u8>>(too_wide).is_err(),
                "undefined_token_is_invalid_json": serde_json::from_str::<Value>("undefined").is_err(),
                "bigint_suffix_is_invalid_json": serde_json::from_str::<Value>("3n").is_err(),
                "missing_from_get": no_field.is_none(),
                "null_from_get": null_field.is_some_and(Value::is_null),
            },
        })
    );
}
