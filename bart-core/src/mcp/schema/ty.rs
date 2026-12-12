use std::fmt::Write as _;

use serde_json::Value;

use super::{Dialect, Keys};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Atom {
    Null,
    Bool,
    Int,
    Float,
    Str,
    List,
}

impl Atom {
    fn text(self) -> &'static str {
        match self {
            Self::Null => "None",
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::Str => "str",
            Self::List => "list",
        }
    }
}

#[derive(PartialEq)]
pub(super) enum Ty<'a> {
    Any,
    Never,
    Atom(Atom),
    Lit(&'a Value),
    Ref(Reference<'a>),
    Object(Object<'a>),
    Map(Box<Self>),
    List(Box<Self>),
    Tuple(Vec<Self>),
    Positional(Vec<Self>, Box<Self>),
    Conditional {
        object: Option<Box<Self>>,
        array: Option<Box<Self>>,
    },
    Not(Box<Self>),
    OneOf(Vec<Self>),
    Union(Vec<Self>),
    Intersection(Vec<Self>),
    Meta(Box<Self>, Box<Meta<'a>>),
    Raw(&'a Value),
}

#[derive(Clone, PartialEq)]
pub(super) struct Reference<'a> {
    pub path: &'a str,
    pub alias: Option<&'a str>,
}

#[derive(Default, PartialEq)]
pub(super) struct Object<'a> {
    pub fields: Vec<Field<'a>>,
    pub extra: Option<Box<Ty<'a>>>,
    pub required_only: Vec<&'a str>,
}

#[derive(PartialEq)]
pub(super) struct Field<'a> {
    pub name: &'a str,
    pub optional: bool,
    pub ty: Ty<'a>,
}

#[derive(Default, PartialEq)]
pub(super) struct Meta<'a> {
    pub facets: Vec<(&'a str, &'a Value)>,
    pub description: Option<&'a str>,
    pub default: Option<&'a Value>,
    pub rules: Keys<'a>,
}

impl<'a> Ty<'a> {
    pub(super) fn with(self, meta: Meta<'a>) -> Self {
        if meta.facets.is_empty()
            && meta.description.is_none()
            && meta.default.is_none()
            && meta.rules.is_empty()
        {
            self
        } else {
            Self::Meta(Box::new(self), Box::new(meta))
        }
    }

    pub(super) fn union(terms: Vec<Self>) -> Self {
        Self::combine(terms, true)
    }

    pub(super) fn intersection(terms: Vec<Self>) -> Self {
        Self::combine(terms, false)
    }

    fn combine(terms: Vec<Self>, union: bool) -> Self {
        let mut out = Vec::new();
        for term in terms {
            let parts = match term {
                Self::Union(parts) if union => parts,
                Self::Intersection(parts) if !union => parts,
                Self::Never if union => continue,
                Self::Any if !union => continue,
                term => {
                    if out.len() >= 64 || !out.contains(&term) {
                        out.push(term);
                    }
                    continue;
                }
            };
            for part in parts {
                if out.len() >= 64 || !out.contains(&part) {
                    out.push(part);
                }
            }
        }
        // Do not discard defaults, descriptions, or source rules on other branches.
        let absorbs = |ty: &Self| {
            if union {
                matches!(ty, Self::Any)
            } else {
                matches!(ty, Self::Never)
            }
        };
        if out
            .iter()
            .all(|t| matches!(t, Self::Any | Self::Never | Self::Atom(_) | Self::Lit(_)))
            && let Some(i) = out.iter().position(absorbs)
        {
            return out.swap_remove(i);
        }
        if out.len() < 2 {
            out.pop()
                .unwrap_or(if union { Self::Never } else { Self::Any })
        } else if union {
            Self::Union(out)
        } else {
            Self::Intersection(out)
        }
    }

    fn precedence(&self) -> Prec {
        match self {
            Self::Meta(_, meta) if meta.default.is_some() => Prec::Default,
            Self::Union(_) => Prec::Union,
            Self::Intersection(_) => Prec::Intersection,
            _ => Prec::Atom,
        }
    }
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Prec {
    Default,
    Union,
    Intersection,
    Atom,
}

pub(super) fn summary(ty: &Ty<'_>, dialect: Dialect) -> Option<String> {
    let text = Printer {
        dialect,
        descriptions: false,
    }
    .inline(ty);
    (text.len() <= 200 && !text.contains('\n')).then_some(text)
}

pub(super) fn render_args(
    ty: &Ty<'_>,
    definitions: &[(Reference<'_>, Ty<'_>)],
    dialect: Dialect,
    rules: &mut String,
) -> (String, String) {
    Printer {
        dialect,
        descriptions: true,
    }
    .render_args(ty, definitions, rules)
}

pub(super) fn render_return(
    ty: &Ty<'_>,
    definitions: &[(Reference<'_>, Ty<'_>)],
    dialect: Dialect,
    rules: &mut String,
) -> (String, String) {
    Printer {
        dialect,
        descriptions: true,
    }
    .render_return(ty, definitions, rules)
}

fn parts<'a, 'b>(ty: &'b Ty<'a>) -> (&'b Ty<'a>, Option<&'b Meta<'a>>) {
    if let Ty::Meta(base, meta) = ty {
        (base, Some(meta))
    } else {
        (ty, None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Inline,
    Root,
    Field,
}

#[derive(Clone, Copy)]
struct Printer {
    dialect: Dialect,
    descriptions: bool,
}

impl Printer {
    fn render_args(
        self,
        ty: &Ty<'_>,
        definitions: &[(Reference<'_>, Ty<'_>)],
        rules: &mut String,
    ) -> (String, String) {
        let (base, meta) = parts(ty);
        let mut tail = String::new();
        let head = if let Ty::Object(object) = base
            && !object.fields.is_empty()
        {
            let has_descriptions = object
                .fields
                .iter()
                .any(|field| parts(&field.ty).1.is_some_and(|m| m.description.is_some()));
            let inline = (!has_descriptions).then(|| {
                format!(
                    "{{{}}}",
                    joined(&object.fields, ", ", |field| self.field(field, false))
                )
            });
            let head = match inline {
                Some(line) if line.len() <= 140 && !line.contains('\n') => line,
                _ => format!(
                    "{{\n  {}\n}}",
                    joined(&object.fields, "\n  ", |field| self.field(field, true))
                ),
            };
            if let Some(extra) = &object.extra {
                let _ = write!(tail, "\nextra args: {}", self.extra(extra));
            }
            if !object.required_only.is_empty() {
                let _ = write!(tail, "\nrequired keys: {}", compact(&object.required_only));
            }
            if let Some(meta) = meta {
                let notes = self.notes(meta, Layout::Root);
                if !notes.is_empty() {
                    let _ = write!(tail, "\nargs annotations: ({})", notes.join(", "));
                }
                if let Some(default) = meta.default {
                    let _ = write!(tail, "\nargs default: {}", literal(default));
                }
            }
            head
        } else {
            self.ty(ty, Prec::Default, Layout::Root)
        };
        self.write_defs(&mut tail, definitions);
        if let Some(meta) = meta
            && !meta.rules.is_empty()
        {
            let _ = write!(rules, "\n{}: {}", self.rules_label(), compact(&meta.rules));
        }
        (head, tail)
    }

    fn render_return(
        self,
        ty: &Ty<'_>,
        definitions: &[(Reference<'_>, Ty<'_>)],
        rules: &mut String,
    ) -> (String, String) {
        let (_, meta) = parts(ty);
        let head = self.ty(ty, Prec::Default, Layout::Root);
        let mut defs = String::new();
        self.write_defs(&mut defs, definitions);
        if let Some(meta) = meta
            && !meta.rules.is_empty()
        {
            let _ = write!(
                rules,
                "\nreturn {}: {}",
                self.rules_label(),
                compact(&meta.rules)
            );
        }
        (head, defs)
    }

    fn write_defs(self, out: &mut String, definitions: &[(Reference<'_>, Ty<'_>)]) {
        for (reference, ty) in definitions {
            let name = reference.alias.map_or_else(
                || format!("defs {}:", compact(&reference.path)),
                |alias| format!("type {alias} ="),
            );
            let _ = write!(out, "\n{name} {}", self.inline(ty));
        }
    }

    fn inline(self, ty: &Ty<'_>) -> String {
        self.ty(ty, Prec::Default, Layout::Inline)
    }

    fn ty(self, ty: &Ty<'_>, min: Prec, layout: Layout) -> String {
        let (base, meta) = parts(ty);
        let mut notes = meta.map_or_else(Vec::new, |meta| self.notes(meta, layout));
        let default = meta.and_then(|m| m.default);
        let spaced = matches!(
            base,
            Ty::Object(_) | Ty::Positional(..) | Ty::Not(_) | Ty::Meta(..)
        ) || base.precedence() <= Prec::Intersection;
        let mut text = match base {
            Ty::Object(object) => {
                if let Some(extra) = &object.extra
                    && (self.descriptions || !matches!(extra.as_ref(), Ty::Never))
                {
                    notes.insert(0, format!("extra keys: {}", self.extra(extra)));
                }
                if !object.required_only.is_empty() {
                    notes.insert(
                        0,
                        format!("required keys: {}", compact(&object.required_only)),
                    );
                }
                format!(
                    "{{{}}}",
                    joined(&object.fields, ", ", |field| self.field(field, false))
                )
            }
            Ty::Conditional { object, array } => {
                for (kind, ty) in [("array", array), ("object", object)] {
                    if let Some(ty) = ty {
                        notes.insert(0, format!("if {kind}: {}", self.inline(ty)));
                    }
                }
                "Any".into()
            }
            Ty::Any => "Any".into(),
            Ty::Never => "Never".into(),
            Ty::Atom(kind) => kind.text().into(),
            Ty::Lit(value) => literal(value),
            Ty::Ref(r) => r
                .alias
                .map_or_else(|| format!("Ref[{}]", compact(&r.path)), str::to_owned),
            Ty::Map(ty) => format!("dict[str, {}]", self.inline(ty)),
            Ty::List(ty) => format!("list[{}]", self.inline(ty)),
            Ty::Tuple(items) if items.is_empty() => "tuple[()]".into(),
            Ty::Tuple(items) => format!("tuple[{}]", joined(items, ", ", |ty| self.inline(ty))),
            Ty::Positional(items, tail) => format!(
                "list(prefix=[{}], rest={})",
                joined(items, ", ", |ty| self.inline(ty)),
                self.inline(tail)
            ),
            Ty::Not(inner) => format!("not ({})", self.inline(inner)),
            Ty::OneOf(branches) => {
                format!("OneOf[{}]", joined(branches, ", ", |ty| self.inline(ty)))
            }
            Ty::Union(terms) => {
                let sep = if terms.iter().all(|t| matches!(t, Ty::Lit(_))) {
                    "|"
                } else {
                    " | "
                };
                joined(terms, sep, |ty| self.ty(ty, Prec::Union, Layout::Inline))
            }
            Ty::Intersection(terms) => joined(terms, " & ", |ty| {
                self.ty(ty, Prec::Intersection, Layout::Inline)
            }),
            Ty::Raw(value) => {
                let name = if self.dialect == Dialect::Draft7 {
                    "Schema (draft-07)"
                } else {
                    "Schema"
                };
                format!("{name}[{value}]")
            }
            Ty::Meta(..) => format!("({})", self.inline(base)),
        };
        if base.precedence() <= Prec::Intersection && (!notes.is_empty() || default.is_some()) {
            text = format!("({text})");
        }
        if !notes.is_empty() {
            let sep = if spaced { " " } else { "" };
            let _ = write!(text, "{sep}({})", notes.join(", "));
        }
        if let Some(default) = default {
            let sep = if spaced || !notes.is_empty() {
                " = "
            } else {
                "="
            };
            let _ = write!(text, "{sep}{}", literal(default));
        }
        if ty.precedence() < min {
            text = format!("({text})");
        }
        if self.descriptions
            && layout == Layout::Field
            && let Some(description) = meta.and_then(|m| m.description)
        {
            let _ = write!(
                text,
                " # {}",
                description.replace('\r', "\\r").replace('\n', "\\n")
            );
        }
        text
    }

    fn field(self, field: &Field<'_>, comment: bool) -> String {
        let name = if identifier(field.name) {
            field.name.into()
        } else {
            compact(&field.name)
        };
        let suffix = if field.optional { "?" } else { "" };
        let layout = if comment {
            Layout::Field
        } else {
            Layout::Inline
        };
        format!(
            "{name}{suffix}: {}",
            self.ty(&field.ty, Prec::Default, layout)
        )
    }

    fn extra(self, ty: &Ty<'_>) -> String {
        if matches!(ty, Ty::Never) {
            "forbidden".into()
        } else {
            self.inline(ty)
        }
    }

    fn rules_label(self) -> &'static str {
        if self.dialect == Dialect::Draft7 {
            "rules (draft-07)"
        } else {
            "rules"
        }
    }

    fn notes(self, meta: &Meta<'_>, layout: Layout) -> Vec<String> {
        let mut notes = facet_notes(&meta.facets);
        if self.descriptions
            && layout != Layout::Field
            && let Some(description) = meta.description
        {
            notes.push(format!("description={}", compact(&description)));
        }
        if layout != Layout::Root && !meta.rules.is_empty() {
            notes.push(format!("{}: {}", self.rules_label(), compact(&meta.rules)));
        }
        notes
    }
}

fn joined<T>(items: &[T], separator: &str, format: impl FnMut(&T) -> String) -> String {
    items.iter().map(format).collect::<Vec<_>>().join(separator)
}

fn facet_notes(facets: &[(&str, &Value)]) -> Vec<String> {
    let mut facets: Keys<'_> = facets.iter().copied().collect();
    let mut notes = Vec::new();
    for (lo, hi, prefix) in [
        ("minimum", "maximum", ""),
        ("minLength", "maxLength", "len="),
        ("minItems", "maxItems", "items="),
        ("minProperties", "maxProperties", "keys="),
    ] {
        if let (Some(&lo_val), Some(&hi_val)) = (facets.get(lo), facets.get(hi))
            && lo_val.is_number()
            && hi_val.is_number()
        {
            notes.push(format!("{prefix}{lo_val}..={hi_val}"));
            facets.remove(lo);
            facets.remove(hi);
        }
    }
    notes.extend(facets.into_iter().map(|(key, val)| match key {
        "minimum" if val.is_number() => format!(">={val}"),
        "maximum" if val.is_number() => format!("<={val}"),
        "exclusiveMinimum" if val.is_number() => format!(">{val}"),
        "exclusiveMaximum" if val.is_number() => format!("<{val}"),
        "format"
            if val.as_str().is_some_and(|s| {
                !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }) =>
        {
            format!("format={}", val.as_str().unwrap_or_default())
        }
        _ => format!("{key}={}", literal(val)),
    }));
    notes
}

fn literal(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Array(array) => format!("[{}]", joined(array, ",", literal)),
        Value::Object(object) => format!(
            "{{{}}}",
            object
                .iter()
                .map(|(key, value)| format!("{}:{}", compact(key), literal(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        _ => value.to_string(),
    }
}

pub(super) fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub(super) fn compact(data: &impl serde::Serialize) -> String {
    serde_json::to_string(data).expect("JSON values serialize")
}
