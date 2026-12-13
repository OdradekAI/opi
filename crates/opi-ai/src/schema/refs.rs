//! Offline resolution of resource identifiers, anchors, and JSON Pointers.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use serde_json::{Map, Value};
use url::{Position, Url};

use super::{Draft, SchemaError, js::js_keys};

const DEFAULT_BASE: &str = "https://json-schema.invalid/root.json";
const SUBSCHEMAS: &[&str] = &[
    "additionalProperties",
    "propertyNames",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "unevaluatedProperties",
    "unevaluatedItems",
    "additionalItems",
    "contentSchema",
    "items",
];
const MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];
const LISTS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems", "items"];

pub(super) struct Resolved<'a> {
    pub(super) schema: &'a Value,
    pub(super) base: Rc<str>,
}

pub(super) struct Resolver<'a> {
    draft: Draft,
    registry: &'a Map<String, Value>,
    resources: HashMap<Rc<str>, &'a Value>,
    bases: HashMap<*const Value, Rc<str>>,
    anchors: HashMap<String, &'a Value>,
    pub(super) dynamic: BTreeMap<(Rc<str>, String), &'a Value>,
}

impl<'a> Resolver<'a> {
    pub(super) fn new(root: &'a Value, registry: &'a Map<String, Value>, draft: Draft) -> Self {
        let mut resolver = Self {
            draft,
            registry,
            resources: HashMap::new(),
            bases: HashMap::new(),
            anchors: HashMap::new(),
            dynamic: BTreeMap::new(),
        };
        resolver.load(root, root_base());
        resolver
    }

    pub(super) fn base_for(&self, schema: &Value, enclosing: Rc<str>) -> Rc<str> {
        if let Some(base) = self.bases.get(&(schema as *const Value)) {
            return Rc::clone(base);
        }
        // A pointer may select an object outside the structural index. Its
        // own ID can affect relative references without registering a name.
        match schema.get("$id").and_then(Value::as_str) {
            Some(id)
                if !(self.draft == Draft::Draft7
                    && (id.starts_with('#') || self.draft.ref_only(schema))) =>
            {
                document_of(&resolve_uri(id, &enclosing)).into()
            }
            _ => enclosing,
        }
    }

    pub(super) fn resource(&self, base: &str) -> Option<&'a Value> {
        self.resources.get(base).copied()
    }

    pub(super) fn resolve(
        &mut self,
        reference: &str,
        base: &str,
    ) -> Result<Resolved<'a>, SchemaError> {
        let uri = resolve_uri(reference, base);
        let (doc, raw_fragment) = uri.split_once('#').unwrap_or((&uri, ""));
        let fragment = decode_uri_component(raw_fragment)?;
        let root = match self.resource(doc) {
            Some(root) => root,
            None => {
                let registered = self
                    .registry
                    .get(doc)
                    .ok_or_else(|| unresolved(reference))?;
                self.load(registered, doc.into());
                registered
            }
        };
        let mut base: Rc<str> = doc.into();
        let mut schema = root;
        if let Some(pointer) = fragment.strip_prefix('/') {
            for token in pointer.split('/') {
                let key = token.replace("~1", "/").replace("~0", "~");
                schema = match schema {
                    Value::Object(fields) => fields.get(&key),
                    Value::Array(values) => key
                        .parse::<usize>()
                        .ok()
                        .filter(|index| index.to_string() == key)
                        .and_then(|index| values.get(index)),
                    _ => None,
                }
                .ok_or_else(|| unresolved(reference))?;
                if let Some(indexed) = self.bases.get(&(schema as *const Value)) {
                    base = Rc::clone(indexed);
                }
            }
        } else if !fragment.is_empty() {
            schema = self
                .anchors
                .get(&format!("{doc}#{fragment}"))
                .copied()
                .ok_or_else(|| unresolved(reference))?;
            if let Some(indexed) = self.bases.get(&(schema as *const Value)) {
                base = Rc::clone(indexed);
            }
        }
        Ok(Resolved { schema, base })
    }

    fn load(&mut self, root: &'a Value, base: Rc<str>) {
        self.resources.insert(Rc::clone(&base), root);
        let mut work = vec![(root, base)];
        while let Some((schema, mut base)) = work.pop() {
            if !schema.is_object() || self.bases.contains_key(&(schema as *const Value)) {
                continue;
            }
            let ref_only = self.draft.ref_only(schema);
            if !ref_only && let Some(id) = schema.get("$id").and_then(Value::as_str) {
                if self.draft == Draft::Draft7 && id.starts_with('#') {
                    self.anchors.insert(format!("{base}{id}"), schema);
                } else {
                    let uri = resolve_uri(id, &base);
                    base = document_of(&uri).into();
                    self.resources.insert(Rc::clone(&base), schema);
                    if uri.len() > base.len() + 1 {
                        self.anchors.insert(uri, schema);
                    }
                }
            }
            self.bases.insert(schema as *const Value, Rc::clone(&base));
            if ref_only {
                continue;
            }
            if self.draft != Draft::Draft7 {
                if let Some(anchor) = schema.get("$anchor").and_then(Value::as_str) {
                    self.anchors.insert(format!("{base}#{anchor}"), schema);
                }
                if let Some(anchor) = schema.get("$dynamicAnchor").and_then(Value::as_str) {
                    self.anchors.insert(format!("{base}#{anchor}"), schema);
                    self.dynamic
                        .insert((Rc::clone(&base), anchor.to_owned()), schema);
                }
            }
            // Reverse scheduling preserves the source's depth-first keyword
            // and JS property order, including duplicate-name replacement.
            for keyword in LISTS.iter().rev() {
                if let Some(items) = schema.get(keyword).and_then(Value::as_array) {
                    work.extend(items.iter().rev().map(|item| (item, Rc::clone(&base))));
                }
            }
            for keyword in MAPS.iter().rev() {
                if let Some(map) = schema.get(keyword).and_then(Value::as_object) {
                    work.extend(
                        js_keys(map)
                            .into_iter()
                            .rev()
                            .map(|key| (&map[key], Rc::clone(&base))),
                    );
                }
            }
            work.extend(
                SUBSCHEMAS
                    .iter()
                    .rev()
                    .filter_map(|keyword| schema.get(keyword))
                    .map(|child| (child, Rc::clone(&base))),
            );
        }
    }
}

pub(super) fn root_base() -> Rc<str> {
    DEFAULT_BASE.into()
}

pub(super) fn normalize_registry(documents: Map<String, Value>) -> Map<String, Value> {
    let mut result = Map::new();
    for (uri, document) in documents {
        let uri = resolve_uri(&uri, DEFAULT_BASE);
        if let Some(replaced) = result.insert(document_of(&uri).to_owned(), document) {
            super::drop_value(replaced);
        }
    }
    result
}

pub(super) fn resolve_uri(reference: &str, base: &str) -> String {
    Url::parse(base)
        .and_then(|base| base.join(reference))
        .map(|url| serialize_url(url, reference, base))
        .unwrap_or_else(|_| {
            if reference.starts_with('#') {
                format!("{}{}", document_of(base), reference)
            } else {
                reference.to_owned()
            }
        })
}

fn serialize_url(url: Url, reference: &str, base: &str) -> String {
    let path = url.path();
    if url.scheme() == "file"
        && let [b'/', drive, b'|' | b':', rest @ ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
        && (rest.is_empty() || rest.starts_with(b"/"))
    {
        // The pinned URL parser can retain a legacy pipe or drop the
        // authority of a file URL with a drive. Pi retains that authority.
        let host = if url.has_host() {
            url.host_str().map(str::to_owned)
        } else {
            file_authority(reference)
                .or_else(|| file_authority(base))
                .and_then(|authority| Url::parse(&format!("file://{authority}/")).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
        };
        return format!(
            "file://{}/{}:{}{}",
            host.as_deref().unwrap_or(""),
            char::from(*drive),
            &path[3..],
            &url[Position::AfterPath..]
        );
    }
    // An opaque path keeps interior spaces. Node escapes the last space
    // before a query or fragment, so removing the fragment keeps the ID stable.
    if url.cannot_be_a_base()
        && path.ends_with(' ')
        && (url.query().is_some() || url.fragment().is_some())
    {
        let path_end = url[..Position::AfterPath].len();
        return format!(
            "{}%20{}",
            &url.as_str()[..path_end - 1],
            &url[Position::AfterPath..]
        );
    }
    url.into()
}

fn file_authority(input: &str) -> Option<String> {
    let address = input
        .trim_matches(|ch| ch <= ' ')
        .replace(['\t', '\r', '\n'], "");
    let path = if address
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        &address[5..]
    } else {
        &address
    };
    let mut chars = path.chars();
    if !matches!(chars.next(), Some('/' | '\\')) || !matches!(chars.next(), Some('/' | '\\')) {
        return None;
    }
    // An explicit empty authority (three separators) clears the base host.
    chars
        .as_str()
        .split(['/', '\\', '?', '#'])
        .next()
        .map(str::to_owned)
}

fn document_of(uri: &str) -> &str {
    uri.split_once('#').map_or(uri, |(doc, _)| doc)
}

fn unresolved(reference: &str) -> SchemaError {
    SchemaError::UnresolvedRef {
        reference: reference.to_owned(),
    }
}

fn decode_uri_component(text: &str) -> Result<String, SchemaError> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    let malformed = || SchemaError::Uri {
        detail: "malformed percent escape".to_owned(),
    };
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = bytes
                .next()
                .and_then(|b| char::from(b).to_digit(16))
                .ok_or_else(malformed)?;
            let lo = bytes
                .next()
                .and_then(|b| char::from(b).to_digit(16))
                .ok_or_else(malformed)?;
            out.push(((hi << 4) | lo) as u8);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).map_err(|_| SchemaError::Uri {
        detail: "fragment is not valid UTF-8".to_owned(),
    })
}
