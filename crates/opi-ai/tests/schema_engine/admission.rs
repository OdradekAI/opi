//! Compile-time admission, indexed resources and recursion boundaries.

use opi_ai::schema::{
    CompileOptions, CompiledSchema, SchemaError, UnresolvedRefs, compile, compile_tool_schema,
    compile_with_options,
};
use serde_json::{Value, json};

fn rejecting_unresolved(schema: Value) -> Result<CompiledSchema, SchemaError> {
    compile_with_options(
        schema,
        CompileOptions {
            unresolved_refs: UnresolvedRefs::Reject,
            ..CompileOptions::default()
        },
    )
}

#[test]
fn admission_rejects_non_schema_roots_with_typed_errors() {
    for schema in [json!(null), json!(0), json!(""), json!([])] {
        assert!(matches!(
            compile(schema),
            Err(SchemaError::InvalidSchema { path }) if path.is_empty()
        ));
    }
}

#[test]
fn admission_requires_referenced_nodes_to_be_objects_or_booleans() {
    for keyword in ["$ref", "$dynamicRef"] {
        for target in [json!(null), json!([]), json!(0), json!("")] {
            let schema = json!({"metadata":{"leaf":target}, (keyword):"#/metadata/leaf"});
            assert!(matches!(
                rejecting_unresolved(schema),
                Err(SchemaError::InvalidSchema { path }) if path == "/metadata/leaf"
            ));
        }
        for value in [false, true] {
            let compiled =
                compile(json!({"metadata":{"leaf":value}, (keyword):"#/metadata/leaf"})).unwrap();
            assert_eq!(compiled.check(&json!(1)), Ok(value));
        }
    }
}

#[test]
fn tool_admission_rejects_legacy_recursive_assertions() {
    let schema = json!({
        "$recursiveAnchor": true, "type":"object",
        "properties":{"child":{"$recursiveRef":"#"}}
    });
    assert_eq!(
        compile(schema.clone()).unwrap().check(&json!({"child":4})),
        Ok(true)
    );
    assert!(matches!(
        compile_tool_schema(schema),
        Err(SchemaError::UnsupportedRecursiveRef)
    ));
}

fn assert_regex_path(schema: Value, path: &str) {
    assert!(
        matches!(compile(schema), Err(SchemaError::Regex { path: found, .. }) if found == path)
    );
}

#[test]
fn invalid_regexes_fail_admission_with_paths() {
    assert_regex_path(
        json!({"properties":{"a":{"pattern":"[z-a]"}}}),
        "/properties/a/pattern",
    );
    assert_regex_path(
        json!({"patternProperties":{"(":{}}}),
        "/patternProperties/(",
    );
}

#[test]
fn named_references_compile_the_selected_resource_at_its_own_base() {
    let mut schema = json!({
        "$id":"https://offline.invalid/root",
        "properties":{"p":{"$id":"branch/p","$ref":"leaf"}},
        "$defs":{
            "leaf":{"$id":"branch/leaf","pattern":"["},
            "other":{"$id":"leaf","pattern":"["}
        }
    });
    assert_regex_path(schema.clone(), "/$defs/leaf/pattern");
    schema["$defs"]["leaf"]["pattern"] = json!("^ok$");
    let compiled = compile(schema).unwrap();
    assert_eq!(compiled.check(&json!({"p":"ok"})), Ok(true));
    assert_eq!(compiled.check(&json!({"p":"bad"})), Ok(false));
}

#[test]
fn a_pointer_uses_the_indexed_base_of_the_subschema_it_crosses() {
    let schema = json!({
        "$id":"https://offline.invalid/root",
        "properties":{"p":{"$ref":"#/$defs/branch/metadata/child"}},
        "$defs":{
            "branch":{"$id":"branch/container","metadata":{"child":{"$ref":"leaf"}}},
            "leaf":{"$id":"branch/leaf","const":3}
        }
    });
    let compiled = compile(schema).unwrap();
    assert_eq!(compiled.check(&json!({"p":3})), Ok(true));
    assert_eq!(compiled.check(&json!({"p":4})), Ok(false));
}

#[test]
fn admission_keeps_unreferenced_annotations_as_data() {
    let schema = json!({
        "$defs":{"unused":{"pattern":"["}},
        "metadata":{"unused":{"$id":"https://offline.invalid/unused","pattern":"["}},
        "const":{"pattern":"["},
        "enum":[{"pattern":"["}]
    });
    let compiled = compile(schema).unwrap();
    assert_eq!(compiled.check(&json!({"pattern":"["})), Ok(true));
    assert_eq!(compiled.check(&json!({"pattern":"ok"})), Ok(false));
    assert_regex_path(json!({"anyOf":[true,{"pattern":"["}]}), "/anyOf/1/pattern");
    assert_regex_path(
        json!({"metadata":{"pattern":"["},"$ref":"#/metadata"}),
        "/metadata/pattern",
    );
}

#[test]
fn admission_reports_missing_resources_and_invalid_fragments_separately() {
    assert!(matches!(
        compile(json!({"$ref":"http://["})),
        Err(SchemaError::UnresolvedRef { .. })
    ));
    assert!(matches!(
        compile(json!({"$ref":"#/%GG"})),
        Err(SchemaError::Uri { .. })
    ));
    assert!(compile(json!({"anyOf":[true,{"$ref":"http://["}]})).is_err());
}

#[test]
fn rejected_references_follow_the_selected_applicator() {
    for (schema, value, expected) in [
        (json!({"not":{"$ref":"http://["}}), json!({}), true),
        (
            json!({"if":{"$ref":"http://["},"then":false}),
            json!({}),
            true,
        ),
        (
            json!({"patternProperties":{"^hit$":{"$ref":"http://["}}}),
            json!({"hit":1}),
            false,
        ),
        (
            json!({"allOf":[true,{"$ref":"http://["}]}),
            json!({}),
            false,
        ),
        (json!({"anyOf":[{"$ref":"http://["},true]}), json!({}), true),
        (
            json!({"if":true,"then":{"$ref":"http://["},"else":true}),
            json!({}),
            false,
        ),
        (
            json!({"if":false,"then":true,"else":{"$ref":"http://["}}),
            json!({}),
            false,
        ),
        (json!({"anyOf":[true,{"$ref":"http://["}]}), json!({}), true),
        (
            json!({"if":false,"then":{"$ref":"http://["}}),
            json!({}),
            true,
        ),
        (
            json!({"if":true,"else":{"$ref":"http://["}}),
            json!({}),
            true,
        ),
        (
            json!({"patternProperties":{"^hit$":{"$ref":"http://["}}}),
            json!({"miss":1}),
            true,
        ),
    ] {
        let compiled = rejecting_unresolved(schema.clone()).unwrap();
        assert_eq!(compiled.check(&value), Ok(expected), "{schema}: {value}");
    }
}

#[test]
fn relative_id_recursion_compiles_once_and_detects_no_progress_when_reached() {
    assert_eq!(
        compile(json!({"$id":"a/","$ref":"#"}))
            .unwrap()
            .check(&json!(1)),
        Err(SchemaError::NoProgress)
    );
    for resource in ["file:///a/", "file:///C:/a/", "custom://host/a/"] {
        let compiled = compile(json!({
            "$id":resource, "properties":{"child":{"$id":"b/","$ref":"#"}}
        }))
        .unwrap();
        assert_eq!(compiled.check(&json!({})), Ok(true));
        assert_eq!(
            compiled.check(&json!({"child":{}})),
            Err(SchemaError::NoProgress)
        );
    }
}

#[test]
fn absolute_and_file_resources_allow_productive_recursion() {
    for (root, branch) in [
        (
            "https://offline.invalid/root",
            "https://different.invalid/branch",
        ),
        ("file:///C:/a/", "file:///C:/b"),
    ] {
        let compiled = compile(json!({
            "$id":root, "type":"object",
            "properties":{"p":{"$id":branch,"$ref":root}}
        }))
        .unwrap();
        assert_eq!(compiled.check(&json!({})), Ok(true));
        assert_eq!(compiled.check(&json!({"p":{"p":{}}})), Ok(true));
        assert_eq!(compiled.check(&json!({"p":1})), Ok(false));
    }
}
