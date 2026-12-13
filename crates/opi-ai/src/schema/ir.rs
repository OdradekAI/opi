//! Admission of a trusted JSON schema into the dialect IR.
//!
//! The schema stays a `serde_json::Value` (insertion-ordered via the
//! `preserve_order` feature). Regex slots are compiled when the corresponding
//! location is reached as a schema during admission.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

use super::guards;
use super::js::js_keys;
use super::refs::{Resolved, Resolver, root_base};
use super::{Draft, SchemaError, UnresolvedRefs};

type PropertyPatterns = Vec<(String, regress::Regex)>;

pub(crate) struct RegexSlot {
    path: String,
    pattern: OnceLock<Result<regress::Regex, SchemaError>>,
    property_patterns: OnceLock<Result<PropertyPatterns, SchemaError>>,
}

impl RegexSlot {
    pub(super) fn pattern(&self) -> Option<&regress::Regex> {
        self.pattern.get()?.as_ref().ok()
    }

    pub(super) fn property_patterns(&self) -> &[(String, regress::Regex)] {
        self.property_patterns
            .get()
            .and_then(|result| result.as_ref().ok())
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn admit(&self, schema: &Value) -> Result<(), SchemaError> {
        if let Some(pattern) = guards::get_str(schema, "pattern") {
            self.pattern
                .get_or_init(|| compile_regex(pattern, &format!("{}/pattern", self.path)))
                .as_ref()
                .map_err(Clone::clone)?;
        }
        self.admit_property_patterns(schema)?;
        Ok(())
    }

    /// Conversion can select property patterns beside an inert Draft 7 `$ref`
    /// without selecting that node's string `pattern`.
    pub(super) fn admit_property_patterns(
        &self,
        schema: &Value,
    ) -> Result<&[(String, regress::Regex)], SchemaError> {
        if !guards::is_pattern_properties(schema) {
            return Ok(&[]);
        }
        self.property_patterns
            .get_or_init(|| {
                let patterns = schema["patternProperties"]
                    .as_object()
                    .expect("pattern map");
                js_keys(patterns)
                    .into_iter()
                    .map(|key| {
                        let path = format!("{}/patternProperties/{}", self.path, escape_token(key));
                        Ok((key.to_owned(), compile_regex(key, &path)?))
                    })
                    .collect()
            })
            .as_ref()
            .map(Vec::as_slice)
            .map_err(Clone::clone)
    }
}

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compiled")
            .field("reducer", &self.reducer)
            .field("regex_nodes", &self.regexes.len())
            .field("plan_nodes", &self.plan_nodes.len())
            .finish_non_exhaustive()
    }
}

pub(crate) type PlanId = usize;

pub(super) type DynamicAnchors = HashMap<String, HashMap<String, PlanId>>;
pub(super) type Plans = (Vec<PlanNode>, DynamicAnchors);

/// One plan per reached schema node.
#[derive(Debug, Clone)]
pub(crate) struct PlanNode {
    pub(crate) schema_location: usize,
    pub(crate) children: Vec<PlanChild>,
    pub(crate) scope: Option<String>,
    /// `$ref` and `$dynamicRef`.
    pub(crate) refs: [RefBinding; 2],
}

/// A structurally selected child at its source keyword's build position.
#[derive(Debug, Clone)]
pub(crate) struct PlanChild {
    pub(crate) keyword: &'static str,
    pub(crate) schema: *const Value,
    pub(crate) plan: PlanId,
}

/// The admitted reference target and any runtime dynamic scope information.
#[derive(Debug, Clone)]
pub(crate) enum RefBinding {
    Unresolved,
    Target {
        plan: PlanId,
        scope: Option<String>,
        anchor: Option<String>,
    },
}

enum SchemaToken {
    Root,
    Registered(String),
    Key(String),
    Index(usize),
}

/// Flat parent links keep both lookup and destruction off the Rust call stack.
pub(super) struct SchemaPath {
    parent: Option<usize>,
    token: SchemaToken,
}

/// The admission result. The schema is heap-pinned so node pointer
/// identities captured during the admission walk stay valid for the
/// evaluator's regex cache.
pub(crate) struct Compiled {
    pub(crate) schema: Box<Value>,
    schemas: serde_json::Map<String, Value>,
    pub(crate) reducer: bool,
    pub(crate) draft: Draft,
    unresolved_refs: UnresolvedRefs,
    reject_legacy_recursion: bool,
    pub(crate) dynamic_anchors: DynamicAnchors,
    pub(crate) regexes: HashMap<*const Value, RegexSlot>,
    pub(crate) root_plan: PlanId,
    pub(crate) plan_nodes: Vec<PlanNode>,
    schema_paths: Vec<SchemaPath>,
}

// SAFETY: the raw-pointer keys in `regexes` and identities in `plan_nodes`
// refer to nodes in documents owned by Compiled. They are only hashed and
// compared. Plan lookup traverses
// safe Value references through the flat path arena. Moving the struct across
// threads does not create competing access paths.
unsafe impl Send for Compiled {}
unsafe impl Sync for Compiled {}

impl Drop for Compiled {
    fn drop(&mut self) {
        // Node identities remain pinned for the whole live generation. Detach
        // only during destruction, leaving an empty root for Box's own drop.
        super::drop_value(std::mem::take(self.schema.as_mut()));
        for (_, document) in std::mem::take(&mut self.schemas) {
            super::drop_value(document);
        }
    }
}

impl Compiled {
    pub(crate) fn schema_for_plan(&self, plan: PlanId) -> Result<&Value, SchemaError> {
        let location = self
            .plan_nodes
            .get(plan)
            .ok_or(SchemaError::Internal("schema plan does not exist"))?
            .schema_location;
        self.schema_at(location)
    }

    pub(super) fn schema_at(&self, location: usize) -> Result<&Value, SchemaError> {
        let mut schema = self.schema.as_ref();
        for token in self.path_at(location)?.into_iter().rev() {
            schema = self.at_token(schema, token)?;
        }
        Ok(schema)
    }

    fn path_at(&self, location: usize) -> Result<Vec<&SchemaToken>, SchemaError> {
        let mut tokens = Vec::new();
        let mut current = Some(location);
        while let Some(location) = current {
            let path = self
                .schema_paths
                .get(location)
                .ok_or(SchemaError::Internal("schema location does not exist"))?;
            tokens.push(&path.token);
            current = path.parent;
        }
        Ok(tokens)
    }

    fn at_token<'a>(
        &'a self,
        parent: &'a Value,
        token: &SchemaToken,
    ) -> Result<&'a Value, SchemaError> {
        match token {
            SchemaToken::Root => Some(self.schema.as_ref()),
            SchemaToken::Registered(uri) => self.schemas.get(uri),
            SchemaToken::Key(key) => parent.get(key.as_str()),
            SchemaToken::Index(index) => parent.get(*index),
        }
        .ok_or(SchemaError::Internal(
            "schema location does not match the document",
        ))
    }

    pub(super) fn resolver(&self) -> Resolver<'_> {
        Resolver::new(&self.schema, &self.schemas, self.draft)
    }

    // The normalizer needs these positions only for a declaration that the
    // validation keywords did not select. Rebuild the index on that slow path.
    pub(super) fn locations(&self) -> Result<HashMap<*const Value, usize>, SchemaError> {
        let mut nodes = Vec::with_capacity(self.schema_paths.len());
        for path in &self.schema_paths {
            let parent = path.parent.map_or(self.schema.as_ref(), |id| nodes[id]);
            nodes.push(self.at_token(parent, &path.token)?);
        }
        Ok(nodes
            .into_iter()
            .enumerate()
            .map(|(id, node)| (node as *const Value, id))
            .collect())
    }

    pub(super) fn probe_entry<'a>(
        &'a self,
        resolver: &Resolver<'a>,
        schema: &'a Value,
        location: usize,
    ) -> Result<Resolved<'a>, SchemaError> {
        let tokens = self.path_at(location)?;
        let mut base = root_base();
        let mut ancestor = self.schema.as_ref();
        for (index, token) in tokens.iter().rev().enumerate() {
            if let SchemaToken::Registered(uri) = token {
                base = uri.as_str().into();
            }
            if index + 1 == tokens.len() {
                break;
            }
            ancestor = self.at_token(ancestor, token)?;
            base = resolver.base_for(ancestor, base);
        }
        Ok(Resolved { schema, base })
    }

    pub(super) fn admit_entry<'a>(
        &'a self,
        resolver: &mut Resolver<'a>,
        locations: &HashMap<*const Value, usize>,
        entry: Resolved<'a>,
    ) -> Result<Plans, SchemaError> {
        super::admission::admit(
            resolver,
            AdmissionOptions {
                draft: self.draft,
                unresolved_refs: self.unresolved_refs,
                reject_legacy_recursion: self.reject_legacy_recursion,
            },
            super::admission::SchemaIndex {
                regexes: &self.regexes,
                locations,
                paths: &self.schema_paths,
            },
            entry,
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct AdmissionOptions {
    pub(super) draft: Draft,
    pub(super) unresolved_refs: UnresolvedRefs,
    pub(super) reject_legacy_recursion: bool,
}

pub(super) fn compile(
    schema: Value,
    schemas: serde_json::Map<String, Value>,
    options: AdmissionOptions,
) -> Result<Compiled, SchemaError> {
    let mut compiled = Compiled {
        schema: Box::new(schema),
        schemas: super::refs::normalize_registry(schemas),
        reducer: false,
        draft: options.draft,
        unresolved_refs: options.unresolved_refs,
        reject_legacy_recursion: options.reject_legacy_recursion,
        dynamic_anchors: HashMap::new(),
        regexes: HashMap::new(),
        root_plan: 0,
        plan_nodes: Vec::new(),
        schema_paths: Vec::new(),
    };
    let Compiled {
        schema,
        schemas,
        reducer,
        regexes,
        schema_paths,
        ..
    } = &mut compiled;
    let mut schema_locations = HashMap::new();
    walk(
        schema,
        SchemaToken::Root,
        regexes,
        reducer,
        &mut schema_locations,
        schema_paths,
    );
    for (uri, document) in schemas.iter() {
        walk(
            document,
            SchemaToken::Registered(uri.clone()),
            regexes,
            reducer,
            &mut schema_locations,
            schema_paths,
        );
    }
    *reducer &= options.draft != Draft::Draft7;
    let mut resolver = compiled.resolver();
    let entry = Resolved {
        schema: &compiled.schema,
        base: root_base(),
    };
    let (plan_nodes, dynamic_anchors) =
        compiled.admit_entry(&mut resolver, &schema_locations, entry)?;
    drop(resolver);
    compiled.plan_nodes = plan_nodes;
    compiled.dynamic_anchors = dynamic_anchors;
    Ok(compiled)
}

fn escape_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn compile_regex(pattern: &str, path: &str) -> Result<regress::Regex, SchemaError> {
    regress::Regex::with_flags(pattern, "u").map_err(|error| SchemaError::Regex {
        path: path.to_string(),
        message: error.to_string(),
    })
}

/// Subschemas whose assertions participate in evaluation, split around references.
pub(super) type SchemaChildren<'a> = Vec<(&'static str, &'a Value)>;

pub(super) fn schema_children(
    schema: &Value,
    draft: Draft,
) -> (SchemaChildren<'_>, SchemaChildren<'_>) {
    let mut children = Vec::new();
    let modern = draft != Draft::Draft7;
    if guards::is_additional_properties(schema) {
        children.push((
            "additionalProperties",
            guards::get(schema, "additionalProperties").unwrap(),
        ));
    }
    for (keyword, selected) in [
        ("dependencies", guards::is_dependencies(schema)),
        (
            "dependentSchemas",
            modern && guards::is_dependent_schemas(schema),
        ),
        ("patternProperties", guards::is_pattern_properties(schema)),
        ("properties", guards::is_properties(schema)),
    ] {
        if selected && let Some(map) = guards::get(schema, keyword).and_then(Value::as_object) {
            children.extend(
                js_keys(map)
                    .into_iter()
                    .map(|key| &map[key])
                    // Array-valued dependencies list required keys.
                    .filter(|value| keyword != "dependencies" || !value.is_array())
                    .map(|value| (keyword, value)),
            );
        }
    }
    for (keyword, selected) in [
        ("propertyNames", guards::is_property_names(schema)),
        (
            "additionalItems",
            guards::is_additional_items(schema)
                && guards::is_items(schema)
                && guards::is_items_sized(schema),
        ),
        ("contains", guards::is_contains(schema)),
    ] {
        if selected {
            children.push((keyword, guards::get(schema, keyword).unwrap()));
        }
    }
    if guards::is_items(schema) {
        let items = guards::get(schema, "items").unwrap();
        if let Some(items) = items.as_array() {
            children.extend(items.iter().map(|item| ("items", item)));
        } else {
            children.push(("items", items));
        }
    }
    // Each contains stage uses the same compiled child.
    for (keyword, selected) in [
        ("maxContains", guards::is_max_contains(schema)),
        ("minContains", guards::is_min_contains(schema)),
    ] {
        if modern && selected && guards::is_contains(schema) {
            children.push((keyword, guards::get(schema, "contains").unwrap()));
        }
    }
    if modern && guards::is_prefix_items(schema) {
        children.extend(
            guards::get(schema, "prefixItems")
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .map(|item| ("prefixItems", item)),
        );
    }
    let before_references = children;
    let mut children = Vec::new();
    for (keyword, selected) in [
        ("if", guards::is_if(schema)),
        ("then", guards::is_if(schema) && guards::is_then(schema)),
        ("else", guards::is_if(schema) && guards::is_else(schema)),
        ("not", guards::is_not(schema)),
    ] {
        if selected {
            children.push((keyword, guards::get(schema, keyword).unwrap()));
        }
    }
    for (keyword, selected) in [
        ("allOf", guards::is_all_of(schema)),
        ("anyOf", guards::is_any_of(schema)),
        ("oneOf", guards::is_one_of(schema)),
    ] {
        if selected {
            let value = guards::get(schema, keyword).unwrap();
            if let Some(items) = value.as_array() {
                children.extend(items.iter().map(|item| (keyword, item)));
            } else {
                children.push((keyword, value));
            }
        }
    }
    for (keyword, selected) in [
        ("unevaluatedItems", guards::is_unevaluated_items(schema)),
        (
            "unevaluatedProperties",
            guards::is_unevaluated_properties(schema),
        ),
    ] {
        if modern && selected {
            children.push((keyword, guards::get(schema, keyword).unwrap()));
        }
    }
    (before_references, children)
}

fn walk(
    root: &Value,
    root_token: SchemaToken,
    regexes: &mut HashMap<*const Value, RegexSlot>,
    reducer: &mut bool,
    schema_locations: &mut HashMap<*const Value, usize>,
    schema_paths: &mut Vec<SchemaPath>,
) {
    // Every value receives a flat location. Discovery and later path lookup
    // use explicit stacks, so schema depth never consumes the Rust call stack.
    let root_location = schema_paths.len();
    schema_paths.push(SchemaPath {
        parent: None,
        token: root_token,
    });
    let mut stack = vec![(root, root_location)];
    while let Some((value, location)) = stack.pop() {
        schema_locations.insert(value as *const Value, location);
        let Value::Object(map) = value else {
            if let Value::Array(items) = value {
                for (index, item) in items.iter().enumerate().rev() {
                    let child_location = schema_paths.len();
                    schema_paths.push(SchemaPath {
                        parent: Some(location),
                        token: SchemaToken::Index(index),
                    });
                    stack.push((item, child_location));
                }
            }
            continue;
        };
        if guards::is_pattern(value) || guards::is_pattern_properties(value) {
            regexes.insert(
                value as *const Value,
                RegexSlot {
                    path: render_path(schema_paths, location),
                    pattern: OnceLock::new(),
                    property_patterns: OnceLock::new(),
                },
            );
        }
        // Source HasUnevaluated inspects every JSON object, including const /
        // enum data that a reference may select. This chooses tracking mode;
        // Admission separately selects which regexes are schemas.
        if guards::is_unevaluated_items(value) || guards::is_unevaluated_properties(value) {
            *reducer = true;
        }
        for key in js_keys(map).into_iter().rev() {
            let child_location = schema_paths.len();
            schema_paths.push(SchemaPath {
                parent: Some(location),
                token: SchemaToken::Key(key.to_owned()),
            });
            stack.push((&map[key], child_location));
        }
    }
}

pub(super) fn render_path(schema_paths: &[SchemaPath], location: usize) -> String {
    let mut tokens = Vec::new();
    let mut current = Some(location);
    while let Some(location) = current {
        let path = &schema_paths[location];
        tokens.push(&path.token);
        current = path.parent;
    }
    let mut rendered = String::new();
    for token in tokens.into_iter().rev() {
        match token {
            SchemaToken::Root => {}
            SchemaToken::Registered(uri) => {
                rendered.push_str(uri);
                rendered.push('#');
            }
            SchemaToken::Key(key) => {
                rendered.push('/');
                rendered.push_str(&escape_token(key));
            }
            SchemaToken::Index(index) => {
                rendered.push('/');
                rendered.push_str(&index.to_string());
            }
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::{compile as compile_ir, *};
    use serde_json::json;

    fn compile(schema: Value) -> Result<Compiled, SchemaError> {
        compile_ir(schema, serde_json::Map::new(), AdmissionOptions::default())
    }

    fn compile_ok(schema: Value) -> Compiled {
        compile(schema).expect("compiles")
    }

    #[test]
    fn valid_patterns_compile_into_the_node_cache() {
        let compiled = compile_ok(json!({"type": "string", "pattern": "^a+$"}));
        assert!(!compiled.reducer);
        assert_eq!(compiled.regexes.len(), 1);
    }

    #[test]
    fn invalid_pattern_fails_admission_with_its_path() {
        let error = compile(json!({"properties": {"a": {"pattern": "[z-a]"}}})).unwrap_err();
        match error {
            SchemaError::Regex { path, .. } => assert_eq!(path, "/properties/a/pattern"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn invalid_pattern_in_an_unvisited_anyof_arm_still_fails_admission() {
        // The source compiler eagerly builds structurally selected arms,
        // including arms whose instance check would not be visited.
        let error =
            compile(json!({"anyOf": [{"const": 1}, {"pattern": "\\u{110000}"}]})).unwrap_err();
        assert!(matches!(error, SchemaError::Regex { .. }));
    }

    #[test]
    fn regexes_inside_const_and_enum_are_not_selected() {
        let compiled = compile_ok(json!({"const": {"pattern": "[z-a]"}}));
        assert!(compiled.regexes.values().all(|slot| {
            slot.pattern.get().is_none() && slot.property_patterns.get().is_none()
        }));
    }

    #[test]
    fn unevaluated_keywords_select_reducer_mode() {
        let compiled = compile_ok(json!({"properties": {"a": {}}, "unevaluatedProperties": false}));
        assert!(compiled.reducer);
        let compiled = compile_ok(json!({"unevaluatedItems": {}}));
        assert!(compiled.reducer);
        let compiled = compile_ok(json!({"properties": {"a": {}}}));
        assert!(!compiled.reducer);
    }

    #[test]
    fn pattern_properties_keys_compile_in_schema_order() {
        let compiled = compile_ok(json!({"patternProperties": {"^b": {}, "^a": {}}}));
        let slot = compiled.regexes.values().next().unwrap();
        let keys: Vec<&str> = slot
            .property_patterns()
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(keys, vec!["^b", "^a"]);
    }
}
