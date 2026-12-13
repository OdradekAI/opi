//! Boolean evaluation of an admitted JSON Schema on an explicit work stack.
//!
//! Two modes, selected at admission by whether any `unevaluatedItems` /
//! `unevaluatedProperties` keyword is structurally present:
//!
//! * fast mode — pure boolean evaluation; `allOf`/`anyOf` short-circuit like
//!   the emitted `&&`/`||` chains, `oneOf` counts all arms, and no evaluated
//!   facts are recorded.
//! * reducer mode — child locations have separate facts, and an in-place
//!   subschema with `unevaluated*` starts with its own facts. Successful
//!   applicator branches can contribute facts at the same instance location.
//!   `contains` records the matching indices of its own array.
//!
//! Traversal uses heap frames so schema depth cannot exhaust the Rust call
//! stack. References follow bindings frozen during compilation. Re-entering
//! the exact `(compiled plan, instance location)` state that is still active
//! on the current path is a typed `NoProgress` failure — productive recursion
//! through instance descent continues without exhausting the Rust call stack.
//! There are no depth, node, arm or error-count limits and no I/O.

use std::borrow::Cow;
mod explain;

pub(super) use explain::{LiteralDetail, errors};

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::guards;
use super::hashing;
use super::ir::{Compiled, DynamicAnchors, PlanId, PlanNode, RefBinding, RegexSlot};
use super::js::{integer_value, js_deep_equal, js_keys, number_cmp, type_matches};
use super::{Draft, FormatChecks, SchemaError};

#[derive(Default, Clone)]
struct CtxFrame {
    indices: HashSet<u64>,
    keys: HashSet<String>,
}

/// Synthetic child values (object keys validated as strings).
type ValueRef<'a> = Cow<'a, Value>;

fn as_value<'v>(value: &'v ValueRef<'_>) -> &'v Value {
    value.as_ref()
}

/// Input delivered to the top frame on each step.
enum Input {
    Start,
    Child(bool),
}

// This transient result moves a frame directly into the evaluator's work
// vector; boxing it would allocate on every child transition.
#[allow(clippy::large_enum_variant)]
enum Step<'a> {
    Done(bool),
    Child(Frame<'a>),
}

/// JSON-pointer token escaping (RFC 6901 `~0`/`~1`).
fn pointer_escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn child_pointer(base: &str, token: &str) -> String {
    format!("{}/{}", base, pointer_escape(token))
}

fn index_pointer(base: &str, idx: usize) -> String {
    format!("{base}/{idx}")
}

// ------------------------------------------------------------------
// Frames
// ------------------------------------------------------------------

/// Keyword pipeline for one schema node.
struct NodeFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    value: ValueRef<'a>,
    stages: Vec<Stage<'a>>,
    stage_idx: usize,
    visit_key: Option<VisitKey>,
    ctx_pushed: bool,
    scope_pushed: bool,
    /// A check at a child location or through a non-annotating applicator
    /// drops the facts it collected when it returns to its parent.
    discard_facts: bool,
}

#[derive(Clone)]
enum Stage<'a> {
    // leaf stages (evaluated inline during the scan)
    TypeLeaf,
    RequiredLeaf,
    DependentRequiredLeaf,
    MinPropertiesLeaf,
    MaxPropertiesLeaf,
    MaxItemsLeaf,
    MinItemsLeaf,
    UniqueItemsLeaf,
    MaxLengthLeaf,
    MinLengthLeaf,
    FormatLeaf,
    PatternLeaf,
    ExclusiveMaximumLeaf,
    ExclusiveMinimumLeaf,
    MaximumLeaf,
    MinimumLeaf,
    MultipleOfLeaf,
    ConstLeaf,
    EnumLeaf,
    // child stages
    AdditionalProperties {
        node: &'a Value,
        schema: &'a Value,
    },
    Dependencies {
        keyword: &'static str,
        entries: Vec<(&'a str, &'a Value)>,
        empty_shortcut: bool,
    },
    PatternProperties {
        node: &'a Value,
        patterns: &'a [(String, regress::Regex)],
    },
    Properties {
        entries: Vec<(&'a str, &'a Value)>,
    },
    PropertyNames {
        schema: &'a Value,
        keys: Vec<String>,
    },
    AdditionalItems {
        schema: &'a Value,
        items_len: usize,
    },
    Contains {
        schema: &'a Value,
        min_contains_zero: bool,
    },
    Items {
        node: &'a Value,
    },
    MinContains {
        schema: &'a Value,
        limit: f64,
    },
    MaxContains {
        schema: &'a Value,
        limit: f64,
    },
    PrefixItems {
        items: &'a [Value],
    },
    IfThenElse {
        schema: &'a Value,
    },
    ResolveRef,
    ResolveDynamicRef,
    Not,
    Arms {
        kind: ArmKind,
        arms: &'a [Value],
    },
    UnevaluatedItems {
        schema: &'a Value,
    },
    UnevaluatedProperties {
        schema: &'a Value,
        keys: Vec<String>,
    },
}

/// Upstream keyword names kept verbatim (`allOf`/`anyOf`/`oneOf`).
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, PartialEq)]
enum ArmKind {
    AllOf,
    AnyOf,
    OneOf,
}

struct ArmsFrame<'a> {
    plan: PlanId,
    keyword: &'static str,
    kind: ArmKind,
    arms: &'a [Value],
    value: ValueRef<'a>,
    arm_idx: usize,
    passed: usize,
    passed_facts: Vec<CtxFrame>,
    saved_ctx: Option<Vec<CtxFrame>>,
    /// `not` semantics over a single arm (negation; no fact merge).
    not_mode: bool,
}

struct RefFrame<'a> {
    plan: PlanId,
    target: &'a Value,
    value: ValueRef<'a>,
    scope: Option<&'a str>,
    scope_pushed: bool,
    saved_ctx: Option<Vec<CtxFrame>>,
}

struct ContainsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    idx: usize,
    matched: bool,
    record_indices: bool,
}

struct MinContainsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    idx: usize,
    limit: f64,
    count: u64,
    record_indices: bool,
}

struct MaxContainsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    idx: usize,
    limit: f64,
    count: u64,
}

struct ItemsSizedFrame<'a> {
    plan: PlanId,
    items: &'a [Value],
    array: &'a [Value],
    idx: usize,
}

struct ItemsUnsizedFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    idx: usize,
}

struct AdditionalItemsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    items_len: usize,
    idx: usize,
}

struct PrefixItemsFrame<'a> {
    plan: PlanId,
    items: &'a [Value],
    array: &'a [Value],
    idx: usize,
}

struct PropertiesFrame<'a> {
    plan: PlanId,
    entries: Vec<(&'a str, &'a Value)>,
    map: &'a serde_json::Map<String, Value>,
    idx: usize,
}

struct PatternPropertiesFrame<'a> {
    plan: PlanId,
    patterns: &'a [(String, regress::Regex)],
    pattern_map: &'a serde_json::Map<String, Value>,
    value_map: &'a serde_json::Map<String, Value>,
    pattern_idx: usize,
    key_idx: usize,
    keys: Vec<String>,
}

struct AdditionalPropsFrame<'a> {
    plan: PlanId,
    node: &'a Value,
    schema: &'a Value,
    value_map: &'a serde_json::Map<String, Value>,
    keys: Vec<String>,
    idx: usize,
}

struct PropertyNamesFrame<'a> {
    plan: PlanId,
    /// Instance pointer of the object (failure reporting only; name-string
    schema: &'a Value,
    keys: Vec<String>,
    idx: usize,
}

struct DepsFrame<'a> {
    plan: PlanId,
    keyword: &'static str,
    entries: Vec<(&'a str, &'a Value)>,
    value: ValueRef<'a>,
    idx: usize,
}

struct IfThenElseFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    value: ValueRef<'a>,
    phase: IfPhase,
    saved_ctx: Option<Vec<CtxFrame>>,
}

enum IfPhase {
    Condition,
    Branch,
}

struct UnevaluatedItemsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    array: &'a [Value],
    idx: usize,
}

struct UnevaluatedPropsFrame<'a> {
    plan: PlanId,
    schema: &'a Value,
    value_map: &'a serde_json::Map<String, Value>,
    keys: Vec<String>,
    idx: usize,
}

enum Frame<'a> {
    Node(NodeFrame<'a>),
    Arms(ArmsFrame<'a>),
    Ref(RefFrame<'a>),
    Contains(ContainsFrame<'a>),
    MinContains(MinContainsFrame<'a>),
    MaxContains(MaxContainsFrame<'a>),
    ItemsSized(ItemsSizedFrame<'a>),
    ItemsUnsized(ItemsUnsizedFrame<'a>),
    AdditionalItems(AdditionalItemsFrame<'a>),
    PrefixItems(PrefixItemsFrame<'a>),
    Properties(PropertiesFrame<'a>),
    PatternProperties(PatternPropertiesFrame<'a>),
    AdditionalProps(AdditionalPropsFrame<'a>),
    PropertyNames(PropertyNamesFrame<'a>),
    Deps(DepsFrame<'a>),
    IfThenElse(IfThenElseFrame<'a>),
    UnevaluatedItems(UnevaluatedItemsFrame<'a>),
    UnevaluatedProps(UnevaluatedPropsFrame<'a>),
}

// ------------------------------------------------------------------
// Evaluator
// ------------------------------------------------------------------

pub(crate) struct Evaluator<'a> {
    compiled: &'a Compiled,
    plans: &'a [PlanNode],
    dynamic_anchors: &'a DynamicAnchors,
    reducer: bool,
    formats: &'a FormatChecks,
    regexes: &'a HashMap<*const Value, RegexSlot>,
    ctx: Vec<CtxFrame>,
    active: HashSet<VisitKey>,
    scope: Vec<&'a str>,
    work: Vec<Frame<'a>>,
    skip_root_unevaluated: bool,
}

impl<'a> Evaluator<'a> {
    pub(crate) fn new(compiled: &'a Compiled, formats: &'a FormatChecks) -> Self {
        Self::with_plans(
            compiled,
            formats,
            &compiled.plan_nodes,
            &compiled.dynamic_anchors,
        )
    }

    pub(super) fn with_plans(
        compiled: &'a Compiled,
        formats: &'a FormatChecks,
        plans: &'a [PlanNode],
        dynamic_anchors: &'a DynamicAnchors,
    ) -> Self {
        let mut ctx = Vec::new();
        if compiled.reducer {
            ctx.push(CtxFrame::default());
        }
        Self {
            compiled,
            plans,
            dynamic_anchors,
            reducer: compiled.reducer,
            formats,
            regexes: &compiled.regexes,
            ctx,
            active: HashSet::new(),
            scope: Vec::new(),
            work: Vec::new(),
            skip_root_unevaluated: false,
        }
    }

    fn schema_for_plan(&self, plan: PlanId) -> Result<&'a Value, SchemaError> {
        self.compiled.schema_at(
            self.plans
                .get(plan)
                .ok_or(SchemaError::Internal("schema plan does not exist"))?
                .schema_location,
        )
    }

    fn child_plan(
        &self,
        parent: PlanId,
        keyword: &str,
        schema: &Value,
    ) -> Result<PlanId, SchemaError> {
        self.plans
            .get(parent)
            .ok_or(SchemaError::Internal("parent schema plan does not exist"))?
            .children
            .iter()
            .find(|child| child.keyword == keyword && std::ptr::eq(child.schema, schema))
            .map(|child| child.plan)
            .ok_or(SchemaError::Internal(
                "structural child plan does not exist",
            ))
    }

    pub(crate) fn run(&mut self, value: &'a Value) -> Result<bool, SchemaError> {
        self.run_plan(self.compiled.root_plan, value)
    }

    pub(crate) fn run_plan(&mut self, plan: PlanId, value: &'a Value) -> Result<bool, SchemaError> {
        self.work.push(Frame::Node(NodeFrame {
            plan,
            schema: self.schema_for_plan(plan)?,
            value: Cow::Borrowed(value),
            stages: Vec::new(),
            stage_idx: 0,
            visit_key: None,
            ctx_pushed: false,
            scope_pushed: false,
            discard_facts: false,
        }));
        let mut input = Input::Start;
        loop {
            let mut frame = self.work.pop().expect("work stack cannot be empty at step");
            let step = frame.step(self, input)?;
            match step {
                Step::Child(child) => {
                    self.work.push(frame);
                    self.work.push(child);
                    input = Input::Start;
                }
                Step::Done(result) => {
                    if self.work.is_empty() {
                        return Ok(result);
                    }
                    input = Input::Child(result);
                }
            }
        }
    }

    // -- context helpers ---------------------------------------------------

    fn add_key(&mut self, key: &str) {
        if self.reducer
            && let Some(top) = self.ctx.last_mut()
        {
            top.keys.insert(key.to_string());
        }
    }

    fn add_index(&mut self, index: u64) {
        if self.reducer
            && let Some(top) = self.ctx.last_mut()
        {
            top.indices.insert(index);
        }
    }

    fn top_indices(&self) -> Option<&HashSet<u64>> {
        self.ctx.last().map(|frame| &frame.indices)
    }

    fn top_keys(&self) -> Option<&HashSet<String>> {
        self.ctx.last().map(|frame| &frame.keys)
    }

    // -- ancestry ----------------------------------------------------------

    fn visit_key(&self, plan: PlanId, value: &ValueRef<'_>) -> VisitKey {
        let value = match value {
            Cow::Borrowed(value) => ValueIdentity::Borrowed(*value as *const Value as usize),
            // Synthetic object keys use content identity, as repeated key
            // strings denote the same primitive value in the source engine.
            Cow::Owned(value) => ValueIdentity::Synthetic(value.to_string()),
        };
        VisitKey { plan, value }
    }

    fn enter_visit(&mut self, key: &VisitKey) -> Result<(), SchemaError> {
        if !self.active.insert(key.clone()) {
            return Err(SchemaError::NoProgress);
        }
        Ok(())
    }

    fn exit_visit(&mut self, key: &VisitKey) {
        self.active.remove(key);
    }

    fn push_scope(&mut self, scope: Option<&'a str>) -> bool {
        if let Some(scope) = scope
            && !self.dynamic_anchors.is_empty()
            && self.scope.last() != Some(&scope)
        {
            self.scope.push(scope);
            return true;
        }
        false
    }

    fn dynamic_target(&self, name: &str) -> Option<PlanId> {
        self.scope
            .iter()
            .find_map(|scope| self.dynamic_anchors.get(*scope)?.get(name).copied())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct VisitKey {
    plan: PlanId,
    value: ValueIdentity,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ValueIdentity {
    Borrowed(usize),
    Synthetic(String),
}

// ------------------------------------------------------------------
// Stage construction and leaf evaluation
// ------------------------------------------------------------------

fn is_multiple_of(dividend: f64, divisor: f64) -> bool {
    // Source Guard.IsMultipleOf (number branch; BigInt unreachable for JSON).
    let tolerance = 1e-10;
    let dividend_is_integer = dividend.is_finite() && dividend.fract() == 0.0;
    if dividend_is_integer && (1.0 / divisor).fract() == 0.0 {
        return true;
    }
    let rem = dividend % divisor;
    rem.abs()
        .min((rem - divisor).abs())
        .min((rem + divisor).abs())
        < tolerance
}

fn integer_or_integral_float(number: &serde_json::Number) -> Option<i128> {
    integer_value(number).or_else(|| {
        let float = number.as_f64()?;
        (float.fract() == 0.0 && float >= i128::MIN as f64 && float < -(i128::MIN as f64))
            .then_some(float as i128)
    })
}

fn number_is_multiple_of(dividend: &serde_json::Number, divisor: &serde_json::Number) -> bool {
    // Preserve native integer remainders instead of acquiring JavaScript's
    // parse-time rounding. Integral float spellings denote the same values;
    // pure floats retain the source tolerance and reciprocal shortcut below.
    if (integer_value(dividend).is_some() || integer_value(divisor).is_some())
        && let (Some(dividend), Some(divisor)) = (
            integer_or_integral_float(dividend),
            integer_or_integral_float(divisor),
        )
    {
        return divisor != 0 && (divisor == -1 || dividend % divisor == 0);
    }
    is_multiple_of(
        dividend.as_f64().unwrap_or(f64::NAN),
        divisor.as_f64().unwrap_or(f64::NAN),
    )
}

fn covered_key(ev: &Evaluator<'_>, node: &Value, key: &str) -> bool {
    if guards::is_properties(node)
        && let Some(props) = guards::get(node, "properties").and_then(Value::as_object)
        && props.contains_key(key)
    {
        return true;
    }
    pattern_list(ev, node)
        .iter()
        .any(|(_, regex)| regex.find(key).is_some())
}

fn build_stages<'a>(ev: &Evaluator<'a>, schema: &'a Value, value: &Value) -> Vec<Stage<'a>> {
    fn owned_keys(map: &serde_json::Map<String, Value>) -> Vec<String> {
        js_keys(map).into_iter().map(str::to_string).collect()
    }
    if ev.compiled.draft.ref_only(schema) {
        return vec![Stage::ResolveRef];
    }
    let modern = ev.compiled.draft != Draft::Draft7;
    let mut stages: Vec<Stage<'a>> = Vec::new();
    if guards::is_type(schema) {
        stages.push(Stage::TypeLeaf);
    }
    if let Some(map) = value.as_object() {
        if guards::is_required(schema) {
            stages.push(Stage::RequiredLeaf);
        }
        if guards::is_additional_properties(schema) {
            stages.push(Stage::AdditionalProperties {
                node: schema,
                schema: guards::get(schema, "additionalProperties").unwrap(),
            });
        }
        if guards::is_dependencies(schema) {
            stages.push(Stage::Dependencies {
                keyword: "dependencies",
                entries: dep_entries(guards::get(schema, "dependencies").unwrap()),
                empty_shortcut: true,
            });
        }
        if modern && guards::is_dependent_required(schema) {
            stages.push(Stage::DependentRequiredLeaf);
        }
        if modern && guards::is_dependent_schemas(schema) {
            stages.push(Stage::Dependencies {
                keyword: "dependentSchemas",
                entries: dep_entries(guards::get(schema, "dependentSchemas").unwrap()),
                empty_shortcut: true,
            });
        }
        if guards::is_pattern_properties(schema) {
            stages.push(Stage::PatternProperties {
                node: schema,
                patterns: pattern_list(ev, schema),
            });
        }
        if guards::is_properties(schema) {
            stages.push(Stage::Properties {
                entries: prop_entries(guards::get(schema, "properties").unwrap()),
            });
        }
        if guards::is_property_names(schema) {
            stages.push(Stage::PropertyNames {
                schema: guards::get(schema, "propertyNames").unwrap(),
                keys: owned_keys(map),
            });
        }
        if guards::is_min_properties(schema) {
            stages.push(Stage::MinPropertiesLeaf);
        }
        if guards::is_max_properties(schema) {
            stages.push(Stage::MaxPropertiesLeaf);
        }
    }
    if let Some(array) = value.as_array() {
        let _ = array;
        if guards::is_additional_items(schema)
            && guards::is_items(schema)
            && guards::is_items_sized(schema)
        {
            stages.push(Stage::AdditionalItems {
                schema: guards::get(schema, "additionalItems").unwrap(),
                items_len: guards::get(schema, "items")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0),
            });
        }
        if guards::is_contains(schema) {
            let min_zero = modern
                && guards::is_min_contains(schema)
                && guards::get_f64(schema, "minContains") == Some(0.0);
            stages.push(Stage::Contains {
                schema: guards::get(schema, "contains").unwrap(),
                min_contains_zero: min_zero,
            });
        }
        if guards::is_items(schema) {
            stages.push(Stage::Items { node: schema });
        }
        if modern && guards::is_max_contains(schema) && guards::is_contains(schema) {
            stages.push(Stage::MaxContains {
                schema: guards::get(schema, "contains").unwrap(),
                limit: guards::get_f64(schema, "maxContains").unwrap(),
            });
        }
        if guards::is_max_items(schema) {
            stages.push(Stage::MaxItemsLeaf);
        }
        if modern && guards::is_min_contains(schema) && guards::is_contains(schema) {
            stages.push(Stage::MinContains {
                schema: guards::get(schema, "contains").unwrap(),
                limit: guards::get_f64(schema, "minContains").unwrap(),
            });
        }
        if guards::is_min_items(schema) {
            stages.push(Stage::MinItemsLeaf);
        }
        if modern && guards::is_prefix_items(schema) {
            stages.push(Stage::PrefixItems {
                items: guards::get(schema, "prefixItems")
                    .and_then(Value::as_array)
                    .unwrap(),
            });
        }
        if guards::is_unique_items(schema) {
            stages.push(Stage::UniqueItemsLeaf);
        }
    }
    if value.is_string() {
        if guards::is_max_length(schema) {
            stages.push(Stage::MaxLengthLeaf);
        }
        if guards::is_min_length(schema) {
            stages.push(Stage::MinLengthLeaf);
        }
        if guards::is_format(schema) {
            stages.push(Stage::FormatLeaf);
        }
        if guards::is_pattern(schema) {
            stages.push(Stage::PatternLeaf);
        }
    }
    if value.is_number() {
        if guards::is_exclusive_maximum(schema) {
            stages.push(Stage::ExclusiveMaximumLeaf);
        }
        if guards::is_exclusive_minimum(schema) {
            stages.push(Stage::ExclusiveMinimumLeaf);
        }
        if guards::is_maximum(schema) {
            stages.push(Stage::MaximumLeaf);
        }
        if guards::is_minimum(schema) {
            stages.push(Stage::MinimumLeaf);
        }
        if guards::is_multiple_of(schema) {
            stages.push(Stage::MultipleOfLeaf);
        }
    }
    if guards::is_ref(schema) {
        stages.push(Stage::ResolveRef);
    }
    if modern && guards::is_dynamic_ref(schema) {
        stages.push(Stage::ResolveDynamicRef);
    }
    if guards::is_const(schema) {
        stages.push(Stage::ConstLeaf);
    }
    if guards::is_enum(schema) {
        stages.push(Stage::EnumLeaf);
    }
    if guards::is_if(schema) {
        stages.push(Stage::IfThenElse { schema });
    }
    if guards::is_not(schema) {
        stages.push(Stage::Not);
    }
    if guards::is_all_of(schema) {
        stages.push(Stage::Arms {
            kind: ArmKind::AllOf,
            arms: guards::get(schema, "allOf")
                .and_then(Value::as_array)
                .unwrap(),
        });
    }
    if guards::is_any_of(schema) {
        stages.push(Stage::Arms {
            kind: ArmKind::AnyOf,
            arms: guards::get(schema, "anyOf")
                .and_then(Value::as_array)
                .unwrap(),
        });
    }
    if guards::is_one_of(schema) {
        stages.push(Stage::Arms {
            kind: ArmKind::OneOf,
            arms: guards::get(schema, "oneOf")
                .and_then(Value::as_array)
                .unwrap(),
        });
    }
    if modern && guards::is_unevaluated_items(schema) && value.is_array() {
        stages.push(Stage::UnevaluatedItems {
            schema: guards::get(schema, "unevaluatedItems").unwrap(),
        });
    }
    if modern
        && guards::is_unevaluated_properties(schema)
        && let Some(map) = value.as_object()
    {
        stages.push(Stage::UnevaluatedProperties {
            schema: guards::get(schema, "unevaluatedProperties").unwrap(),
            keys: owned_keys(map),
        });
    }
    stages
}

fn dep_entries(deps: &Value) -> Vec<(&str, &Value)> {
    let Some(map) = deps.as_object() else {
        return Vec::new();
    };
    js_keys(map)
        .into_iter()
        .map(|key| (key, &map[key]))
        .collect()
}

fn prop_entries(props: &Value) -> Vec<(&str, &Value)> {
    let Some(map) = props.as_object() else {
        return Vec::new();
    };
    js_keys(map)
        .into_iter()
        .map(|key| (key, &map[key]))
        .collect()
}

fn pattern_list<'a>(ev: &Evaluator<'a>, node: &Value) -> &'a [(String, regress::Regex)] {
    ev.regexes
        .get(&(node as *const Value))
        .map_or(&[], RegexSlot::property_patterns)
}

// ------------------------------------------------------------------
// NodeFrame
// ------------------------------------------------------------------

fn node_child<'a>(
    plan: PlanId,
    schema: &'a Value,
    value: ValueRef<'a>,
    discard_facts: bool,
) -> Frame<'a> {
    Frame::Node(NodeFrame {
        plan,
        schema,
        value,
        stages: Vec::new(),
        stage_idx: 0,
        visit_key: None,
        ctx_pushed: false,
        scope_pushed: false,
        discard_facts,
    })
}

fn eval_leaf(
    compiled: &Compiled,
    formats: &FormatChecks,
    stage: &Stage<'_>,
    schema: &Value,
    value: &Value,
) -> bool {
    match stage {
        Stage::TypeLeaf => match guards::get(schema, "type") {
            Some(Value::String(name)) => type_matches(name, value),
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| type_matches(name, value)),
            _ => true,
        },
        Stage::RequiredLeaf => guards::required_list(schema)
            .map(|required| {
                required
                    .iter()
                    .filter_map(Value::as_str)
                    .all(|key| value.as_object().is_some_and(|map| map.contains_key(key)))
            })
            .unwrap_or(true),
        Stage::DependentRequiredLeaf => {
            let Some(map) = value.as_object() else {
                return true;
            };
            let Some(deps) = guards::get(schema, "dependentRequired").and_then(Value::as_object)
            else {
                return true;
            };
            if map.is_empty() {
                return true;
            }
            js_keys(deps).into_iter().all(|key| {
                !map.contains_key(key)
                    || deps[key]
                        .as_array()
                        .map(|needed| {
                            needed
                                .iter()
                                .filter_map(Value::as_str)
                                .all(|needed| map.contains_key(needed))
                        })
                        .unwrap_or(true)
            })
        }
        Stage::MinPropertiesLeaf => {
            let count = value.as_object().map(|map| js_keys(map).len()).unwrap_or(0);
            (count as f64) >= guards::get_f64(schema, "minProperties").unwrap_or(f64::NEG_INFINITY)
        }
        Stage::MaxPropertiesLeaf => {
            let count = value.as_object().map(|map| js_keys(map).len()).unwrap_or(0);
            (count as f64) <= guards::get_f64(schema, "maxProperties").unwrap_or(f64::INFINITY)
        }
        Stage::MinItemsLeaf => {
            let count = value.as_array().map_or(0, Vec::len);
            (count as f64) >= guards::get_f64(schema, "minItems").unwrap_or(f64::NEG_INFINITY)
        }
        Stage::MaxItemsLeaf => {
            let count = value.as_array().map_or(0, Vec::len);
            (count as f64) <= guards::get_f64(schema, "maxItems").unwrap_or(f64::INFINITY)
        }
        Stage::UniqueItemsLeaf => match guards::get(schema, "uniqueItems") {
            Some(Value::Bool(false)) => true,
            _ => value
                .as_array()
                .is_none_or(|items| hashing::unique_items(items)),
        },
        Stage::MaxLengthLeaf => {
            let Some(text) = value.as_str() else {
                return true;
            };
            let limit = guards::get_f64(schema, "maxLength").unwrap_or(f64::INFINITY);
            (text.chars().count() as f64) <= limit
        }
        Stage::MinLengthLeaf => {
            let Some(text) = value.as_str() else {
                return true;
            };
            let limit = guards::get_f64(schema, "minLength").unwrap_or(f64::NEG_INFINITY);
            (text.chars().count() as f64) >= limit
        }
        Stage::FormatLeaf => guards::get_str(schema, "format")
            .and_then(|name| formats.get(name))
            .zip(value.as_str())
            .is_none_or(|(check, text)| check(text)),
        Stage::PatternLeaf => {
            let Some(text) = value.as_str() else {
                return true;
            };
            compiled
                .regexes
                .get(&(schema as *const Value))
                .and_then(RegexSlot::pattern)
                .map(|regex| regex.find(text).is_some())
                .unwrap_or(true)
        }
        Stage::ExclusiveMaximumLeaf => value
            .as_number()
            .zip(guards::get(schema, "exclusiveMaximum").and_then(Value::as_number))
            .and_then(|(number, limit)| number_cmp(number, limit))
            .is_some_and(std::cmp::Ordering::is_lt),
        Stage::ExclusiveMinimumLeaf => value
            .as_number()
            .zip(guards::get(schema, "exclusiveMinimum").and_then(Value::as_number))
            .and_then(|(number, limit)| number_cmp(number, limit))
            .is_some_and(std::cmp::Ordering::is_gt),
        Stage::MaximumLeaf => value
            .as_number()
            .zip(guards::get(schema, "maximum").and_then(Value::as_number))
            .and_then(|(number, limit)| number_cmp(number, limit))
            .is_some_and(std::cmp::Ordering::is_le),
        Stage::MinimumLeaf => value
            .as_number()
            .zip(guards::get(schema, "minimum").and_then(Value::as_number))
            .and_then(|(number, limit)| number_cmp(number, limit))
            .is_some_and(std::cmp::Ordering::is_ge),
        Stage::MultipleOfLeaf => value
            .as_number()
            .zip(guards::get(schema, "multipleOf").and_then(Value::as_number))
            .is_some_and(|(number, divisor)| number_is_multiple_of(number, divisor)),
        Stage::ConstLeaf => {
            let Some(expected) = guards::get(schema, "const") else {
                return true;
            };
            js_deep_equal(value, expected)
        }
        Stage::EnumLeaf => {
            let Some(options) = guards::get(schema, "enum").and_then(Value::as_array) else {
                return true;
            };
            options.iter().any(|option| js_deep_equal(value, option))
        }
        _ => true,
    }
}

/// Redacted `(keyword, reason)` for a failing leaf stage. Reasons carry
/// schema-derived bounds only — never instance content.
impl<'a> NodeFrame<'a> {
    /// The node's instance value when it is a borrowed reference. Container
    /// stages (arrays/objects) only exist for borrowed values; synthesized
    /// values are the propertyNames key strings.
    fn borrowed_value(&self) -> Result<&'a Value, SchemaError> {
        match &self.value {
            Cow::Borrowed(value) => Ok(value),
            Cow::Owned(_) => Err(SchemaError::Internal(
                "container stage reached with a synthesized value",
            )),
        }
    }

    fn enter(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        if !ev.compiled.draft.ref_only(self.schema)
            && let Some(slot) = ev.regexes.get(&(self.schema as *const Value))
        {
            slot.admit(self.schema)?;
        }
        if let Value::Bool(result) = self.schema {
            return Ok(Step::Done(*result));
        }
        let key = ev.visit_key(self.plan, &self.value);
        ev.enter_visit(&key)?;
        self.visit_key = Some(key);
        self.scope_pushed = ev.push_scope(ev.plans[self.plan].scope.as_deref());
        if ev.reducer
            && !ev.work.is_empty()
            && (self.discard_facts
                || guards::is_unevaluated_properties(self.schema)
                || guards::is_unevaluated_items(self.schema))
        {
            ev.ctx.push(CtxFrame::default());
            self.ctx_pushed = true;
        }
        self.stages = build_stages(ev, self.schema, as_value(&self.value));
        if ev.skip_root_unevaluated && ev.work.is_empty() {
            self.stages.retain(|stage| {
                !matches!(
                    stage,
                    Stage::UnevaluatedItems { .. } | Stage::UnevaluatedProperties { .. }
                )
            });
        }
        self.advance(ev)
    }

    fn finish(&mut self, ev: &mut Evaluator<'a>, valid: bool) -> Step<'a> {
        if self.scope_pushed {
            ev.scope.pop();
        }
        if self.ctx_pushed {
            let facts = ev.ctx.pop().expect("node owns an annotation frame");
            if valid
                && !self.discard_facts
                && let Some(parent) = ev.ctx.last_mut()
            {
                parent.keys.extend(facts.keys);
                parent.indices.extend(facts.indices);
            }
        }
        if let Some(key) = self.visit_key.take() {
            ev.exit_visit(&key);
        }
        Step::Done(valid)
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.stage_idx < self.stages.len() {
            let stage = self.stages[self.stage_idx].clone();
            match &stage {
                Stage::AdditionalProperties { node, schema } => {
                    if ev.reducer || !additional_properties_ignored(schema) {
                        let value = self.borrowed_value()?;
                        let Some(map) = value.as_object() else {
                            return Err(SchemaError::Internal(
                                "additionalProperties stage without object",
                            ));
                        };
                        if *schema == &Value::Bool(false) {
                            if map.keys().any(|key| !covered_key(ev, node, key)) {
                                return Ok(self.finish(ev, false));
                            }
                        } else {
                            return Ok(Step::Child(Frame::AdditionalProps(AdditionalPropsFrame {
                                plan: self.plan,
                                node,
                                schema,
                                value_map: map,
                                keys: js_keys(map).into_iter().map(str::to_string).collect(),
                                idx: 0,
                            })));
                        }
                    }
                }
                Stage::Dependencies {
                    keyword,
                    entries,
                    empty_shortcut,
                } => {
                    let value = self.borrowed_value()?;
                    let is_empty = value.as_object().is_some_and(serde_json::Map::is_empty);
                    if *empty_shortcut && is_empty {
                        // shortcut: empty object passes
                    } else {
                        return Ok(Step::Child(Frame::Deps(DepsFrame {
                            plan: self.plan,
                            keyword,
                            entries: entries.clone(),
                            value: self.value.clone(),
                            idx: 0,
                        })));
                    }
                }
                Stage::PatternProperties { node, patterns } => {
                    let node_value = self.borrowed_value()?;
                    let Some(value_map) = node_value.as_object() else {
                        return Err(SchemaError::Internal(
                            "patternProperties stage without object",
                        ));
                    };
                    let Some(pattern_map) =
                        guards::get(node, "patternProperties").and_then(Value::as_object)
                    else {
                        return Err(SchemaError::Internal("patternProperties map missing"));
                    };
                    return Ok(Step::Child(Frame::PatternProperties(
                        PatternPropertiesFrame {
                            plan: self.plan,
                            patterns,
                            pattern_map,
                            value_map,
                            pattern_idx: 0,
                            key_idx: 0,
                            keys: js_keys(value_map).into_iter().map(str::to_string).collect(),
                        },
                    )));
                }
                Stage::Properties { entries } => {
                    let value = self.borrowed_value()?;
                    let Some(map) = value.as_object() else {
                        return Err(SchemaError::Internal("properties stage without object"));
                    };
                    return Ok(Step::Child(Frame::Properties(PropertiesFrame {
                        plan: self.plan,
                        entries: entries.clone(),
                        map,
                        idx: 0,
                    })));
                }
                Stage::PropertyNames { schema, keys } => {
                    return Ok(Step::Child(Frame::PropertyNames(PropertyNamesFrame {
                        plan: self.plan,
                        schema,
                        keys: keys.clone(),
                        idx: 0,
                    })));
                }
                Stage::AdditionalItems { schema, items_len } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal("additionalItems stage without array"));
                    };
                    return Ok(Step::Child(Frame::AdditionalItems(AdditionalItemsFrame {
                        plan: self.plan,
                        schema,
                        array,
                        items_len: *items_len,
                        idx: 0,
                    })));
                }
                Stage::Contains {
                    schema,
                    min_contains_zero,
                } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal("contains stage without array"));
                    };
                    if *min_contains_zero {
                        // inert: minContains === 0 disables contains
                    } else {
                        return Ok(Step::Child(Frame::Contains(ContainsFrame {
                            plan: self.plan,
                            schema,
                            array,
                            idx: 0,
                            matched: false,
                            record_indices: ev.reducer,
                        })));
                    }
                }
                Stage::Items { node } => {
                    let node_value = self.borrowed_value()?;
                    let Some(array) = node_value.as_array() else {
                        return Err(SchemaError::Internal("items stage without array"));
                    };
                    if guards::is_items_sized(node) {
                        let items = guards::get(node, "items")
                            .and_then(Value::as_array)
                            .unwrap();
                        return Ok(Step::Child(Frame::ItemsSized(ItemsSizedFrame {
                            plan: self.plan,
                            items,
                            array,
                            idx: 0,
                        })));
                    }
                    let offset =
                        if ev.compiled.draft != Draft::Draft7 && guards::is_prefix_items(node) {
                            guards::get(node, "prefixItems")
                                .and_then(Value::as_array)
                                .map_or(0, Vec::len)
                        } else {
                            0
                        };
                    let schema = guards::get(node, "items").unwrap();
                    return Ok(Step::Child(Frame::ItemsUnsized(ItemsUnsizedFrame {
                        plan: self.plan,
                        schema,
                        array,
                        idx: offset,
                    })));
                }
                Stage::MinContains { schema, limit } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal("minContains stage without array"));
                    };
                    return Ok(Step::Child(Frame::MinContains(MinContainsFrame {
                        plan: self.plan,
                        schema,
                        array,
                        idx: 0,
                        limit: *limit,
                        count: 0,
                        record_indices: ev.reducer,
                    })));
                }
                Stage::MaxContains { schema, limit } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal("maxContains stage without array"));
                    };
                    return Ok(Step::Child(Frame::MaxContains(MaxContainsFrame {
                        plan: self.plan,
                        schema,
                        array,
                        idx: 0,
                        limit: *limit,
                        count: 0,
                    })));
                }
                Stage::PrefixItems { items } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal("prefixItems stage without array"));
                    };
                    if !array.is_empty() {
                        return Ok(Step::Child(Frame::PrefixItems(PrefixItemsFrame {
                            plan: self.plan,
                            items,
                            array,
                            idx: 0,
                        })));
                    }
                }
                Stage::IfThenElse { schema } => {
                    return Ok(Step::Child(Frame::IfThenElse(IfThenElseFrame {
                        plan: self.plan,
                        schema,
                        value: self.value.clone(),
                        phase: IfPhase::Condition,
                        saved_ctx: None,
                    })));
                }
                Stage::ResolveRef | Stage::ResolveDynamicRef => {
                    let index = usize::from(matches!(stage, Stage::ResolveDynamicRef));
                    let (plan, scope) = match &ev.plans[self.plan].refs[index] {
                        RefBinding::Unresolved => {
                            return Ok(self.finish(ev, false));
                        }
                        RefBinding::Target {
                            plan,
                            scope,
                            anchor,
                        } => (
                            anchor
                                .as_deref()
                                .and_then(|name| ev.dynamic_target(name))
                                .unwrap_or(*plan),
                            scope.as_deref(),
                        ),
                    };
                    let target = ev.schema_for_plan(plan)?;
                    if ev.reducer || (scope.is_some() && !ev.dynamic_anchors.is_empty()) {
                        return Ok(Step::Child(Frame::Ref(RefFrame {
                            plan,
                            target,
                            value: self.value.clone(),
                            scope,
                            scope_pushed: false,
                            saved_ctx: None,
                        })));
                    }
                    return Ok(Step::Child(node_child(
                        plan,
                        target,
                        self.value.clone(),
                        false,
                    )));
                }
                Stage::Not => {
                    let inner = guards::get(self.schema, "not").unwrap();
                    return Ok(Step::Child(Frame::Arms(ArmsFrame {
                        plan: self.plan,
                        kind: ArmKind::AllOf,
                        arms: std::slice::from_ref(inner),
                        value: self.value.clone(),
                        arm_idx: 0,
                        passed: 0,
                        passed_facts: Vec::new(),
                        saved_ctx: None,
                        keyword: "not",
                        not_mode: true,
                    })));
                }
                Stage::Arms { kind, arms } => {
                    return Ok(Step::Child(Frame::Arms(ArmsFrame {
                        plan: self.plan,
                        kind: *kind,
                        arms,
                        value: self.value.clone(),
                        arm_idx: 0,
                        passed: 0,
                        passed_facts: Vec::new(),
                        saved_ctx: None,
                        keyword: match kind {
                            ArmKind::AllOf => "allOf",
                            ArmKind::AnyOf => "anyOf",
                            ArmKind::OneOf => "oneOf",
                        },
                        not_mode: false,
                    })));
                }
                Stage::UnevaluatedItems { schema } => {
                    let value = self.borrowed_value()?;
                    let Some(array) = value.as_array() else {
                        return Err(SchemaError::Internal(
                            "unevaluatedItems stage without array",
                        ));
                    };
                    return Ok(Step::Child(Frame::UnevaluatedItems(
                        UnevaluatedItemsFrame {
                            plan: self.plan,
                            schema,
                            array,
                            idx: 0,
                        },
                    )));
                }
                Stage::UnevaluatedProperties { schema, keys } => {
                    let value = self.borrowed_value()?;
                    let Some(map) = value.as_object() else {
                        return Err(SchemaError::Internal(
                            "unevaluatedProperties stage without object",
                        ));
                    };
                    return Ok(Step::Child(Frame::UnevaluatedProps(
                        UnevaluatedPropsFrame {
                            plan: self.plan,
                            schema,
                            value_map: map,
                            keys: keys.clone(),
                            idx: 0,
                        },
                    )));
                }
                leaf => {
                    let value = as_value(&self.value);
                    if !eval_leaf(ev.compiled, ev.formats, leaf, self.schema, value) {
                        return Ok(self.finish(ev, false));
                    }
                }
            }
            self.stage_idx += 1;
        }
        Ok(self.finish(ev, true))
    }
}

fn additional_properties_ignored(schema: &Value) -> bool {
    *schema == Value::Bool(true) || schema.as_object().is_some_and(|map| map.is_empty())
}

// ------------------------------------------------------------------
// Frame dispatch
// ------------------------------------------------------------------

impl<'a> Frame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match self {
            Frame::Node(frame) => match input {
                Input::Start => frame.enter(ev),
                Input::Child(result) => {
                    if !result {
                        return Ok(frame.finish(ev, false));
                    }
                    frame.stage_idx += 1;
                    frame.advance(ev)
                }
            },
            Frame::Arms(frame) => frame.step(ev, input),
            Frame::Ref(frame) => frame.step(ev, input),
            Frame::Contains(frame) => frame.step(ev, input),
            Frame::MinContains(frame) => frame.step(ev, input),
            Frame::MaxContains(frame) => frame.step(ev, input),
            Frame::ItemsSized(frame) => frame.step(ev, input),
            Frame::ItemsUnsized(frame) => frame.step(ev, input),
            Frame::AdditionalItems(frame) => frame.step(ev, input),
            Frame::PrefixItems(frame) => frame.step(ev, input),
            Frame::Properties(frame) => frame.step(ev, input),
            Frame::PatternProperties(frame) => frame.step(ev, input),
            Frame::AdditionalProps(frame) => frame.step(ev, input),
            Frame::PropertyNames(frame) => frame.step(ev, input),
            Frame::Deps(frame) => frame.step(ev, input),
            Frame::IfThenElse(frame) => frame.step(ev, input),
            Frame::UnevaluatedItems(frame) => frame.step(ev, input),
            Frame::UnevaluatedProps(frame) => frame.step(ev, input),
        }
    }
}

impl<'a> ArmsFrame<'a> {
    fn begin_next_arm(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        if self.arm_idx < self.arms.len() {
            let arm = &self.arms[self.arm_idx];
            if ev.reducer && self.saved_ctx.is_none() {
                self.saved_ctx = Some(std::mem::take(&mut ev.ctx));
            }
            if ev.reducer {
                ev.ctx = vec![CtxFrame::default()];
            }
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, self.keyword, arm)?,
                arm,
                self.value.clone(),
                false,
            )));
        }
        self.finish(ev)
    }

    fn finish(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        if self.not_mode {
            // Reducer: arm passing -> false without merge; arm failing ->
            // true with an empty merge (upstream `check && Merge(results)`).
            if let Some(saved) = self.saved_ctx.take() {
                ev.ctx = saved;
            }
            return Ok(Step::Done(self.passed == 0));
        }
        let check = match self.kind {
            ArmKind::AllOf => self.passed == self.arms.len(),
            ArmKind::AnyOf => self.passed > 0,
            ArmKind::OneOf => self.passed == 1,
        };
        if ev.reducer {
            let Some(mut saved) = self.saved_ctx.take() else {
                return Ok(Step::Done(check));
            };
            if check && let Some(top) = saved.last_mut() {
                for facts in &self.passed_facts {
                    top.indices.extend(facts.indices.iter().copied());
                    top.keys.extend(facts.keys.iter().cloned());
                }
            }
            ev.ctx = saved;
        }
        Ok(Step::Done(check))
    }

    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.begin_next_arm(ev),
            Input::Child(result) => {
                if ev.reducer {
                    let arm_ctx = std::mem::take(&mut ev.ctx);
                    if result {
                        self.passed += 1;
                        if let Some(top) = arm_ctx.last() {
                            self.passed_facts.push(top.clone());
                        }
                    }
                } else if result {
                    self.passed += 1;
                }
                self.arm_idx += 1;
                // fast-mode short-circuits
                if !ev.reducer {
                    if self.not_mode {
                        return Ok(Step::Done(!result));
                    }
                    match self.kind {
                        ArmKind::AllOf if !result => return Ok(Step::Done(false)),
                        ArmKind::AnyOf if result => return Ok(Step::Done(true)),
                        _ => {}
                    }
                }
                self.begin_next_arm(ev)
            }
        }
    }
}

impl<'a> RefFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                self.scope_pushed = ev.push_scope(self.scope);
                if ev.reducer {
                    self.saved_ctx =
                        Some(std::mem::replace(&mut ev.ctx, vec![CtxFrame::default()]));
                }
                Ok(Step::Child(node_child(
                    self.plan,
                    self.target,
                    self.value.clone(),
                    false,
                )))
            }
            Input::Child(result) => {
                if self.scope_pushed {
                    ev.scope.pop();
                }
                if let Some(saved) = self.saved_ctx.take() {
                    let ref_ctx = std::mem::replace(&mut ev.ctx, saved);
                    if result && let (Some(top), Some(facts)) = (ev.ctx.last_mut(), ref_ctx.last())
                    {
                        top.indices.extend(facts.indices.iter().copied());
                        top.keys.extend(facts.keys.iter().cloned());
                    }
                }
                Ok(Step::Done(result))
            }
        }
    }
}

impl<'a> ContainsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.array.is_empty() {
                    return Ok(Step::Done(false));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "contains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if result {
                    self.matched = true;
                    if self.record_indices {
                        ev.add_index(self.idx as u64);
                    }
                    if !ev.reducer {
                        // fast mode: Some short-circuits on first success
                        return Ok(Step::Done(true));
                    }
                }
                self.idx += 1;
                if self.idx >= self.array.len() {
                    return Ok(Step::Done(self.matched));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "contains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> MinContainsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.array.is_empty() {
                    let ok = (self.count as f64) >= self.limit;
                    return Ok(Step::Done(ok));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "minContains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if result {
                    self.count += 1;
                    if self.record_indices {
                        ev.add_index(self.idx as u64);
                    }
                }
                self.idx += 1;
                if self.idx >= self.array.len() {
                    let ok = (self.count as f64) >= self.limit;
                    return Ok(Step::Done(ok));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "minContains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> MaxContainsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.array.is_empty() {
                    return Ok(Step::Done((self.count as f64) <= self.limit));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "maxContains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if result {
                    self.count += 1;
                }
                self.idx += 1;
                if self.idx >= self.array.len() {
                    let ok = (self.count as f64) <= self.limit;
                    return Ok(Step::Done(ok));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "maxContains", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> ItemsSizedFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.idx >= self.items.len() || self.array.len() <= self.idx {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "items", &self.items[self.idx])?,
                    &self.items[self.idx],
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                ev.add_index(self.idx as u64);
                self.idx += 1;
                if self.idx >= self.items.len() || self.array.len() <= self.idx {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "items", &self.items[self.idx])?,
                    &self.items[self.idx],
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> ItemsUnsizedFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.idx >= self.array.len() {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "items", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                ev.add_index(self.idx as u64);
                self.idx += 1;
                if self.idx >= self.array.len() {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "items", self.schema)?,
                    self.schema,
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> AdditionalItemsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                ev.add_index(self.idx as u64);
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        // Items covered by the tuple form were validated by the items stage.
        self.idx = self.idx.max(self.items_len);
        if self.idx >= self.array.len() {
            return Ok(Step::Done(true));
        }
        Ok(Step::Child(node_child(
            ev.child_plan(self.plan, "additionalItems", self.schema)?,
            self.schema,
            Cow::Borrowed(&self.array[self.idx]),
            true,
        )))
    }
}

impl<'a> PrefixItemsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => {
                if self.idx >= self.items.len() || self.array.len() <= self.idx {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "prefixItems", &self.items[self.idx])?,
                    &self.items[self.idx],
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                ev.add_index(self.idx as u64);
                self.idx += 1;
                if self.array.len() <= self.idx || self.idx >= self.items.len() {
                    return Ok(Step::Done(true));
                }
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "prefixItems", &self.items[self.idx])?,
                    &self.items[self.idx],
                    Cow::Borrowed(&self.array[self.idx]),
                    true,
                )))
            }
        }
    }
}

impl<'a> PropertiesFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                let (key, _) = self.entries[self.idx];
                ev.add_key(key);
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.idx < self.entries.len() {
            let (key, child) = self.entries[self.idx];
            if !self.map.contains_key(key) {
                self.idx += 1;
                continue;
            }
            let value = &self.map[key];
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, "properties", child)?,
                child,
                Cow::Borrowed(value),
                true,
            )));
        }
        Ok(Step::Done(true))
    }
}

impl<'a> PatternPropertiesFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                let key = self.keys[self.key_idx].as_str();
                ev.add_key(key);
                self.key_idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.pattern_idx < self.patterns.len() {
            let (pattern, regex) = &self.patterns[self.pattern_idx];
            while self.key_idx < self.keys.len() {
                let key = self.keys[self.key_idx].as_str();
                if regex.find(key).is_none() {
                    self.key_idx += 1;
                    continue;
                }
                let child = self
                    .pattern_map
                    .get(pattern.as_str())
                    .expect("pattern key present in patternProperties");
                let value = &self.value_map[key];
                return Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "patternProperties", child)?,
                    child,
                    Cow::Borrowed(value),
                    true,
                )));
            }
            self.pattern_idx += 1;
            self.key_idx = 0;
        }
        Ok(Step::Done(true))
    }
}

impl<'a> AdditionalPropsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                let key = self.keys[self.idx].as_str();
                ev.add_key(key);
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.idx < self.keys.len() {
            let key = self.keys[self.idx].as_str();
            if covered_key(ev, self.node, key) {
                self.idx += 1;
                continue;
            }
            let value = &self.value_map[key];
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, "additionalProperties", self.schema)?,
                self.schema,
                Cow::Borrowed(value),
                true,
            )));
        }
        Ok(Step::Done(true))
    }
}

impl<'a> PropertyNamesFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        if self.idx < self.keys.len() {
            let key = self.keys[self.idx].clone();
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, "propertyNames", self.schema)?,
                self.schema,
                Cow::Owned(Value::String(key)),
                true,
            )));
        }
        Ok(Step::Done(true))
    }
}

impl<'a> DepsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        let Some(map) = as_value(&self.value).as_object() else {
            return Ok(Step::Done(true));
        };
        while self.idx < self.entries.len() {
            let (key, dep) = self.entries[self.idx];
            if !map.contains_key(key) {
                self.idx += 1;
                continue;
            }
            if let Some(needed) = dep.as_array() {
                // dependencies array form: every listed key must be present
                let ok = needed
                    .iter()
                    .filter_map(Value::as_str)
                    .all(|needed| map.contains_key(needed));
                if !ok {
                    return Ok(Step::Done(false));
                }
                self.idx += 1;
                continue;
            }
            // Legacy dependencies assert the schema without exporting facts.
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, self.keyword, dep)?,
                dep,
                self.value.clone(),
                self.keyword == "dependencies",
            )));
        }
        Ok(Step::Done(true))
    }
}

impl<'a> IfThenElseFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match (&self.phase, input) {
            (IfPhase::Condition, Input::Start) => {
                if ev.reducer {
                    self.saved_ctx =
                        Some(std::mem::replace(&mut ev.ctx, vec![CtxFrame::default()]));
                }
                let condition = guards::get(self.schema, "if").unwrap();
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, "if", condition)?,
                    condition,
                    self.value.clone(),
                    false,
                )))
            }
            (IfPhase::Condition, Input::Child(result)) => {
                if let Some(saved) = self.saved_ctx.take() {
                    let condition = std::mem::replace(&mut ev.ctx, saved);
                    if result
                        && let (Some(top), Some(facts)) = (ev.ctx.last_mut(), condition.last())
                    {
                        top.keys.extend(facts.keys.iter().cloned());
                        top.indices.extend(facts.indices.iter().copied());
                    }
                }
                let keyword = if result { "then" } else { "else" };
                let has_branch = if result {
                    guards::is_then(self.schema)
                } else {
                    guards::is_else(self.schema)
                };
                if !has_branch {
                    return Ok(Step::Done(true));
                }
                let branch = guards::get(self.schema, keyword).unwrap();
                self.phase = IfPhase::Branch;
                Ok(Step::Child(node_child(
                    ev.child_plan(self.plan, keyword, branch)?,
                    branch,
                    self.value.clone(),
                    false,
                )))
            }
            (IfPhase::Branch, Input::Child(result)) => Ok(Step::Done(result)),
            (IfPhase::Branch, Input::Start) => {
                unreachable!("branch phase always begins with a child result")
            }
        }
    }
}

impl<'a> UnevaluatedItemsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                ev.add_index(self.idx as u64);
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.idx < self.array.len() {
            if ev
                .top_indices()
                .is_some_and(|indices| indices.contains(&(self.idx as u64)))
            {
                ev.add_index(self.idx as u64);
                self.idx += 1;
                continue;
            }
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, "unevaluatedItems", self.schema)?,
                self.schema,
                Cow::Borrowed(&self.array[self.idx]),
                true,
            )));
        }
        Ok(Step::Done(true))
    }
}

impl<'a> UnevaluatedPropsFrame<'a> {
    fn step(&mut self, ev: &mut Evaluator<'a>, input: Input) -> Result<Step<'a>, SchemaError> {
        match input {
            Input::Start => self.advance(ev),
            Input::Child(result) => {
                if !result {
                    return Ok(Step::Done(false));
                }
                let key = self.keys[self.idx].as_str();
                ev.add_key(key);
                self.idx += 1;
                self.advance(ev)
            }
        }
    }

    fn advance(&mut self, ev: &mut Evaluator<'a>) -> Result<Step<'a>, SchemaError> {
        while self.idx < self.keys.len() {
            let key = self.keys[self.idx].as_str();
            if ev.top_keys().is_some_and(|keys| keys.contains(key)) {
                ev.add_key(key);
                self.idx += 1;
                continue;
            }
            let value = &self.value_map[key];
            return Ok(Step::Child(node_child(
                ev.child_plan(self.plan, "unevaluatedProperties", self.schema)?,
                self.schema,
                Cow::Borrowed(value),
                true,
            )));
        }
        Ok(Step::Done(true))
    }
}

#[cfg(test)]
mod numeric_tests {
    use serde_json::json;

    #[test]
    fn mixed_integer_float_bounds_do_not_round_native_integers() {
        for (schema, value, expected) in [
            (
                json!({"minimum": 9007199254740993u64}),
                json!(9007199254740992.0),
                false,
            ),
            (
                json!({"exclusiveMinimum": 9007199254740992.0}),
                json!(9007199254740993u64),
                true,
            ),
            (
                json!({"exclusiveMaximum": 9007199254740993u64}),
                json!(9007199254740992.0),
                true,
            ),
            (
                json!({"maximum": u64::MAX}),
                json!(18446744073709551616.0),
                false,
            ),
            (
                json!({"exclusiveMaximum": 18446744073709551616.0}),
                json!(u64::MAX),
                true,
            ),
            (
                json!({"maximum": i64::MAX}),
                json!(9223372036854775808.0),
                false,
            ),
            (
                json!({"minimum": i64::MIN + 1}),
                json!(-9223372036854775808.0),
                false,
            ),
            (
                json!({"maximum": -9007199254740993i64}),
                json!(-9007199254740992.0),
                false,
            ),
            (json!({"minimum": 0.5}), json!(0), false),
            (json!({"maximum": -0.5}), json!(0), false),
            (json!({"maximum": 1e40}), json!(u64::MAX), true),
            (json!({"minimum": -1e40}), json!(i64::MIN), true),
        ] {
            let compiled = super::super::compile(schema.clone()).unwrap();
            assert_eq!(
                compiled.check(&value).unwrap(),
                expected,
                "{schema} / {value}"
            );
        }
    }

    #[test]
    fn multiple_of_retains_native_integer_remainders() {
        for (divisor, value, expected) in [
            (json!(2), json!(9007199254740993u64), false),
            (json!(3), json!(9007199254740993u64), true),
            (
                json!(9007199254740993u64),
                json!(9007199254740992u64),
                false,
            ),
            (json!(2.0), json!(9007199254740993u64), false),
            (json!(9007199254740993u64), json!(9007199254740992.0), false),
            (json!(-3), json!(-9007199254740993i64), true),
            (json!(0), json!(0), false),
            (json!(0.1), json!(0.3), true),
            (json!(0.5), json!(9007199254740993u64), true),
        ] {
            let schema = json!({"multipleOf": divisor});
            let compiled = super::super::compile(schema.clone()).unwrap();
            assert_eq!(
                compiled.check(&value).unwrap(),
                expected,
                "{schema} / {value}"
            );
        }
    }
}
