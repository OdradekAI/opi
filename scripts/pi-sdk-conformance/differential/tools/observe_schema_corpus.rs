//! Drive the same fixture files through the Cargo-reported public Rust library.

use opi_ai::schema::{
    CompileOptions, CompiledSchema, Draft, compile_with_options, standard_formats,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn read(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn errors(validator: &CompiledSchema, value: &Value) -> Vec<Value> {
    validator
        .errors(value)
        .expect("explain official fixture")
        .into_iter()
        .map(|error| json!([error.instance_path, error.keyword, error.reason]))
        .collect()
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let root =
        PathBuf::from(args.next().expect("snapshot root")).join("packages/schema/test/fixtures");
    let plan = read(Path::new(&args.next().expect("corpus manifest")));
    let mut schemas: serde_json::Map<_, _> = plan["registry"]
        .as_object()
        .expect("registry")
        .iter()
        .map(|(uri, path)| {
            (
                uri.clone(),
                read(&root.join(path.as_str().expect("registry path"))),
            )
        })
        .collect();
    if let Some(documents) = plan["documents"].as_object() {
        schemas.extend(documents.clone());
    }
    let mut rows = Vec::new();
    for file in plan["tests"].as_array().expect("test files") {
        let path = file["path"].as_str().expect("test file path");
        let draft = match file["draft"].as_str() {
            Some("7") => Draft::Draft7,
            Some("2020-12") => Draft::Draft202012,
            None => Draft::default(),
            draft => panic!("unrecognized draft {draft:?}"),
        };
        let check_formats = file["formats"]
            .as_bool()
            .unwrap_or_else(|| path.contains("/optional/format/"));
        let formats = if check_formats {
            standard_formats()
        } else {
            Default::default()
        };
        let groups = match file.get("groups") {
            Some(inline) => inline.clone(),
            None => read(&root.join(path)),
        };
        for (index, group) in groups.as_array().expect("groups").iter().enumerate() {
            let validator = compile_with_options(
                group["schema"].clone(),
                CompileOptions {
                    draft,
                    schemas: schemas.clone(),
                    formats: formats.clone(),
                    ..Default::default()
                },
            )
            .unwrap_or_else(|error| panic!("{path}, group {index}: {error}"));
            for (item, test) in group["tests"]
                .as_array()
                .expect("test cases")
                .iter()
                .enumerate()
            {
                let input = &test["data"];
                let check = validator.check(input).expect("check official fixture");
                let diagnostics = errors(&validator, input);
                let normalized = validator.coerce(input).expect("coerce official fixture");
                let parsed = errors(&validator, &normalized);
                rows.push(json!({
                    "id": [path, index, item], "check": check, "errors": diagnostics,
                    "normalized": normalized, "parse": parsed,
                }));
            }
        }
    }
    println!("{}", Value::Array(rows));
}
