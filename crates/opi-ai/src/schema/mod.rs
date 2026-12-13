//! Trusted JSON Schema compilation and tool-argument validation.
//!
//! The evaluator uses an explicit work stack and reports typed failures for
//! no-progress recursion. String length bounds count Unicode code points.
//!
//! Declarations and instances use [`serde_json::Value`]. Pi's host-only
//! `bigint`, `bytes` and `undefined` types match no JSON instance. A declaration
//! with a JSON alternative can still match through that alternative. For a
//! typed result, validate the converted JSON and deserialize it into the
//! Rust type selected by the caller.
//!
//! Regex and URL/IDNA data follow the supported upstream crates.io dependency
//! profile (RDF-21), rather than a fixed Unicode release or Node runtime.
//! Dependency upgrades record the resolved versions, features and data changes;
//! they do not waive the dialect's algorithms or typed failure contracts.
//! Complete conformance and final distribution acceptance remain separate gates.
//!
//! Only structural schema edges register resource names and anchors.
//! An explicit pointer can select any JSON location.

mod admission;
pub mod builders;
pub(crate) mod ecma_number;
mod eval;
mod fast;
mod format_patterns;
mod formats;
mod guards;
mod hashing;
mod ir;
pub(crate) mod js;
mod normalize;
mod punycode;
mod refs;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

// Values owned by the schema engine may be arbitrarily deep. Keep cloning
// and release iterative without changing caller-owned serde_json values.
fn clone_value(value: &Value) -> Value {
    enum Work<'a> {
        Visit(&'a Value),
        Array(usize),
        Object(Vec<String>),
    }
    let mut work = vec![Work::Visit(value)];
    let mut values = Vec::new();
    while let Some(task) = work.pop() {
        match task {
            Work::Visit(Value::Array(items)) => {
                work.push(Work::Array(items.len()));
                work.extend(items.iter().rev().map(Work::Visit));
            }
            Work::Visit(Value::Object(map)) => {
                work.push(Work::Object(map.keys().cloned().collect()));
                work.extend(map.values().rev().map(Work::Visit));
            }
            Work::Visit(value) => values.push(value.clone()),
            Work::Array(len) => {
                let children = values.split_off(values.len() - len);
                values.push(Value::Array(children));
            }
            Work::Object(keys) => {
                let children = values.split_off(values.len() - keys.len());
                values.push(Value::Object(keys.into_iter().zip(children).collect()));
            }
        }
    }
    values.pop().expect("one cloned root")
}

fn drop_value(value: Value) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(items) => pending.extend(items),
            Value::Object(map) => pending.extend(map.into_values()),
            _ => {}
        }
    }
}

/// Typed failures of the dialect engine. Invalid instances are `Ok(false)`,
/// never errors: errors distinguish compile failure, URI/fragment decode
/// failure and no-progress recursion from ordinary non-matches.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SchemaError {
    /// A selected schema is neither a JSON object nor a boolean.
    #[error("invalid schema node at `{path}`")]
    InvalidSchema { path: String },
    /// A reference names no definition, anchor or registered document.
    #[error("unresolved schema reference `{reference}`")]
    UnresolvedRef { reference: String },
    /// A tool declaration uses a retired 2019-09 recursive reference.
    #[error("tool schema uses unsupported $recursiveRef; use a 2020-12 dynamic reference")]
    UnsupportedRecursiveRef,
    /// A selected regex failed to compile during admission or coercion.
    /// `path` is the JSON-pointer location of the leaf.
    #[error("schema regex at `{path}` failed to compile: {message}")]
    Regex { path: String, message: String },
    /// A reference fragment failed to decode.
    #[error("schema URI operation failed: {detail}")]
    Uri { detail: String },
    /// Evaluation re-entered the same compiled node and instance.
    #[error("no-progress recursion in schema evaluation")]
    NoProgress,
    /// An internal evaluator invariant was violated (a bug, not a schema
    /// property).
    #[error("internal evaluator invariant violated: {0}")]
    Internal(&'static str),
}

/// A format predicate receives only a string value.
pub type FormatCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Format assertions by schema format name. Unregistered names are annotations.
pub type FormatChecks = BTreeMap<String, FormatCheck>;

/// The optional standard format assertions, including `url` and
/// `json-pointer-uri-fragment`. Callers can extend or replace this table.
pub fn standard_formats() -> FormatChecks {
    formats::standard()
}

/// What compilation does when a reference names no target.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UnresolvedRefs {
    /// Fail during compilation.
    #[default]
    Throw,
    /// Reject only values evaluated against the unresolved reference.
    Reject,
}

/// Validation dialect for an entire compilation, including reference targets.
/// The default uses 2020-12 rules. `$schema` labels and `$vocabulary`
/// declarations do not select the dialect or change which keywords run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Draft {
    #[default]
    Draft202012,
    Draft7,
}

impl Draft {
    fn ref_only(self, schema: &Value) -> bool {
        self == Self::Draft7 && guards::is_ref(schema)
    }
}

/// Options for offline schema compilation.
#[derive(Clone, Default)]
pub struct CompileOptions {
    /// Validation rules for the root and all referenced resources.
    pub draft: Draft,
    /// String predicates to assert. The empty default treats every format as an annotation.
    pub formats: FormatChecks,
    /// Additional schema documents by URI. Compilation performs no network requests.
    pub schemas: serde_json::Map<String, Value>,
    /// How missing reference targets are handled. The default fails compilation.
    pub unresolved_refs: UnresolvedRefs,
}

/// An admitted schema: the trusted schema value plus the compiled regex
/// leaves and the evaluation mode. Cheap to clone for caching. The engine
/// releases its owned schema iteratively when the last clone is dropped,
/// including admission-error cleanup; caller-owned JSON values retain their
/// ordinary serde_json ownership.
#[derive(Clone)]
pub struct CompiledSchema {
    inner: Arc<ir::Compiled>,
    formats: Arc<FormatChecks>,
    fast: Option<Arc<fast::FastSchema>>,
}

impl std::fmt::Debug for CompiledSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledSchema")
            .field("reducer", &self.inner.reducer)
            .field("regex_nodes", &self.inner.regexes.len())
            .field("formats", &self.formats.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

pub use normalize::{ToolArgumentOutcome, validate_tool_arguments, validate_tool_call};

/// One validation error, with a JSON Pointer (empty at the root), the failed
/// keyword, and a schema-derived reason. The diagnostic omits instance values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub instance_path: String,
    pub keyword: String,
    pub reason: String,
}

/// Structural equality over JSON values, independent of object key order.
/// Integral floats equal the corresponding integer when both represent
/// exactly the same value.
pub fn equal(left: &Value, right: &Value) -> bool {
    js::js_deep_equal(left, right)
}

/// Admit a trusted schema document into the dialect IR.
///
/// Rejects selected invalid regexes and primitive nodes in reached schema
/// positions, including entries in a `properties` map.
/// Resource identifiers are indexed once. A JSON Pointer can select
/// annotation data as a schema. Format assertions are opt-in.
pub fn compile(schema: Value) -> Result<CompiledSchema, SchemaError> {
    compile_with_options(schema, CompileOptions::default())
}

/// Admit a schema with explicit control over the built-in format assertions.
/// When `check_formats` is false, `format` is treated as an annotation.
/// Structural, type, length and pattern checks still apply.
pub fn compile_with_formats(
    schema: Value,
    check_formats: bool,
) -> Result<CompiledSchema, SchemaError> {
    let formats = if check_formats {
        standard_formats()
    } else {
        FormatChecks::new()
    };
    compile_with_options(
        schema,
        CompileOptions {
            formats,
            ..CompileOptions::default()
        },
    )
}

/// Admit a schema with caller-selected formats, documents and reference policy.
pub fn compile_with_options(
    schema: Value,
    options: CompileOptions,
) -> Result<CompiledSchema, SchemaError> {
    compile_impl(schema, options, false)
}

fn compile_impl(
    schema: Value,
    options: CompileOptions,
    reject_legacy_recursion: bool,
) -> Result<CompiledSchema, SchemaError> {
    let fast_enabled = options.schemas.is_empty();
    let draft = options.draft;
    let formats = Arc::new(options.formats);
    let inner = Arc::new(ir::compile(
        schema,
        options.schemas,
        ir::AdmissionOptions {
            draft,
            unresolved_refs: options.unresolved_refs,
            reject_legacy_recursion,
        },
    )?);
    Ok(CompiledSchema {
        fast: fast::build(&inner.schema, draft, fast_enabled).map(Arc::new),
        inner,
        formats,
    })
}

/// Admit a schema for model tool calls, with the standard format assertions.
/// A reference without a target rejects arguments only when reached.
/// Legacy `$recursiveRef` is rejected at registration to preserve the
/// validation boundary for existing tool declarations.
pub fn compile_tool_schema(schema: Value) -> Result<CompiledSchema, SchemaError> {
    compile_impl(
        schema,
        CompileOptions {
            formats: standard_formats(),
            unresolved_refs: UnresolvedRefs::Reject,
            ..CompileOptions::default()
        },
        true,
    )
}

impl CompiledSchema {
    /// The trusted schema value this IR was admitted from (the root of the
    /// reference graph; normalization walks it structurally).
    pub(crate) fn root_value(&self) -> &Value {
        &self.inner.schema
    }

    /// Validate one instance against the admitted schema.
    ///
    /// Returns `Ok(true)` for a valid instance, `Ok(false)` for an invalid
    /// one, and `Err` for typed engine failures such as no-progress recursion.
    pub fn check(&self, value: &Value) -> Result<bool, SchemaError> {
        if let Some(fast) = &self.fast {
            return Ok(fast.check(value));
        }
        let mut evaluator = eval::Evaluator::new(&self.inner, &self.formats);
        evaluator.run(value)
    }

    /// Convert a copy of the input toward the schema. Call [`Self::check`] or
    /// [`Self::errors`] to verify the result before using it.
    ///
    /// Conversion can consult `patternProperties` beside a Draft 7 `$ref`
    /// when visiting an object. An invalid pattern there fails conversion
    /// with [`SchemaError::Regex`].
    /// Array conversion can use `prefixItems` in either draft.
    pub fn coerce(&self, value: &Value) -> Result<Value, SchemaError> {
        if let Some(fast) = &self.fast
            && let Some(value) = fast.coerce(value)
        {
            return Ok(value);
        }
        normalize::coerce_value(self, value)
    }

    /// Ordered diagnostics for an invalid instance. Valid instances
    /// return an empty list. Reasons can quote literals from the trusted
    /// schema. Instance values are omitted.
    pub fn errors(&self, value: &Value) -> Result<Vec<ValidationError>, SchemaError> {
        self.errors_with_detail(value, eval::LiteralDetail::Value)
    }

    fn errors_with_detail(
        &self,
        value: &Value,
        detail: eval::LiteralDetail,
    ) -> Result<Vec<ValidationError>, SchemaError> {
        if self.check(value)? {
            Ok(Vec::new())
        } else {
            eval::errors(&self.inner, &self.formats, value, detail)
        }
    }

    /// The first diagnostic from [`Self::errors`], if validation fails.
    pub fn first_error(&self, value: &Value) -> Result<Option<ValidationError>, SchemaError> {
        self.errors(value).map(|errors| errors.into_iter().next())
    }
}
