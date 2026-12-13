//! Build a finite, immutable plan for each reached schema node.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde_json::Value;

use super::ir::{
    DynamicAnchors, PlanChild, PlanId, PlanNode, Plans, RefBinding, RegexSlot, SchemaPath,
    render_path, schema_children,
};
use super::refs::{Resolved, Resolver, resolve_uri};
use super::{Draft, SchemaError, UnresolvedRefs};

enum Visit<'a> {
    Enter(&'a Value, PlanId, Rc<str>),
    Child {
        parent: PlanId,
        keyword: &'static str,
        schema: &'a Value,
        base: Rc<str>,
    },
    Reference {
        parent: PlanId,
        reference: &'a str,
        base: Rc<str>,
        dynamic: bool,
    },
}

pub(super) struct SchemaIndex<'a> {
    pub(super) regexes: &'a HashMap<*const Value, RegexSlot>,
    pub(super) locations: &'a HashMap<*const Value, usize>,
    pub(super) paths: &'a [SchemaPath],
}

struct Admission<'a, 'index> {
    resolver: &'index mut Resolver<'a>,
    draft: Draft,
    unresolved_refs: UnresolvedRefs,
    reject_legacy_recursion: bool,
    index: SchemaIndex<'index>,
    work: Vec<Visit<'a>>,
    admitted: HashMap<*const Value, PlanId>,
    plans: Vec<PlanNode>,
    scopes: HashSet<Rc<str>>,
    anchor_names: HashSet<String>,
    anchors: DynamicAnchors,
}

impl<'a> Admission<'a, '_> {
    fn invalid_schema(&self, schema: &Value) -> SchemaError {
        SchemaError::InvalidSchema {
            path: render_path(
                self.index.paths,
                self.index.locations[&(schema as *const Value)],
            ),
        }
    }

    fn plan(&mut self, schema: &'a Value, base: Rc<str>) -> Result<PlanId, SchemaError> {
        let pointer = schema as *const Value;
        if let Some(plan) = self.admitted.get(&pointer) {
            return Ok(*plan);
        }
        if !schema.is_object() && !schema.is_boolean() {
            return Err(self.invalid_schema(schema));
        }
        let base = self.resolver.base_for(schema, base);
        let scope = self
            .resolver
            .resource(&base)
            .filter(|root| std::ptr::eq(*root, schema))
            .map(|_| {
                self.scopes.insert(Rc::clone(&base));
                base.to_string()
            });
        let plan = self.plans.len();
        self.admitted.insert(pointer, plan);
        self.plans.push(PlanNode {
            schema_location: self.index.locations[&pointer],
            children: Vec::new(),
            scope,
            refs: [RefBinding::Unresolved, RefBinding::Unresolved],
        });
        self.work.push(Visit::Enter(schema, plan, base));
        Ok(plan)
    }

    fn run(&mut self) -> Result<(), SchemaError> {
        while let Some(step) = self.work.pop() {
            match step {
                Visit::Enter(schema, plan, base) => self.enter(schema, plan, base)?,
                Visit::Child {
                    parent,
                    keyword,
                    schema,
                    base,
                } => {
                    let plan = self.plan(schema, base)?;
                    self.plans[parent].children.push(PlanChild {
                        keyword,
                        schema: schema as *const Value,
                        plan,
                    });
                }
                Visit::Reference {
                    parent,
                    reference,
                    base,
                    dynamic,
                } => {
                    let resolved = match self.resolver.resolve(reference, &base) {
                        Ok(resolved) => resolved,
                        Err(_) if self.unresolved_refs == UnresolvedRefs::Reject => continue,
                        Err(error) => return Err(error),
                    };
                    let target = self.plan(resolved.schema, Rc::clone(&resolved.base))?;
                    // A dynamic reference only uses the runtime scope when
                    // its original URI ends at a matching dynamic anchor.
                    let anchor = if dynamic {
                        let uri = resolve_uri(reference, &base);
                        uri.split_once('#')
                            .map(|(_, name)| name)
                            .filter(|name| !name.is_empty() && !name.starts_with('/'))
                            .filter(|name| {
                                resolved
                                    .schema
                                    .get("$dynamicAnchor")
                                    .and_then(Value::as_str)
                                    == Some(*name)
                            })
                            .map(str::to_owned)
                    } else {
                        None
                    };
                    if let Some(anchor) = &anchor {
                        self.anchor_names.insert(anchor.clone());
                    }
                    let scope = (anchor.is_none() && resolved.base != base).then(|| {
                        self.scopes.insert(Rc::clone(&resolved.base));
                        resolved.base.to_string()
                    });
                    self.plans[parent].refs[usize::from(dynamic)] = RefBinding::Target {
                        plan: target,
                        scope,
                        anchor,
                    };
                }
            }
        }
        Ok(())
    }

    fn enter(&mut self, schema: &'a Value, plan: PlanId, base: Rc<str>) -> Result<(), SchemaError> {
        let reference = schema.get("$ref").and_then(Value::as_str);
        if self.draft.ref_only(schema) {
            if let Some(reference) = reference {
                self.work.push(Visit::Reference {
                    parent: plan,
                    reference,
                    base,
                    dynamic: false,
                });
            }
            return Ok(());
        }
        if self.reject_legacy_recursion && schema.get("$recursiveRef").is_some() {
            return Err(SchemaError::UnsupportedRecursiveRef);
        }
        if let Some(slot) = self.index.regexes.get(&(schema as *const Value)) {
            slot.admit(schema)?;
        }
        let (before, after) = schema_children(schema, self.draft);
        let child = |(keyword, schema)| Visit::Child {
            parent: plan,
            keyword,
            schema,
            base: Rc::clone(&base),
        };
        self.work.extend(after.into_iter().rev().map(child));
        if self.draft != Draft::Draft7
            && let Some(reference) = schema.get("$dynamicRef").and_then(Value::as_str)
        {
            self.work.push(Visit::Reference {
                parent: plan,
                reference,
                base: Rc::clone(&base),
                dynamic: true,
            });
        }
        if let Some(reference) = reference {
            self.work.push(Visit::Reference {
                parent: plan,
                reference,
                base: Rc::clone(&base),
                dynamic: false,
            });
        }
        self.work.extend(before.into_iter().rev().map(child));
        Ok(())
    }

    fn bind_dynamic_anchors(&mut self) -> Result<(), SchemaError> {
        while !self.anchor_names.is_empty() {
            // Only admitted resource scopes can be entered by the evaluator.
            // Compiling an anchor may load further registered resources.
            let candidates: Vec<_> = self
                .resolver
                .dynamic
                .iter()
                .filter(|((base, name), _)| {
                    self.anchor_names.contains(name)
                        && !self
                            .anchors
                            .get(base.as_ref())
                            .is_some_and(|anchors| anchors.contains_key(name))
                        && self.scopes.contains(base)
                })
                .map(|((base, name), schema)| (Rc::clone(base), name.clone(), *schema))
                .collect();
            if candidates.is_empty() {
                break;
            }
            for (base, name, schema) in candidates {
                let plan = self.plan(schema, Rc::clone(&base))?;
                self.anchors
                    .entry(base.to_string())
                    .or_default()
                    .insert(name, plan);
                self.run()?;
            }
        }
        Ok(())
    }
}

pub(super) fn admit<'a>(
    resolver: &mut Resolver<'a>,
    options: super::ir::AdmissionOptions,
    index: SchemaIndex<'_>,
    entry: Resolved<'a>,
) -> Result<Plans, SchemaError> {
    let mut builder = Admission {
        resolver,
        draft: options.draft,
        unresolved_refs: options.unresolved_refs,
        reject_legacy_recursion: options.reject_legacy_recursion,
        index,
        work: Vec::new(),
        admitted: HashMap::new(),
        plans: Vec::new(),
        scopes: HashSet::new(),
        anchor_names: HashSet::new(),
        anchors: HashMap::new(),
    };
    builder.plan(entry.schema, entry.base)?;
    builder.run()?;
    builder.bind_dynamic_anchors()?;
    Ok((builder.plans, builder.anchors))
}
