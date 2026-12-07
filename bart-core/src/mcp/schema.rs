use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use serde_json::{Map, Value};

mod ty;

use ty::{Atom, Field, Meta, Object, Reference, Ty, compact, identifier};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Primitive {
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl Primitive {
    fn parse(value: &Value) -> Option<Self> {
        Some(match value.as_str()? {
            "null" => Self::Null,
            "boolean" => Self::Boolean,
            "integer" => Self::Integer,
            "number" => Self::Number,
            "string" => Self::String,
            "array" => Self::Array,
            "object" => Self::Object,
            _ => return None,
        })
    }

    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Null => value.is_null(),
            Self::Boolean => value.is_boolean(),
            Self::Integer => {
                value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
            }
            Self::Number => value.is_number(),
            Self::String => value.is_string(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
        }
    }
}

const RESERVED: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield", "Any", "Never", "OneOf", "Ref", "Schema", "int", "float", "str", "bool",
    "list", "dict", "tuple",
];
const DEFS: &[&str] = &["$defs", "definitions"];
#[derive(Clone, Copy)]
enum Applicator {
    Ref,
    Not,
    Combine(Combination),
}

#[derive(Clone, Copy)]
enum Combination {
    All,
    Any,
    One,
}

const APPLICATORS: [(&str, Applicator); 5] = [
    ("$ref", Applicator::Ref),
    ("allOf", Applicator::Combine(Combination::All)),
    ("anyOf", Applicator::Combine(Combination::Any)),
    ("oneOf", Applicator::Combine(Combination::One)),
    ("not", Applicator::Not),
];
const EVALUATION_GROUPS: [(&str, &str, &[&str], &[&str]); 2] = [
    (
        "unevaluatedProperties",
        "additionalProperties",
        &["additionalProperties", "patternProperties"],
        &[
            "unevaluatedProperties",
            "additionalProperties",
            "properties",
            "patternProperties",
        ],
    ),
    (
        "unevaluatedItems",
        "items",
        &["items", "contains"],
        &[
            "unevaluatedItems",
            "items",
            "prefixItems",
            "contains",
            "minContains",
            "maxContains",
        ],
    ),
];
const METADATA: &[&str] = &[
    "title",
    "description",
    "default",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "$comment",
];
const TYPE_FACETS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
];

pub(super) fn walk<'a>(
    schema: &'a Map<String, Value>,
    visit: &mut impl FnMut(&'a Map<String, Value>),
) {
    visit(schema);
    for (key, node) in schema {
        children(key, node, |child| walk(child, visit));
    }
}

fn children<'a>(key: &str, node: &'a Value, mut visit: impl FnMut(&'a Map<String, Value>)) -> bool {
    let mut child = |node: &'a Value| {
        if let Value::Object(node) = node {
            visit(node);
        }
    };
    match key {
        "$defs" | "definitions" | "properties" | "patternProperties" | "dependentSchemas"
        | "dependencies" => {
            if let Value::Object(nodes) = node {
                nodes.values().for_each(child);
            }
        }
        "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" if node.is_array() => {
            if let Value::Array(nodes) = node {
                nodes.iter().for_each(child);
            }
        }
        "items"
        | "additionalItems"
        | "additionalProperties"
        | "unevaluatedItems"
        | "unevaluatedProperties"
        | "contains"
        | "propertyNames"
        | "if"
        | "then"
        | "else"
        | "not"
        | "contentSchema" => child(node),
        _ => return false,
    }
    true
}

fn empty_args_only(schema: &Map<String, Value>) -> bool {
    let max = schema.get("maxProperties").and_then(Value::as_u64);
    let unevaluated = dialect(schema) == Some(Dialect::Modern)
        && !schema.contains_key("additionalProperties")
        && schema.get("unevaluatedProperties") == Some(&Value::Bool(false));
    dialect(schema).is_some()
        && schema.get("type").and_then(Value::as_str) == Some("object")
        && (schema.get("additionalProperties") == Some(&Value::Bool(false))
            || max == Some(0)
            || unevaluated)
        && schema.iter().all(|(key, value)| match key.as_str() {
            "$schema" | "type" => true,
            "additionalProperties" => value.is_boolean(),
            "unevaluatedProperties" => unevaluated,
            "properties" | "patternProperties" | "dependentRequired" => empty_object(value),
            "required" => value.as_array().is_some_and(Vec::is_empty),
            "minProperties" => value.as_u64() == Some(0),
            "maxProperties" => max.is_some(),
            key => METADATA.contains(&key),
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Modern,
    Draft7,
}

fn empty_object(value: &Value) -> bool {
    value.as_object().is_some_and(Map::is_empty)
}

fn dialect(schema: &Map<String, Value>) -> Option<Dialect> {
    match schema.get("$schema") {
        None => Some(Dialect::Modern),
        Some(uri) => match uri.as_str()?.trim_end_matches('#') {
            "https://json-schema.org/draft/2020-12/schema" => Some(Dialect::Modern),
            "http://json-schema.org/draft-07/schema"
            | "https://json-schema.org/draft-07/schema" => Some(Dialect::Draft7),
            _ => None,
        },
    }
}

pub(super) fn summary(schema: &Map<String, Value>) -> Option<String> {
    if empty_args_only(schema) {
        return Some("{}".into());
    }
    let dialect = dialect(schema)?;
    let mut view = View {
        root: schema,
        refs: BTreeMap::new(),
        pending: BTreeSet::new(),
        dialect,
    };
    view.count_refs();
    let root = view.lower(schema, 0)?;
    if !view.pending.is_empty() {
        return None;
    }
    ty::summary(&root, dialect)
}

pub(super) fn render_args(schema: &Map<String, Value>, rules: &mut String) -> (String, String) {
    render_with(schema, rules, Slot::Args)
}

pub(super) fn render_return(schema: &Map<String, Value>, rules: &mut String) -> (String, String) {
    render_with(schema, rules, Slot::Return)
}

enum Slot {
    Args,
    Return,
}

fn render_with(schema: &Map<String, Value>, rules: &mut String, slot: Slot) -> (String, String) {
    dialect(schema)
        .and_then(|dialect| {
            let mut view = View {
                root: schema,
                refs: BTreeMap::new(),
                pending: BTreeSet::new(),
                dialect,
            };
            view.count_refs();
            let root = view.lower(schema, 0)?;
            let definitions = view.definitions()?;
            Some(match slot {
                Slot::Args => ty::render_args(&root, &definitions, dialect, rules),
                Slot::Return => ty::render_return(&root, &definitions, dialect, rules),
            })
        })
        .unwrap_or_else(|| (format!("Schema[{}]", compact(schema)), String::new()))
}

type Keys<'a> = BTreeMap<&'a str, &'a Value>;

struct View<'a> {
    root: &'a Map<String, Value>,
    refs: BTreeMap<Cow<'a, str>, RefUse<'a>>,
    pending: BTreeSet<&'a str>,
    dialect: Dialect,
}

struct RefUse<'a> {
    spelling: &'a str,
    count: usize,
}

fn pointer(reference: &str) -> Option<Cow<'_, str>> {
    let fragment = reference.strip_prefix('#')?;
    if fragment.contains('#') {
        return None;
    }
    let pointer = percent_encoding::percent_decode_str(fragment)
        .decode_utf8()
        .ok()?;
    pointer.starts_with('/').then_some(pointer)
}

impl<'a> View<'a> {
    fn count_refs(&mut self) {
        // A reachable cycle has an entry target with at least two incoming references.
        let mut todo = vec![self.root];
        while let Some(node) = todo.pop() {
            if let Some(reference) = node.get("$ref").and_then(Value::as_str) {
                if let Some(pointer) = pointer(reference) {
                    let target = self.definition(&pointer);
                    let uses = self.refs.entry(pointer).or_insert(RefUse {
                        spelling: reference,
                        count: 0,
                    });
                    uses.count += 1;
                    if uses.count == 1
                        && let Some(Value::Object(target)) = target
                    {
                        todo.push(target);
                    }
                }
                if self.dialect == Dialect::Draft7 {
                    continue;
                }
            }
            for (key, value) in node {
                if !DEFS.contains(&key.as_str()) {
                    children(key, value, |child| todo.push(child));
                }
            }
        }
    }

    fn definition(&self, pointer: &str) -> Option<&'a Value> {
        let (slot, name) = pointer.strip_prefix('/')?.split_once('/')?;
        if !DEFS.contains(&slot)
            || self.dialect == Dialect::Draft7 && slot != "definitions"
            || name.contains('/')
        {
            return None;
        }
        let names = self.root.get(slot)?.as_object()?;
        if name.contains('~') {
            // Decode in this order so "~01" is read as "~1", not "/".
            if !name
                .split('~')
                .skip(1)
                .all(|tail| tail.starts_with(['0', '1']))
            {
                return None;
            }
            let name = name.replace("~1", "/").replace("~0", "~");
            names.get(&name)
        } else {
            names.get(name)
        }
    }

    fn definitions(&mut self) -> Option<Vec<(Reference<'a>, Ty<'a>)>> {
        let mut emitted = BTreeSet::new();
        let mut defs = Vec::new();
        while let Some(reference) = self.pending.pop_first() {
            if emitted.insert(reference) {
                let target = self.definition(&pointer(reference)?)?;
                defs.push((self.reference(reference), self.node(target, 1)?));
            }
        }
        Some(defs)
    }

    fn reference(&self, path: &'a str) -> Reference<'a> {
        let alias = path.strip_prefix("#/").and_then(|tail| {
            let (slot, name) = tail.split_once('/')?;
            let collision = DEFS.iter().any(|&other| {
                other != slot
                    && self
                        .root
                        .get(other)
                        .and_then(Value::as_object)
                        .is_some_and(|defs| defs.contains_key(name))
            });
            (identifier(name) && !RESERVED.contains(&name) && !collision).then_some(name)
        });
        Reference { path, alias }
    }

    fn node(&mut self, value: &'a Value, depth: usize) -> Option<Ty<'a>> {
        Some(match value {
            Value::Bool(true) => Ty::Any,
            Value::Bool(false) => Ty::Never,
            Value::Object(node) => match self.lower(node, depth) {
                Some(ty) => ty,
                None if map_has_ref(node) => return None,
                None => Ty::Raw(value),
            },
            _ => Ty::Raw(value),
        })
    }

    fn lower(&mut self, node: &'a Map<String, Value>, depth: usize) -> Option<Ty<'a>> {
        if depth >= 40 || depth != 0 && (node.contains_key("$schema") || node.contains_key("$id")) {
            return None;
        }
        let mut keys: Keys<'_> = node
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        if depth == 0 {
            keys.remove("$schema");
            for &key in DEFS {
                if self.dialect == Dialect::Modern || key == "definitions" {
                    keys.remove(key);
                }
            }
        }
        if self.dialect == Dialect::Draft7
            && let Some(reference) = keys.remove("$ref")
        {
            return self.clause(Applicator::Ref, reference, depth + 1);
        }

        let retained = if self.dialect == Dialect::Modern {
            retain_evaluation_rules(&mut keys)
        } else {
            Keys::new()
        };
        let mut base = vec![self.base(&mut keys, depth)?];
        for (key, applicator) in APPLICATORS {
            if let Some(value) = keys.remove(key) {
                base.push(self.clause(applicator, value, depth + 1)?);
            }
        }
        keys.extend(retained);
        let meta = extract_meta(keys)?;
        Some(Ty::intersection(base).with(meta))
    }

    fn clause(&mut self, applicator: Applicator, value: &'a Value, depth: usize) -> Option<Ty<'a>> {
        Some(match applicator {
            Applicator::Ref => {
                let ptr = pointer(value.as_str()?)?;
                let uses = self.refs.get(&ptr)?;
                let target = self.definition(&ptr)?;
                if target
                    .as_object()
                    .is_some_and(|n| n.contains_key("$id") || n.contains_key("$schema"))
                {
                    return None;
                }
                if uses.count > 1 {
                    let spelling = uses.spelling;
                    self.pending.insert(spelling);
                    Ty::Ref(self.reference(spelling))
                } else {
                    self.node(target, depth)?
                }
            }
            Applicator::Not => Ty::Not(Box::new(self.node(value, depth)?)),
            Applicator::Combine(combination) => {
                let branches = value.as_array()?;
                if branches.is_empty() {
                    return None;
                }
                let terms = branches
                    .iter()
                    .map(|branch| self.node(branch, depth))
                    .collect::<Option<_>>()?;
                match combination {
                    Combination::One => Ty::OneOf(terms),
                    Combination::All => Ty::intersection(terms),
                    Combination::Any => Ty::union(terms),
                }
            }
        })
    }

    fn base(&mut self, keys: &mut Keys<'a>, depth: usize) -> Option<Ty<'a>> {
        let types = match keys.remove("type") {
            None => Vec::new(),
            Some(Value::Array(kinds)) if !kinds.is_empty() => {
                kinds.iter().map(Primitive::parse).collect::<Option<_>>()?
            }
            Some(kind) => vec![Primitive::parse(kind)?],
        };
        let properties = match keys.remove("properties") {
            Some(value) => Some(value.as_object()?),
            None => None,
        };
        let required = match keys.remove("required") {
            Some(value) => Some(value.as_array()?),
            None => None,
        };
        let extras = if keys.contains_key("patternProperties") {
            None
        } else {
            keys.remove("additionalProperties")
        };
        let object = if (types.is_empty() || types.contains(&Primitive::Object))
            && (properties.is_some()
                || required.is_some()
                || extras.is_some()
                || keys.contains_key("patternProperties"))
        {
            Some(self.object(properties, required, extras, depth)?)
        } else {
            None
        };

        let items = keys.remove("items");
        let (prefix, rest) = match self.dialect {
            Dialect::Modern => (keys.remove("prefixItems"), items),
            Dialect::Draft7 if items.is_some_and(Value::is_array) => {
                (items, keys.remove("additionalItems"))
            }
            Dialect::Draft7 => (None, items),
        };
        let array = if (types.is_empty() || types.contains(&Primitive::Array))
            && (prefix.is_some() || rest.is_some())
        {
            Some(self.array(prefix, rest, keys, depth)?)
        } else {
            None
        };
        if object.is_none()
            && array.is_none()
            && let Some(literals) = scalar_literals(keys, &types)
        {
            return Some(literals);
        }
        if types.is_empty() {
            return Some(match (object, array) {
                (None, None) => Ty::Any,
                (object, array) => Ty::Conditional {
                    object: object.map(Box::new),
                    array: array.map(Box::new),
                },
            });
        }
        Some(explicit_type(types, object, array, keys))
    }

    fn object(
        &mut self,
        properties: Option<&'a Map<String, Value>>,
        required: Option<&'a Vec<Value>>,
        extras: Option<&'a Value>,
        depth: usize,
    ) -> Option<Ty<'a>> {
        let mut required = required
            .into_iter()
            .flatten()
            .map(Value::as_str)
            .collect::<Option<BTreeSet<_>>>()?;
        let mut fields = Vec::new();
        for (name, value) in properties.into_iter().flatten() {
            let optional = !required.remove(name.as_str());
            let mut ty = self.node(value, depth + 1)?;
            if optional
                && value.get("$ref").is_none()
                && value
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t != "null")
                && let Ty::Meta(base, mut meta) = ty
            {
                meta.default = meta.default.filter(|v| !v.is_null());
                ty = base.with(*meta);
            }
            fields.push(Field { name, optional, ty });
        }
        fields.sort_by_key(|field| field.optional);
        let extra = match extras {
            None | Some(Value::Bool(true)) => None,
            Some(schema) => Some(Box::new(self.node(schema, depth + 1)?)),
        };
        match extra {
            Some(extra)
                if fields.is_empty() && required.is_empty() && !matches!(*extra, Ty::Never) =>
            {
                Some(Ty::Map(extra))
            }
            extra => Some(Ty::Object(Object {
                fields,
                extra,
                required_only: required.into_iter().collect(),
            })),
        }
    }

    fn array(
        &mut self,
        prefix: Option<&'a Value>,
        rest: Option<&'a Value>,
        keys: &mut Keys<'a>,
        depth: usize,
    ) -> Option<Ty<'a>> {
        let tail = match rest {
            Some(tail) if tail.is_object() || tail.is_boolean() => self.node(tail, depth + 1)?,
            Some(_) => return None,
            None => Ty::Any,
        };
        if let Some(prefix) = prefix {
            let prefix = prefix.as_array()?;
            let terms = prefix
                .iter()
                .map(|part| self.node(part, depth + 1))
                .collect::<Option<Vec<_>>>()?;
            let len = u64::try_from(terms.len()).ok()?;
            let min = match keys.get("minItems") {
                None => Some(0),
                Some(value) => value.as_u64(),
            };
            let max = match keys.get("maxItems") {
                None => Some(u64::MAX),
                Some(value) => value.as_u64(),
            };
            if !keys.contains_key("contains")
                && min == Some(len)
                && (matches!(tail, Ty::Never) && max.is_some_and(|m| m >= len) || max == Some(len))
            {
                keys.remove("minItems");
                keys.remove("maxItems");
                return Some(Ty::Tuple(terms));
            }
            Some(Ty::Positional(terms, Box::new(tail)))
        } else {
            Some(Ty::List(Box::new(tail)))
        }
    }
}

fn explicit_type<'a>(
    types: Vec<Primitive>,
    mut object: Option<Ty<'a>>,
    mut array: Option<Ty<'a>>,
    keys: &mut Keys<'a>,
) -> Ty<'a> {
    let facets = if types.len() > 1 {
        take_facets(keys, TYPE_FACETS)
    } else {
        Vec::new()
    };
    let mut seen = Vec::new();
    let branches = types.into_iter().filter_map(|kind| {
        if seen.contains(&kind) {
            return None;
        }
        seen.push(kind);
        let ty = match kind {
            Primitive::Null => Ty::Atom(Atom::Null),
            Primitive::Boolean => Ty::Atom(Atom::Bool),
            Primitive::Integer => Ty::Atom(Atom::Int),
            Primitive::Number => Ty::union(vec![Ty::Atom(Atom::Int), Ty::Atom(Atom::Float)]),
            Primitive::String => Ty::Atom(Atom::Str),
            Primitive::Array => array.take().unwrap_or(Ty::Atom(Atom::List)),
            Primitive::Object => object
                .take()
                .unwrap_or_else(|| Ty::Object(Object::default())),
        };
        Some(
            ty.with(Meta {
                facets: facets
                    .iter()
                    .copied()
                    .filter(|(key, _)| applies(key, kind))
                    .collect(),
                ..Meta::default()
            }),
        )
    });
    Ty::union(branches.collect())
}

fn retain_evaluation_rules<'a>(keys: &mut Keys<'a>) -> Keys<'a> {
    let mut retained = Keys::new();
    for (unevaluated, replacement, blockers, coupled) in EVALUATION_GROUPS {
        if !keys.contains_key(unevaluated) {
            continue;
        }
        // Adjacent properties and prefixItems are already excluded by the replacement keyword.
        if blockers.iter().all(|key| !keys.contains_key(key))
            && APPLICATORS
                .iter()
                .all(|(key, _)| !keys.contains_key(key) && !retained.contains_key(key))
            && !["if", "then", "else", "dependentSchemas", "$dynamicRef"]
                .iter()
                .any(|key| keys.contains_key(key))
        {
            if let Some(rule) = keys.remove(unevaluated) {
                keys.insert(replacement, rule);
            }
        } else {
            for key in coupled
                .iter()
                .copied()
                .chain(APPLICATORS.map(|(key, _)| key))
            {
                if let Some(value) = keys.remove(key) {
                    retained.insert(key, value);
                }
            }
        }
    }
    retained
}

fn scalar_literals<'a>(keys: &mut Keys<'a>, types: &[Primitive]) -> Option<Ty<'a>> {
    let (key, values) = if let Some(&value) = keys.get("const") {
        ("const", std::slice::from_ref(value))
    } else {
        ("enum", keys.get("enum")?.as_array()?.as_slice())
    };
    if values.is_empty() || values.iter().any(|v| v.is_object() || v.is_array()) {
        return None;
    }
    let matches = values
        .iter()
        .filter(|value| types.is_empty() || types.iter().any(|kind| kind.accepts(value)))
        .map(Ty::Lit)
        .collect();
    keys.remove(key);
    Some(Ty::union(matches))
}

fn map_has_ref(node: &Map<String, Value>) -> bool {
    node.iter().any(|(key, value)| keyword_has_ref(key, value))
}

fn keyword_has_ref(key: &str, value: &Value) -> bool {
    if is_reference(key) {
        return true;
    }
    let mut found = false;
    if children(key, value, |child| found |= map_has_ref(child)) {
        return found;
    }
    !matches!(
        key,
        "const" | "enum" | "default" | "examples" | "dependentRequired"
    ) && contains_ref(value)
}

fn contains_ref(value: &Value) -> bool {
    match value {
        Value::Object(node) => node
            .iter()
            .any(|(key, value)| is_reference(key) || contains_ref(value)),
        Value::Array(items) => items.iter().any(contains_ref),
        _ => false,
    }
}

fn is_reference(key: &str) -> bool {
    matches!(key, "$ref" | "$dynamicRef" | "$recursiveRef")
}

fn take_facets<'a>(keys: &mut Keys<'a>, facets: &[&'a str]) -> Vec<(&'a str, &'a Value)> {
    facets
        .iter()
        .filter_map(|&key| keys.remove(key).map(|value| (key, value)))
        .collect()
}

fn applies(key: &str, kind: Primitive) -> bool {
    match key {
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
            matches!(kind, Primitive::Number | Primitive::Integer)
        }
        "minLength" | "maxLength" | "pattern" => kind == Primitive::String,
        "minItems" | "maxItems" | "uniqueItems" => kind == Primitive::Array,
        "minProperties" | "maxProperties" => kind == Primitive::Object,
        _ => true,
    }
}

fn extract_meta(mut keys: Keys<'_>) -> Option<Meta<'_>> {
    keys.remove("title");
    keys.remove("$comment");
    let description = keys
        .remove("description")
        .and_then(Value::as_str)
        .map(|s| s.trim_end_matches(['\r', '\n']))
        .filter(|s| !s.is_empty());
    let default = keys.remove("default");
    let mut facets = take_facets(&mut keys, TYPE_FACETS);
    facets.extend(take_facets(
        &mut keys,
        &["format", "examples", "deprecated", "readOnly", "writeOnly"],
    ));
    if keys
        .get("dependentRequired")
        .is_some_and(|value| empty_object(value))
    {
        keys.remove("dependentRequired");
    }
    if keys
        .iter()
        .any(|(&key, &value)| keyword_has_ref(key, value))
    {
        return None;
    }
    Some(Meta {
        facets,
        description,
        default,
        rules: keys,
    })
}
