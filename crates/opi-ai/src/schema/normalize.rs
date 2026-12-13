//! Tool-argument normalization and validation.
//!
//! A transport parse marker rejects before conversion. The input is copied.
//! Optional nulls are omitted when their property schema rejects null.
//! Referenced properties defer conversion to their admitted targets. Union
//! arms try the original value before candidate conversions. The complete
//! normalized value is validated against the original schema before it is
//! returned. Diagnostics carry a pointer, keyword and schema-derived reason.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::ir::{Compiled, PlanId, Plans, RefBinding};
use super::js::{JsonRendering, render_json, type_matches};
use super::refs::Resolver;
use super::{CompiledSchema, SchemaError, ValidationError};

/// Outcome of validating one tool call's arguments.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolArgumentOutcome {
    /// Coerced and validated: `normalized` passes the original schema. The
    /// caller keeps the untouched raw value it passed in.
    Valid { normalized: Value },
    /// Normalization ran; the normalized value failed the original-schema
    /// check. Failures are redacted. Never grants execution.
    Invalid { failures: Vec<ValidationError> },
    /// The transport-owned arguments parse error rejected the call before
    /// any coercion. The raw text stays with the transport.
    ArgumentsError,
}

/// Validate (and normalize) parsed tool-call arguments against one trusted,
/// admitted schema.
///
/// `arguments_error` is the final-parse marker from the message layer; when
/// it is set the call is rejected before coercion without touching the raw
/// text (AIR-048/V-35). The input `arguments` value is never mutated.
pub fn validate_tool_arguments(
    schema: &CompiledSchema,
    arguments: &Value,
    arguments_error: Option<&str>,
) -> Result<ToolArgumentOutcome, SchemaError> {
    if arguments_error.is_some() {
        return Ok(ToolArgumentOutcome::ArgumentsError);
    }
    let normalized = schema.coerce(arguments)?;
    let result = schema.errors_with_detail(&normalized, super::eval::LiteralDetail::Shape);
    if result.as_ref().is_ok_and(Vec::is_empty) {
        return Ok(ToolArgumentOutcome::Valid { normalized });
    }
    super::drop_value(normalized);
    result.map(|failures| ToolArgumentOutcome::Invalid { failures })
}

pub(super) fn coerce_value(schema: &CompiledSchema, value: &Value) -> Result<Value, SchemaError> {
    let mut subs = SubValidators {
        compiled: schema,
        fallback: None,
    };
    let mut args = super::clone_value(value);
    normalize_optional_nulls(&mut args, schema, &mut subs)?;
    let converted = coerce(args, schema, &mut subs, Pass::Convert)?;
    coerce(converted, schema, &mut subs, Pass::Primitive)
}

/// Name-lookup variant mirroring the upstream `validateToolCall`: resolves
/// the tool name against `(name, schema)` pairs and validates its arguments.
/// An unknown tool is a typed rejection, not a validation outcome.
pub fn validate_tool_call<'a>(
    tools: &[(&'a str, &'a CompiledSchema)],
    tool_name: &str,
    arguments: &Value,
    arguments_error: Option<&str>,
) -> Result<Result<ToolArgumentOutcome, String>, SchemaError> {
    let Some((_, schema)) = tools.iter().find(|(name, _)| *name == tool_name) else {
        return Ok(Err(format!("tool \"{tool_name}\" not found")));
    };
    Ok(Ok(validate_tool_arguments(
        schema,
        arguments,
        arguments_error,
    )?))
}

struct SubValidators<'a> {
    compiled: &'a CompiledSchema,
    fallback: Option<FallbackPlans<'a>>,
}

struct FallbackPlans<'a> {
    resolver: Resolver<'a>,
    locations: HashMap<*const Value, usize>,
    cache: HashMap<*const Value, Option<Plans>>,
}

impl<'a> SubValidators<'a> {
    fn check(&mut self, schema: &'a Value, value: &Value) -> Result<Option<bool>, SchemaError> {
        let compiled = &self.compiled.inner;
        if self.fallback.is_none() {
            // Coercion can probe declarations outside the initial validation
            // plan, for example an optional property beside Draft 7's $ref.
            // Keep their original URI scope and missing-reference policy.
            self.fallback = Some(FallbackPlans {
                resolver: compiled.resolver(),
                locations: compiled.locations()?,
                cache: HashMap::new(),
            });
        }
        let fallback = self.fallback.as_mut().expect("initialized");
        let key = schema as *const Value;
        let entry = fallback.cache.entry(key).or_insert_with(|| {
            let location = fallback.locations[&key];
            let entry = compiled
                .probe_entry(&fallback.resolver, schema, location)
                .ok()?;
            compiled
                .admit_entry(&mut fallback.resolver, &fallback.locations, entry)
                .ok()
        });
        // A failed probe supplies neither an explicit false for optional null
        // deletion nor an explicit true for union selection.
        let Some((plans, anchors)) = entry else {
            return Ok(None);
        };
        super::eval::Evaluator::with_plans(compiled, &self.compiled.formats, plans, anchors)
            .run_plan(0, value)
            .map(Some)
    }
}

// ------------------------------------------------------------------
// normalizeOptionalNulls
// ------------------------------------------------------------------

#[derive(Clone)]
enum ValueSlot {
    Key(String),
    Index(usize),
}

fn take_child(value: &mut Value, slot: &ValueSlot) -> Value {
    match slot {
        ValueSlot::Key(key) => std::mem::take(value.get_mut(key).expect("selected property")),
        ValueSlot::Index(index) => std::mem::take(value.get_mut(*index).expect("selected item")),
    }
}

fn put_child(value: &mut Value, slot: &ValueSlot, child: Value) {
    match slot {
        ValueSlot::Key(key) => *value.get_mut(key).expect("selected property") = child,
        ValueSlot::Index(index) => *value.get_mut(*index).expect("selected item") = child,
    }
}

type NullChild<'a> = (ValueSlot, &'a Value, bool);

enum NullWork<'a> {
    Visit(CoerceNode<'a>),
    Children {
        node: CoerceNode<'a>,
        parent: Value,
        children: Vec<NullChild<'a>>,
        next: usize,
    },
    Restore {
        node: CoerceNode<'a>,
        parent: Value,
        children: Vec<NullChild<'a>>,
        index: usize,
    },
}

fn optional_null_children<'a>(
    compiled: &Compiled,
    value: &Value,
    schema: &'a Value,
) -> Result<Vec<NullChild<'a>>, SchemaError> {
    if let Some(array) = value.as_array() {
        return Ok(array_children(array, schema)
            .into_iter()
            .map(|(slot, item)| (slot, item, false))
            .collect());
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    Ok(object_children(compiled, value, schema)?
        .into_iter()
        .map(|(slot, child)| {
            // Pattern and additional properties are walked for nested nulls,
            // but their own keys are not optional declarations.
            let optional = matches!(&slot, ValueSlot::Key(key)
                if !required.contains(key.as_str())
                    && properties.and_then(|map| map.get(key))
                        .is_some_and(|property| std::ptr::eq(property, child))
                    && !child["$ref"].is_string());
            (slot, child, optional)
        })
        .collect())
}

fn normalize_optional_nulls<'a>(
    value: &mut Value,
    compiled: &'a CompiledSchema,
    subs: &mut SubValidators<'a>,
) -> Result<(), SchemaError> {
    let mut current = std::mem::take(value);
    let mut work = vec![NullWork::Visit(CoerceNode::root(compiled))];
    while let Some(task) = work.pop() {
        match task {
            NullWork::Visit(node) => {
                let children = match optional_null_children(&compiled.inner, &current, node.schema)
                {
                    Ok(children) => children,
                    Err(error) => {
                        super::drop_value(current);
                        for step in work {
                            if let NullWork::Children { parent, .. }
                            | NullWork::Restore { parent, .. } = step
                            {
                                super::drop_value(parent);
                            }
                        }
                        return Err(error);
                    }
                };
                if !children.is_empty() {
                    work.push(NullWork::Children {
                        node,
                        parent: std::mem::take(&mut current),
                        children,
                        next: 0,
                    });
                }
            }
            NullWork::Children {
                node,
                mut parent,
                children,
                next,
            } => {
                let Some((slot, schema, optional)) = children.get(next) else {
                    current = parent;
                    continue;
                };
                let entry = match slot {
                    ValueSlot::Key(key) => parent.get(key),
                    ValueSlot::Index(index) => parent.get(*index),
                };
                let child = node.child(&compiled.inner, schema);
                if let Some(entry) = entry {
                    if *optional
                        && entry.is_null()
                        && child.probe(compiled, &Value::Null, subs)? == Some(false)
                    {
                        let ValueSlot::Key(key) = slot else {
                            unreachable!("only properties are optional")
                        };
                        parent
                            .as_object_mut()
                            .expect("selected object")
                            .shift_remove(key);
                    } else {
                        current = take_child(&mut parent, slot);
                        work.push(NullWork::Restore {
                            node,
                            parent,
                            children,
                            index: next,
                        });
                        work.push(NullWork::Visit(child));
                        continue;
                    }
                }
                work.push(NullWork::Children {
                    node,
                    parent,
                    children,
                    next: next + 1,
                });
            }
            NullWork::Restore {
                node,
                mut parent,
                children,
                index,
            } => {
                put_child(
                    &mut parent,
                    &children[index].0,
                    std::mem::take(&mut current),
                );
                work.push(NullWork::Children {
                    node,
                    parent,
                    children,
                    next: index + 1,
                });
            }
        }
    }
    *value = current;
    Ok(())
}

// ------------------------------------------------------------------
// coerceWithJsonSchema
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Convert,
    Primitive,
}

#[derive(Clone, Copy)]
struct CoerceNode<'a> {
    schema: &'a Value,
    plan: Option<PlanId>,
    // A singleton wrapper re-enters its item with the same input location.
    // An existing array or object child advances the location.
    depth: usize,
}

impl<'a> CoerceNode<'a> {
    fn root(compiled: &'a CompiledSchema) -> Self {
        Self {
            schema: compiled.root_value(),
            plan: Some(compiled.inner.root_plan),
            depth: 0,
        }
    }

    fn child(self, compiled: &Compiled, schema: &'a Value) -> Self {
        let plan = self.plan.and_then(|parent| {
            compiled.plan_nodes[parent]
                .children
                .iter()
                .find(|child| std::ptr::eq(child.schema, schema))
                .map(|child| child.plan)
        });
        Self {
            schema,
            plan,
            ..self
        }
    }

    fn check(
        self,
        compiled: &CompiledSchema,
        value: &Value,
        subs: &mut SubValidators<'a>,
    ) -> Result<bool, SchemaError> {
        Ok(self.probe(compiled, value, subs)? == Some(true))
    }

    fn probe(
        self,
        compiled: &CompiledSchema,
        value: &Value,
        subs: &mut SubValidators<'a>,
    ) -> Result<Option<bool>, SchemaError> {
        let result = match self.plan {
            Some(plan) => super::eval::Evaluator::new(&compiled.inner, &compiled.formats)
                .run_plan(plan, value)
                .map(Some),
            None => subs.check(self.schema, value),
        };
        match result {
            Err(SchemaError::NoProgress) => Ok(None),
            other => other,
        }
    }
}

type Reentry = (*const Value, usize);
type Child<'a> = (ValueSlot, &'a Value);

#[derive(Default)]
struct RefConversions(HashMap<*const Value, HashMap<String, Value>>);

impl Drop for RefConversions {
    fn drop(&mut self) {
        for converted in self
            .0
            .drain()
            .flat_map(|(_, entries)| entries.into_values())
        {
            super::drop_value(converted);
        }
    }
}

struct Children<'a> {
    node: CoerceNode<'a>,
    value: Value,
    children: Vec<Child<'a>>,
    next: usize,
}

struct Union<'a> {
    node: CoerceNode<'a>,
    arms: &'a [Value],
    original: Value,
    index: usize,
}

enum CoerceWork<'a> {
    Visit(CoerceNode<'a>),
    Reenter { node: CoerceNode<'a>, is_ref: bool },
    Leave(Reentry, Option<(String, usize)>),
    Wrap,
    Fold(CoerceNode<'a>, &'a [Value], usize),
    Union(CoerceNode<'a>, &'a [Value]),
    CheckArm(Union<'a>),
    Type(CoerceNode<'a>),
    Members(CoerceNode<'a>),
    Children(Children<'a>),
    Restore(Children<'a>),
}

fn tuple_items(schema: &Value) -> Option<&[Value]> {
    schema["items"]
        .as_array()
        .or_else(|| schema["prefixItems"].as_array())
        .map(Vec::as_slice)
}

fn item_schema(schema: &Value, index: usize) -> Option<&Value> {
    if let Some(items) = schema["items"].as_array() {
        return items.get(index);
    }
    schema["prefixItems"]
        .as_array()
        .and_then(|prefix| prefix.get(index))
        .or_else(|| schema.get("items"))
}

fn array_children<'a>(array: &[Value], schema: &'a Value) -> Vec<Child<'a>> {
    (0..array.len())
        .filter_map(|index| item_schema(schema, index).map(|item| (ValueSlot::Index(index), item)))
        .collect()
}

fn object_children<'a>(
    compiled: &Compiled,
    value: &Value,
    schema: &'a Value,
) -> Result<Vec<Child<'a>>, SchemaError> {
    let Some(object) = value.as_object() else {
        return Ok(Vec::new());
    };
    let properties = schema.get("properties").and_then(Value::as_object);
    let additional = schema
        .get("additionalProperties")
        .filter(|schema| schema.is_object());
    let patterns = if let Some(slot) = compiled.regexes.get(&(schema as *const Value)) {
        slot.admit_property_patterns(schema)?
    } else {
        &[]
    };
    let mut children = Vec::new();
    for key in super::js::js_keys(object) {
        let mut known = false;
        if let Some(property) = properties.and_then(|map| map.get(key)) {
            children.push((ValueSlot::Key(key.to_owned()), property));
            known = true;
        }
        for (name, pattern) in patterns {
            if pattern.find(key).is_some() {
                children.push((
                    ValueSlot::Key(key.to_owned()),
                    &schema["patternProperties"][name],
                ));
                known = true;
            }
        }
        if !known && let Some(additional) = additional {
            children.push((ValueSlot::Key(key.to_owned()), additional));
        }
    }
    Ok(children)
}

fn schedule_children<'a>(
    work: &mut Vec<CoerceWork<'a>>,
    node: CoerceNode<'a>,
    current: &mut Value,
    children: Vec<Child<'a>>,
) {
    if !children.is_empty() {
        work.push(CoerceWork::Children(Children {
            node,
            value: std::mem::take(current),
            children,
            next: 0,
        }));
    }
}

fn schedule_candidate<'a>(
    work: &mut Vec<CoerceWork<'a>>,
    state: Union<'a>,
    compiled: &Compiled,
    current: &mut Value,
    pass: Pass,
) {
    *current = super::clone_value(&state.original);
    let node = state.node;
    let arm = node.child(compiled, &state.arms[state.index]);
    work.push(CoerceWork::CheckArm(state));
    if pass == Pass::Convert {
        work.push(CoerceWork::Members(node));
    }
    work.push(CoerceWork::Visit(arm));
}

fn coerce<'a>(
    value: Value,
    compiled: &'a CompiledSchema,
    subs: &mut SubValidators<'a>,
    pass: Pass,
) -> Result<Value, SchemaError> {
    let mut current = value;
    let mut reentries = HashSet::new();
    let mut ref_conversions = RefConversions::default();
    let mut cuts = 0;
    let mut retrying_unions = 0;
    let mut work = vec![CoerceWork::Visit(CoerceNode::root(compiled))];
    while let Some(task) = work.pop() {
        match task {
            CoerceWork::Visit(node) => {
                let schema = node.schema;
                if pass == Pass::Convert {
                    if schema["$ref"].is_string() {
                        if let Some(plan) = node.plan
                            && let RefBinding::Target { plan, .. } =
                                compiled.inner.plan_nodes[plan].refs[0]
                        {
                            work.push(CoerceWork::Reenter {
                                node: CoerceNode {
                                    schema: compiled.inner.schema_for_plan(plan)?,
                                    plan: Some(plan),
                                    ..node
                                },
                                is_ref: true,
                            });
                        }
                    } else if let Some(literal) = schema.get("const") {
                        if let Some(converted) = convert_literal(literal, &current) {
                            current = converted;
                        }
                    } else if let Some(values) = schema["enum"].as_array() {
                        if !values.iter().any(|value| super::equal(value, &current)) {
                            for value in values {
                                if let Some(converted) = convert_literal(value, &current)
                                    && node.check(compiled, &converted, subs)?
                                {
                                    current = converted;
                                    break;
                                }
                            }
                        }
                    } else if let Some(arms) = schema["anyOf"]
                        .as_array()
                        .or_else(|| schema["oneOf"].as_array())
                    {
                        work.push(CoerceWork::Union(node, arms));
                    } else if let Some(arms) = schema["allOf"].as_array() {
                        work.push(CoerceWork::Members(node));
                        work.push(CoerceWork::Fold(node, arms, 0));
                    } else {
                        work.push(CoerceWork::Type(node));
                    }
                } else {
                    // The primitive pass folds combinators and then applies
                    // the declared types. References were handled above.
                    work.push(CoerceWork::Type(node));
                    for keyword in ["oneOf", "anyOf"] {
                        if let Some(arms) = schema.get(keyword).and_then(Value::as_array) {
                            work.push(CoerceWork::Union(node, arms));
                        }
                    }
                    if let Some(arms) = schema["allOf"].as_array() {
                        work.push(CoerceWork::Fold(node, arms, 0));
                    }
                }
            }
            CoerceWork::Reenter { node, is_ref } => {
                let key = (node.schema as *const Value, node.depth);
                if !reentries.insert(key) {
                    cuts += 1;
                    continue;
                }
                // Union candidates clone their inputs. Cache the same
                // reference conversion across arms by exact JSON content.
                let memo = if is_ref && retrying_unions > 0 {
                    let input = render_json(&current, JsonRendering::CoercionKey);
                    if let Some(result) = ref_conversions
                        .0
                        .get(&key.0)
                        .and_then(|entries| entries.get(&input))
                    {
                        super::drop_value(std::mem::replace(
                            &mut current,
                            super::clone_value(result),
                        ));
                        reentries.remove(&key);
                        continue;
                    }
                    Some((input, cuts))
                } else {
                    None
                };
                work.push(CoerceWork::Leave(key, memo));
                work.push(CoerceWork::Visit(node));
            }
            CoerceWork::Leave(key, memo) => {
                reentries.remove(&key);
                if let Some((input, before)) = memo
                    && before == cuts
                {
                    let entries = ref_conversions.0.entry(key.0).or_default();
                    if let Some(replaced) = entries.insert(input, super::clone_value(&current)) {
                        super::drop_value(replaced);
                    }
                }
            }
            CoerceWork::Wrap => current = Value::Array(vec![current]),
            CoerceWork::Fold(node, arms, next) => {
                if let Some(arm) = arms.get(next) {
                    work.push(CoerceWork::Fold(node, arms, next + 1));
                    work.push(CoerceWork::Visit(node.child(&compiled.inner, arm)));
                }
            }
            CoerceWork::Union(node, arms) => {
                let mut accepted = false;
                for arm in arms {
                    if node
                        .child(&compiled.inner, arm)
                        .check(compiled, &current, subs)?
                    {
                        accepted = true;
                        break;
                    }
                }
                if !accepted && !arms.is_empty() {
                    if pass == Pass::Convert && arms.len() > 1 {
                        retrying_unions += 1;
                    }
                    let original = std::mem::take(&mut current);
                    schedule_candidate(
                        &mut work,
                        Union {
                            node,
                            arms,
                            original,
                            index: 0,
                        },
                        &compiled.inner,
                        &mut current,
                        pass,
                    );
                } else if pass == Pass::Convert {
                    work.push(CoerceWork::Members(node));
                }
            }
            CoerceWork::CheckArm(mut state) => {
                let test = if pass == Pass::Convert {
                    state.node
                } else {
                    state.node.child(&compiled.inner, &state.arms[state.index])
                };
                if test.check(compiled, &current, subs)? {
                    if pass == Pass::Convert && state.arms.len() > 1 {
                        retrying_unions -= 1;
                    }
                    super::drop_value(state.original);
                } else if state.index + 1 < state.arms.len() {
                    super::drop_value(std::mem::take(&mut current));
                    state.index += 1;
                    schedule_candidate(&mut work, state, &compiled.inner, &mut current, pass);
                } else {
                    super::drop_value(std::mem::replace(&mut current, state.original));
                    if pass == Pass::Convert {
                        if state.arms.len() > 1 {
                            retrying_unions -= 1;
                        }
                        work.push(CoerceWork::Members(state.node));
                    }
                }
            }
            CoerceWork::Type(node) => {
                let schema = node.schema;
                if pass == Pass::Convert {
                    let kind = schema["type"].as_str().or_else(|| {
                        if schema.get("type").is_some() {
                            return None;
                        }
                        if schema.get("properties").is_some()
                            || schema.get("patternProperties").is_some()
                        {
                            Some("object")
                        } else if schema.get("items").is_some()
                            || schema.get("prefixItems").is_some()
                        {
                            Some("array")
                        } else {
                            None
                        }
                    });
                    match kind {
                        Some("object") => work.push(CoerceWork::Members(node)),
                        Some("array") => {
                            if let Some(array) = current.as_array() {
                                let children = array_children(array, schema);
                                schedule_children(&mut work, node, &mut current, children);
                            } else if tuple_items(schema).is_none() {
                                work.push(CoerceWork::Wrap);
                                if let Some(item) =
                                    schema.get("items").filter(|item| item.is_object())
                                {
                                    work.push(CoerceWork::Reenter {
                                        node: node.child(&compiled.inner, item),
                                        is_ref: false,
                                    });
                                }
                            }
                        }
                        Some(kind) => {
                            if let Some(converted) = coerce_primitive(&current, kind, pass) {
                                current = converted;
                            }
                        }
                        None => {}
                    }
                } else {
                    let types: Vec<_> = match &schema["type"] {
                        Value::String(name) => vec![name.as_str()],
                        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
                        _ => Vec::new(),
                    };
                    if !(types.len() > 1 && types.iter().any(|kind| type_matches(kind, &current))) {
                        for kind in &types {
                            if let Some(converted) = coerce_primitive(&current, kind, pass) {
                                current = converted;
                                break;
                            }
                        }
                    }
                    if types.contains(&"object") && current.is_object() {
                        work.push(CoerceWork::Members(node));
                    } else if types.contains(&"array")
                        && let Some(array) = current.as_array()
                    {
                        let children = array_children(array, schema);
                        schedule_children(&mut work, node, &mut current, children);
                    }
                }
            }
            CoerceWork::Members(node) => {
                let children = match object_children(&compiled.inner, &current, node.schema) {
                    Ok(children) => children,
                    Err(error) => {
                        super::drop_value(current);
                        for step in work {
                            match step {
                                CoerceWork::Children(state) | CoerceWork::Restore(state) => {
                                    super::drop_value(state.value);
                                }
                                CoerceWork::CheckArm(state) => super::drop_value(state.original),
                                _ => {}
                            }
                        }
                        return Err(error);
                    }
                };
                schedule_children(&mut work, node, &mut current, children);
            }
            CoerceWork::Children(mut state) => {
                let Some((slot, schema)) = state.children.get(state.next) else {
                    current = state.value;
                    continue;
                };
                current = take_child(&mut state.value, slot);
                let node = CoerceNode {
                    depth: state.node.depth + 1,
                    ..state.node.child(&compiled.inner, schema)
                };
                work.push(CoerceWork::Restore(state));
                work.push(CoerceWork::Visit(node));
            }
            CoerceWork::Restore(mut state) => {
                put_child(
                    &mut state.value,
                    &state.children[state.next].0,
                    std::mem::take(&mut current),
                );
                state.next += 1;
                work.push(CoerceWork::Children(state));
            }
        }
    }
    Ok(current)
}

fn convert_literal(literal: &Value, input: &Value) -> Option<Value> {
    let kind = match literal {
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        _ => return None,
    };
    coerce_primitive(input, kind, Pass::Convert)
        .filter(|candidate| super::equal(candidate, literal))
}

fn number_from_string(text: &str, pass: Pass) -> Option<f64> {
    if pass == Pass::Primitive && super::ecma_number::js_trim(text).is_empty() {
        return None;
    }
    let number = super::ecma_number::js_to_number(text);
    if number.is_finite() {
        return Some(number);
    }
    if pass == Pass::Primitive {
        return None;
    }
    if text.eq_ignore_ascii_case("true") {
        return Some(1.0);
    }
    if text.eq_ignore_ascii_case("false") {
        return Some(0.0);
    }
    let digits = text.strip_suffix('n')?;
    let magnitude = digits.strip_prefix('-').unwrap_or(digits);
    if magnitude.is_empty()
        || (magnitude.starts_with('0') && magnitude.len() > 1)
        || !magnitude.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    digits
        .parse::<i64>()
        .ok()
        .filter(|n| n.unsigned_abs() <= 9_007_199_254_740_991)
        .map(|n| n as f64)
}

fn coerce_primitive(value: &Value, kind: &str, pass: Pass) -> Option<Value> {
    match kind {
        "number" | "integer" => {
            let number = match value {
                Value::Null => 0.0,
                Value::Bool(flag) => {
                    if *flag {
                        1.0
                    } else {
                        0.0
                    }
                }
                Value::String(text) => number_from_string(text, pass)?,
                Value::Number(number)
                    if pass == Pass::Convert
                        && kind == "integer"
                        && super::js::integer_value(number).is_none()
                        && !super::js::is_js_integer(value) =>
                {
                    number.as_f64()?
                }
                _ => return None,
            };
            if kind == "integer" && number.fract() != 0.0 {
                if pass == Pass::Primitive {
                    return None;
                }
                return Some(super::ecma_number::js_f64_to_number(number.trunc()));
            }
            Some(super::ecma_number::js_f64_to_number(number))
        }
        "boolean" => match value {
            Value::Null => Some(Value::Bool(false)),
            Value::String(text)
                if pass == Pass::Convert && (text.eq_ignore_ascii_case("true") || text == "1") =>
            {
                Some(Value::Bool(true))
            }
            Value::String(text)
                if pass == Pass::Convert && (text.eq_ignore_ascii_case("false") || text == "0") =>
            {
                Some(Value::Bool(false))
            }
            Value::String(text) if text == "true" => Some(Value::Bool(true)),
            Value::String(text) if text == "false" => Some(Value::Bool(false)),
            Value::Number(number) if number.as_f64() == Some(1.0) => Some(Value::Bool(true)),
            Value::Number(number) if number.as_f64() == Some(0.0) => Some(Value::Bool(false)),
            _ => None,
        },
        "string" => match value {
            Value::Null => Some(Value::String(
                if pass == Pass::Convert { "null" } else { "" }.to_owned(),
            )),
            Value::Number(_) | Value::Bool(_) => {
                super::ecma_number::js_value_to_string(value).map(Value::String)
            }
            _ => None,
        },
        "null" => match value {
            Value::String(text) if text.is_empty() => Some(Value::Null),
            Value::String(text)
                if pass == Pass::Convert
                    && (text == "0"
                        || text.eq_ignore_ascii_case("null")
                        || text.eq_ignore_ascii_case("undefined")) =>
            {
                Some(Value::Null)
            }
            Value::Number(number) if number.as_f64() == Some(0.0) => Some(Value::Null),
            Value::Bool(false) => Some(Value::Null),
            _ => None,
        },
        _ => None,
    }
}
