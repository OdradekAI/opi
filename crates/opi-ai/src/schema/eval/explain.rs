//! Ordered diagnostics for an instance already rejected by the evaluator.

use super::{
    Draft, Evaluator, FormatChecks, SchemaError, Stage, child_pointer, eval_leaf, guards,
    index_pointer, js_deep_equal, js_keys,
};
use crate::schema::ValidationError;
use crate::schema::ecma_number::json_number_to_string;
use crate::schema::ir::{Compiled, PlanId, RefBinding, RegexSlot};
use crate::schema::js::{JsonRendering, is_js_integer, render_json};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

type VisitKey = (PlanId, *const Value);

#[derive(Clone, Copy)]
pub(in crate::schema) enum LiteralDetail {
    Value,
    Shape,
}

#[derive(Clone)]
struct Subject<'a> {
    plan: PlanId,
    value: &'a Value,
    path: String,
}

impl Subject<'_> {
    fn key(&self) -> VisitKey {
        (self.plan, self.value)
    }
}

struct Alternatives<'a> {
    subject: Subject<'a>,
    keyword: &'static str,
    arms: Vec<PlanId>,
    next: usize,
    best: Option<((usize, usize), Vec<ValidationError>)>,
}

enum Work<'a> {
    Visit(Subject<'a>),
    Emit(ValidationError),
    Union(Subject<'a>, &'static str),
    Alternatives(Alternatives<'a>),
    Compare(Alternatives<'a>, usize, usize),
    Remaining(Subject<'a>, usize),
    Done(VisitKey, usize),
}

struct Explainer<'a> {
    compiled: &'a Compiled,
    formats: &'a FormatChecks,
    literal_detail: LiteralDetail,
    output: Vec<ValidationError>,
    checks: HashMap<VisitKey, bool>,
    active: HashSet<VisitKey>,
    reference_targets: HashSet<PlanId>,
    memo: HashMap<VisitKey, Vec<ValidationError>>,
}

pub(in crate::schema) fn errors(
    compiled: &Compiled,
    formats: &FormatChecks,
    value: &Value,
    literal_detail: LiteralDetail,
) -> Result<Vec<ValidationError>, SchemaError> {
    let root = Subject {
        plan: compiled.root_plan,
        value,
        path: String::new(),
    };
    let mut explainer = Explainer {
        compiled,
        formats,
        literal_detail,
        output: Vec::new(),
        checks: HashMap::from([(root.key(), false)]),
        active: HashSet::new(),
        memo: HashMap::new(),
        reference_targets: compiled
            .plan_nodes
            .iter()
            .flat_map(|node| node.refs.iter())
            .filter_map(|binding| match binding {
                RefBinding::Target { plan, .. } => Some(*plan),
                RefBinding::Unresolved => None,
            })
            .collect(),
    };
    let mut pending = vec![Work::Visit(root)];
    while let Some(work) = pending.pop() {
        match work {
            Work::Visit(subject) => explainer.visit(subject, &mut pending)?,
            Work::Emit(error) => explainer.output.push(error),
            Work::Union(subject, keyword) => explainer.union(subject, keyword, &mut pending)?,
            Work::Alternatives(mut alternatives) => {
                if let Some(&plan) = alternatives.arms.get(alternatives.next) {
                    let subject = Subject {
                        plan,
                        ..alternatives.subject.clone()
                    };
                    let declared = explainer.declared_keys(plan, subject.value)?;
                    alternatives.next += 1;
                    pending.push(Work::Compare(
                        alternatives,
                        explainer.output.len(),
                        declared,
                    ));
                    pending.push(Work::Visit(subject));
                } else if let Some((_, errors)) = alternatives.best {
                    explainer.output.extend(errors);
                } else {
                    explainer.output.push(error(
                        alternatives.subject.path,
                        alternatives.keyword,
                        "matches no alternative",
                    ));
                }
            }
            Work::Compare(mut alternatives, start, declared) => {
                let errors = explainer.output.split_off(start);
                if let Some(first) = errors.first() {
                    let score = (declared, first.instance_path.encode_utf16().count());
                    if alternatives
                        .best
                        .as_ref()
                        .is_none_or(|(best, _)| score > *best)
                    {
                        alternatives.best = Some((score, errors));
                    }
                }
                pending.push(Work::Alternatives(alternatives));
            }
            Work::Remaining(subject, start) => {
                if explainer.output.len() == start {
                    explainer.remaining(subject, &mut pending)?;
                }
            }
            Work::Done(key, start) => {
                explainer.active.remove(&key);
                if explainer.reference_targets.contains(&key.0) {
                    explainer
                        .memo
                        .insert(key, explainer.output[start..].to_vec());
                }
            }
        }
    }
    if explainer.output.is_empty() {
        explainer.output.push(error("", "schema", "invalid"));
    }
    Ok(explainer.output)
}

fn error(path: impl Into<String>, keyword: &str, reason: impl Into<String>) -> ValidationError {
    ValidationError {
        instance_path: path.into(),
        keyword: keyword.to_owned(),
        reason: reason.into(),
    }
}

impl<'a> Explainer<'a> {
    fn probe(&self, plan: PlanId, value: &Value) -> Result<bool, SchemaError> {
        match Evaluator::new(self.compiled, self.formats).run_plan(plan, value) {
            // The authoritative traversal has already rejected the instance.
            // A diagnostic-only retry can meet a cycle the check skipped.
            Err(SchemaError::NoProgress) => Ok(false),
            other => other,
        }
    }

    fn passes(&mut self, plan: PlanId, value: &'a Value) -> Result<bool, SchemaError> {
        let key = (plan, value as *const Value);
        if let Some(passed) = self.checks.get(&key) {
            return Ok(*passed);
        }
        let passed = self.probe(plan, value)?;
        self.checks.insert(key, passed);
        Ok(passed)
    }

    fn child(&self, parent: PlanId, keyword: &str, schema: &Value) -> Option<PlanId> {
        self.compiled.plan_nodes[parent]
            .children
            .iter()
            .find(|child| child.keyword == keyword && std::ptr::eq(child.schema, schema))
            .map(|child| child.plan)
    }

    fn push_child(
        &self,
        work: &mut Vec<Work<'a>>,
        parent: PlanId,
        keyword: &str,
        schema: &Value,
        value: &'a Value,
        path: String,
    ) {
        if let Some(plan) = self.child(parent, keyword, schema) {
            work.push(Work::Visit(Subject { plan, value, path }));
        }
    }

    fn visit(
        &mut self,
        subject: Subject<'a>,
        pending: &mut Vec<Work<'a>>,
    ) -> Result<(), SchemaError> {
        let key = subject.key();
        if let Some(errors) = self.memo.get(&key) {
            self.output.extend(errors.iter().cloned());
            return Ok(());
        }
        if self.active.contains(&key) || self.passes(subject.plan, subject.value)? {
            return Ok(());
        }
        let schema = self.compiled.schema_for_plan(subject.plan)?;
        if schema == &Value::Bool(false) {
            self.output
                .push(error(subject.path, "false", "no value is allowed here"));
            return Ok(());
        }
        if self.compiled.draft.ref_only(schema) {
            self.active.insert(key);
            pending.push(Work::Done(key, self.output.len()));
            self.follow_ref(&subject, schema, pending);
            return Ok(());
        }
        if guards::is_type(schema) && !self.leaf(&Stage::TypeLeaf, schema, subject.value) {
            let expected = expected_types(&schema["type"]);
            self.output.push(error(
                subject.path,
                "type",
                format!("expected {expected}, got {}", type_name(subject.value)),
            ));
            return Ok(());
        }

        self.active.insert(key);
        let start = self.output.len();
        let mut work = Vec::new();
        let path = &subject.path;
        let numeric = subject.value.is_number();
        for (enabled, stage, keyword) in [
            (guards::is_enum(schema), Stage::EnumLeaf, "enum"),
            (guards::is_const(schema), Stage::ConstLeaf, "const"),
            (
                guards::is_min_length(schema),
                Stage::MinLengthLeaf,
                "minLength",
            ),
            (
                guards::is_max_length(schema),
                Stage::MaxLengthLeaf,
                "maxLength",
            ),
            (guards::is_pattern(schema), Stage::PatternLeaf, "pattern"),
            (guards::is_format(schema), Stage::FormatLeaf, "format"),
            (
                numeric && guards::is_minimum(schema),
                Stage::MinimumLeaf,
                "minimum",
            ),
            (
                numeric && guards::is_maximum(schema),
                Stage::MaximumLeaf,
                "maximum",
            ),
            (
                numeric && guards::is_exclusive_minimum(schema),
                Stage::ExclusiveMinimumLeaf,
                "exclusiveMinimum",
            ),
            (
                numeric && guards::is_exclusive_maximum(schema),
                Stage::ExclusiveMaximumLeaf,
                "exclusiveMaximum",
            ),
            (
                numeric && guards::is_multiple_of(schema),
                Stage::MultipleOfLeaf,
                "multipleOf",
            ),
        ] {
            if enabled && !self.leaf(&stage, schema, subject.value) {
                work.push(Work::Emit(error(
                    path,
                    keyword,
                    leaf_reason(keyword, &schema[keyword], self.literal_detail),
                )));
            }
        }
        if let Some(fields) = subject.value.as_object() {
            self.object(&subject, schema, fields, &mut work)?;
        }
        if let Some(items) = subject.value.as_array() {
            self.array(&subject, schema, items, &mut work)?;
        }
        for child in &self.compiled.plan_nodes[subject.plan].children {
            if child.keyword == "allOf" {
                work.push(Work::Visit(Subject {
                    plan: child.plan,
                    ..subject.clone()
                }));
            }
        }
        for keyword in ["anyOf", "oneOf"] {
            if schema.get(keyword).is_some_and(Value::is_array) {
                work.push(Work::Union(subject.clone(), keyword));
            }
        }
        if let Some(not) = schema
            .get("not")
            .and_then(|node| self.child(subject.plan, "not", node))
            && self.passes(not, subject.value)?
        {
            work.push(Work::Emit(error(
                path,
                "not",
                "must not match the schema in not",
            )));
        }
        if let Some(condition) = schema
            .get("if")
            .and_then(|node| self.child(subject.plan, "if", node))
        {
            let branch = if self.passes(condition, subject.value)? {
                "then"
            } else {
                "else"
            };
            if let Some(node) = schema.get(branch) {
                self.push_child(
                    &mut work,
                    subject.plan,
                    branch,
                    node,
                    subject.value,
                    path.clone(),
                );
            }
        }
        self.follow_ref(&subject, schema, &mut work);
        work.push(Work::Remaining(subject, start));
        pending.push(Work::Done(key, start));
        pending.extend(work.into_iter().rev());
        Ok(())
    }

    fn leaf(&self, stage: &Stage<'_>, schema: &Value, value: &Value) -> bool {
        eval_leaf(self.compiled, self.formats, stage, schema, value)
    }

    fn follow_ref(&self, subject: &Subject<'a>, schema: &Value, work: &mut Vec<Work<'a>>) {
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            work.push(match self.compiled.plan_nodes[subject.plan].refs[0] {
                RefBinding::Target { plan, .. } => Work::Visit(Subject {
                    plan,
                    ..subject.clone()
                }),
                RefBinding::Unresolved => Work::Emit(error(
                    &subject.path,
                    "$ref",
                    format!("unresolved reference {reference}"),
                )),
            });
        }
    }

    fn object(
        &mut self,
        subject: &Subject<'a>,
        schema: &Value,
        fields: &'a Map<String, Value>,
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), SchemaError> {
        let plan = subject.plan;
        let path = &subject.path;
        for key in guards::required_list(schema)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !fields.contains_key(key) {
                work.push(Work::Emit(error(
                    child_pointer(path, key),
                    "required",
                    "missing",
                )));
            }
        }
        let declared = schema.get("properties").and_then(Value::as_object);
        if let Some(declared) = declared {
            for key in js_keys(declared) {
                if let Some(value) = fields.get(key) {
                    self.push_child(
                        work,
                        plan,
                        "properties",
                        &declared[key],
                        value,
                        child_pointer(path, key),
                    );
                }
            }
        }
        let patterns = self
            .compiled
            .regexes
            .get(&(schema as *const Value))
            .map_or(&[][..], RegexSlot::property_patterns);
        for key in js_keys(fields) {
            let child_path = child_pointer(path, key);
            let mut known = declared.is_some_and(|map| map.contains_key(key));
            for (pattern, matcher) in patterns {
                if matcher.find(key).is_some() {
                    known = true;
                    self.push_child(
                        work,
                        plan,
                        "patternProperties",
                        &schema["patternProperties"][pattern],
                        &fields[key],
                        child_path.clone(),
                    );
                }
            }
            if !known && guards::is_additional_properties(schema) {
                let extra = &schema["additionalProperties"];
                if *extra == Value::Bool(false) {
                    work.push(Work::Emit(error(
                        &child_path,
                        "additionalProperties",
                        "unknown field",
                    )));
                } else {
                    self.push_child(
                        work,
                        plan,
                        "additionalProperties",
                        extra,
                        &fields[key],
                        child_path.clone(),
                    );
                }
            }
            if let Some(name) = schema
                .get("propertyNames")
                .and_then(|node| self.child(plan, "propertyNames", node))
                && !self.probe(name, &Value::String(key.to_owned()))?
            {
                work.push(Work::Emit(error(
                    child_path,
                    "propertyNames",
                    "invalid property name",
                )));
            }
        }
        for (enabled, stage, keyword) in [
            (
                guards::is_min_properties(schema),
                Stage::MinPropertiesLeaf,
                "minProperties",
            ),
            (
                guards::is_max_properties(schema),
                Stage::MaxPropertiesLeaf,
                "maxProperties",
            ),
        ] {
            if enabled && !self.leaf(&stage, schema, subject.value) {
                work.push(Work::Emit(error(
                    path,
                    keyword,
                    leaf_reason(keyword, &schema[keyword], self.literal_detail),
                )));
            }
        }
        self.dependencies(subject, schema, fields, work);
        Ok(())
    }

    fn dependencies(
        &self,
        subject: &Subject<'a>,
        schema: &Value,
        fields: &Map<String, Value>,
        work: &mut Vec<Work<'a>>,
    ) {
        for (keyword, enabled) in [
            (
                "dependentRequired",
                self.compiled.draft != Draft::Draft7 && guards::is_dependent_required(schema),
            ),
            ("dependencies", guards::is_dependencies(schema)),
            (
                "dependentSchemas",
                self.compiled.draft != Draft::Draft7 && guards::is_dependent_schemas(schema),
            ),
        ] {
            if enabled && let Some(dependencies) = schema.get(keyword).and_then(Value::as_object) {
                for key in js_keys(dependencies)
                    .into_iter()
                    .filter(|key| fields.contains_key(*key))
                {
                    let target = &dependencies[key];
                    if let Some(required) = target.as_array() {
                        for needed in required
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|name| !fields.contains_key(*name))
                        {
                            work.push(Work::Emit(error(
                                child_pointer(&subject.path, needed),
                                "dependentRequired",
                                format!("required when {key} is present"),
                            )));
                        }
                    } else {
                        self.push_child(
                            work,
                            subject.plan,
                            keyword,
                            target,
                            subject.value,
                            subject.path.clone(),
                        );
                    }
                }
            }
        }
    }

    fn array(
        &mut self,
        subject: &Subject<'a>,
        schema: &Value,
        items: &'a [Value],
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), SchemaError> {
        let plan = subject.plan;
        let path = &subject.path;
        let tuple = schema["items"].as_array();
        let prefix = if self.compiled.draft == Draft::Draft7 {
            None
        } else {
            schema["prefixItems"].as_array()
        };
        for (index, value) in items.iter().enumerate() {
            let child = if let Some(tuple) = tuple {
                tuple
                    .get(index)
                    .map(|schema| ("items", schema))
                    .or_else(|| {
                        schema
                            .get("additionalItems")
                            .map(|schema| ("additionalItems", schema))
                    })
            } else {
                prefix
                    .and_then(|items| items.get(index))
                    .map(|schema| ("prefixItems", schema))
                    .or_else(|| schema.get("items").map(|schema| ("items", schema)))
            };
            if let Some((keyword, node)) = child {
                self.push_child(work, plan, keyword, node, value, index_pointer(path, index));
            }
        }
        for (enabled, stage, keyword) in [
            (
                guards::is_min_items(schema),
                Stage::MinItemsLeaf,
                "minItems",
            ),
            (
                guards::is_max_items(schema),
                Stage::MaxItemsLeaf,
                "maxItems",
            ),
            (
                guards::is_unique_items(schema),
                Stage::UniqueItemsLeaf,
                "uniqueItems",
            ),
        ] {
            if enabled && !self.leaf(&stage, schema, subject.value) {
                work.push(Work::Emit(error(
                    path,
                    keyword,
                    leaf_reason(keyword, &schema[keyword], self.literal_detail),
                )));
            }
        }
        if let Some(contains) = schema
            .get("contains")
            .and_then(|node| self.child(plan, "contains", node))
        {
            let (min, max) = if self.compiled.draft == Draft::Draft7 {
                (1.0, f64::INFINITY)
            } else {
                (
                    schema["minContains"].as_f64().unwrap_or(1.0),
                    schema["maxContains"].as_f64().unwrap_or(f64::INFINITY),
                )
            };
            let mut matches = 0.0;
            for value in items {
                if self.passes(contains, value)? {
                    matches += 1.0;
                }
            }
            if matches < min || matches > max {
                let reason = if max.is_infinite() {
                    format!(
                        "expected at least {min} matching {}",
                        if min == 1.0 { "item" } else { "items" }
                    )
                } else if min == 0.0 {
                    format!(
                        "expected at most {max} matching {}",
                        if max == 1.0 { "item" } else { "items" }
                    )
                } else {
                    format!("expected between {min} and {max} matching items")
                };
                work.push(Work::Emit(error(path, "contains", reason)));
            }
        }
        Ok(())
    }

    fn union(
        &mut self,
        subject: Subject<'a>,
        keyword: &'static str,
        pending: &mut Vec<Work<'a>>,
    ) -> Result<(), SchemaError> {
        let arms: Vec<_> = self.compiled.plan_nodes[subject.plan]
            .children
            .iter()
            .filter(|child| child.keyword == keyword)
            .map(|child| child.plan)
            .collect();
        let mut matches = 0;
        for &plan in &arms {
            if self.passes(plan, subject.value)? {
                if keyword == "anyOf" {
                    return Ok(());
                }
                matches += 1;
            }
        }
        if matches == 1 {
            return Ok(());
        }
        if matches > 1 {
            self.output.push(error(
                subject.path,
                keyword,
                "matches more than one alternative",
            ));
            return Ok(());
        }
        if let Some((key, tags)) = self.tags(&arms)?
            && let Some(fields) = subject.value.as_object()
        {
            if let Some(index) = fields
                .get(key)
                .and_then(|actual| tags.iter().position(|tag| js_deep_equal(tag, actual)))
            {
                pending.push(Work::Visit(Subject {
                    plan: arms[index],
                    ..subject
                }));
            } else {
                self.output.push(error(
                    child_pointer(&subject.path, key),
                    keyword,
                    format!(
                        "expected one of {}",
                        list(tags.into_iter(), self.literal_detail)
                    ),
                ));
            }
        } else {
            pending.push(Work::Alternatives(Alternatives {
                subject,
                keyword,
                arms,
                next: 0,
                best: None,
            }));
        }
        Ok(())
    }

    fn declared(&self, plan: PlanId) -> Result<Option<&'a Map<String, Value>>, SchemaError> {
        let plan = match self.compiled.plan_nodes[plan].refs[0] {
            RefBinding::Target { plan, .. } => plan,
            RefBinding::Unresolved => plan,
        };
        Ok(self
            .compiled
            .schema_for_plan(plan)?
            .get("properties")
            .and_then(Value::as_object))
    }

    fn declared_keys(&self, plan: PlanId, value: &Value) -> Result<usize, SchemaError> {
        Ok(match (self.declared(plan)?, value.as_object()) {
            (Some(declared), Some(fields)) => fields
                .keys()
                .filter(|key| declared.contains_key(*key))
                .count(),
            _ => 0,
        })
    }

    fn tags(&self, arms: &[PlanId]) -> Result<Option<(&'a str, Vec<&'a Value>)>, SchemaError> {
        let properties: Vec<_> = arms
            .iter()
            .map(|&arm| self.declared(arm))
            .collect::<Result<_, _>>()?;
        if let Some(Some(first)) = properties.first() {
            for key in js_keys(first) {
                let tags: Vec<_> = properties
                    .iter()
                    .filter_map(|properties| (*properties)?.get(key)?.get("const"))
                    .filter(|value| !value.is_object() && !value.is_array())
                    .collect();
                if tags.len() == arms.len()
                    && tags.iter().enumerate().all(|(index, tag)| {
                        !tags[..index].iter().any(|prior| js_deep_equal(tag, prior))
                    })
                {
                    return Ok(Some((key, tags)));
                }
            }
        }
        Ok(None)
    }

    fn remaining(
        &mut self,
        subject: Subject<'a>,
        pending: &mut Vec<Work<'a>>,
    ) -> Result<(), SchemaError> {
        if self.compiled.draft == Draft::Draft7 {
            return Ok(());
        }
        let schema = self.compiled.schema_for_plan(subject.plan)?;
        let mut work = Vec::new();
        if self.compiled.reducer
            && (guards::is_unevaluated_properties(schema) || guards::is_unevaluated_items(schema))
        {
            let mut probe = Evaluator::new(self.compiled, self.formats);
            probe.skip_root_unevaluated = true;
            match probe.run_plan(subject.plan, subject.value) {
                Ok(true) => {
                    if let Some(facts) = probe.ctx.last() {
                        if let Some(fields) = subject.value.as_object()
                            && guards::is_unevaluated_properties(schema)
                        {
                            for key in js_keys(fields)
                                .into_iter()
                                .filter(|key| !facts.keys.contains(*key))
                            {
                                let path = child_pointer(&subject.path, key);
                                let target = &schema["unevaluatedProperties"];
                                if *target == Value::Bool(false) {
                                    work.push(Work::Emit(error(
                                        path,
                                        "unevaluatedProperties",
                                        "unknown field",
                                    )));
                                } else {
                                    self.push_child(
                                        &mut work,
                                        subject.plan,
                                        "unevaluatedProperties",
                                        target,
                                        &fields[key],
                                        path,
                                    );
                                }
                            }
                        }
                        if let Some(items) = subject.value.as_array()
                            && guards::is_unevaluated_items(schema)
                        {
                            for (index, value) in items
                                .iter()
                                .enumerate()
                                .filter(|(index, _)| !facts.indices.contains(&(*index as u64)))
                            {
                                let path = index_pointer(&subject.path, index);
                                let target = &schema["unevaluatedItems"];
                                if *target == Value::Bool(false) {
                                    work.push(Work::Emit(error(
                                        path,
                                        "unevaluatedItems",
                                        "unexpected item",
                                    )));
                                } else {
                                    self.push_child(
                                        &mut work,
                                        subject.plan,
                                        "unevaluatedItems",
                                        target,
                                        value,
                                        path,
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(false) | Err(SchemaError::NoProgress) => {}
                Err(error) => return Err(error),
            }
        }
        if work.is_empty() && guards::is_dynamic_ref(schema) {
            work.push(Work::Emit(error(
                subject.path,
                "$dynamicRef",
                "does not match the dynamically referenced schema",
            )));
        }
        pending.extend(work.into_iter().rev());
        Ok(())
    }
}

fn list<'a>(values: impl ExactSizeIterator<Item = &'a Value>, detail: LiteralDetail) -> String {
    let total = values.len();
    let entries = values
        .take(20)
        .map(|value| literal(value, detail))
        .collect::<Vec<_>>()
        .join(",");
    if total > 20 {
        format!("[{entries}, ... and {} more]", total - 20)
    } else {
        format!("[{entries}]")
    }
}

fn literal(value: &Value, detail: LiteralDetail) -> String {
    match value {
        Value::Object(_) | Value::Array(_) if matches!(detail, LiteralDetail::Value) => {
            render_json(value, JsonRendering::SchemaLiteral)
        }
        Value::Object(_) => "an object".to_owned(),
        Value::Array(_) => "an array".to_owned(),
        Value::Number(number) => json_number_to_string(number),
        _ => value.to_string(),
    }
}

fn leaf_reason(keyword: &str, bound: &Value, detail: LiteralDetail) -> String {
    let number = || json_number_to_string(bound.as_number().expect("numeric bound"));
    match keyword {
        "enum" => format!(
            "expected one of {}",
            list(bound.as_array().unwrap().iter(), detail)
        ),
        "const" => format!("expected {}", literal(bound, detail)),
        "pattern" => format!("expected to match {}", bound.as_str().unwrap()),
        "format" => format!("expected format {}", bound.as_str().unwrap()),
        "minimum" => format!("expected >= {}", number()),
        "maximum" => format!("expected <= {}", number()),
        "exclusiveMinimum" => format!("expected > {}", number()),
        "exclusiveMaximum" => format!("expected < {}", number()),
        "multipleOf" => format!("expected a multiple of {}", number()),
        "minLength" => format!("expected at least {} characters", number()),
        "maxLength" => format!("expected at most {} characters", number()),
        "minItems" => format!("expected at least {} items", number()),
        "maxItems" => format!("expected at most {} items", number()),
        "uniqueItems" => "expected unique items".to_owned(),
        "minProperties" => format!("expected at least {} properties", number()),
        "maxProperties" => format!("expected at most {} properties", number()),
        _ => unreachable!("known diagnostic keyword"),
    }
}

/// Pi joins declaration members in their original order, including unknown
/// entries. Nested arrays use the usual comma-separated JavaScript spelling.
fn expected_types(declaration: &Value) -> String {
    let Some(members) = declaration.as_array() else {
        return declaration
            .as_str()
            .expect("selected type string")
            .to_owned();
    };
    let mut pending: Vec<_> = members
        .iter()
        .enumerate()
        .rev()
        .map(|(index, value)| (value, if index == 0 { "" } else { " or " }))
        .collect();
    let mut description = String::new();
    while let Some((value, separator)) = pending.pop() {
        description.push_str(separator);
        match value {
            Value::Null => {}
            Value::Bool(value) => description.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => description.push_str(&json_number_to_string(value)),
            Value::String(value) => description.push_str(value),
            Value::Object(_) => description.push_str("[object Object]"),
            Value::Array(values) => pending.extend(
                values
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(index, value)| (value, if index == 0 { "" } else { "," })),
            ),
        }
    }
    description
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) if is_js_integer(value) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
