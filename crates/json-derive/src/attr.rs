//! What the attributes and the item say, checked.

use syn::spanned::Spanned as _;
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, ExprLit, Fields, GenericArgument, Ident, Lit,
    LitStr, Meta, PathArguments, Result, Type,
};

/// `#[json(…)]` on an item, a variant or a field.
#[derive(Default)]
pub(crate) struct Attr {
    pub(crate) name: Option<String>,
    pub(crate) tag: Option<String>,
    pub(crate) default: bool,
    pub(crate) other: bool,
}

impl Attr {
    /// Read them; only the `known` ones mean something where they are.
    fn read(attrs: &[Attribute], known: [&str; 2]) -> Result<Self> {
        let mut out = Self::default();
        for a in attrs.iter().filter(|a| a.path().is_ident("json")) {
            a.parse_nested_meta(|m| {
                let text = |m: &syn::meta::ParseNestedMeta<'_>| -> Result<String> {
                    Ok(m.value()?.parse::<LitStr>()?.value())
                };
                if !known.iter().any(|k| m.path.is_ident(k)) {
                    let [a, b] = known;
                    return Err(m.error(format!("expected `{a}` or `{b}` here")));
                }
                if m.path.is_ident("name") {
                    out.name = Some(text(&m)?);
                } else if m.path.is_ident("tag") {
                    out.tag = Some(text(&m)?);
                } else if m.path.is_ident("default") {
                    out.default = true;
                } else {
                    out.other = true;
                }
                Ok(())
            })?;
        }
        Ok(out)
    }
}

pub(crate) struct Field<'a> {
    pub(crate) ident: &'a Ident,
    pub(crate) ty: &'a Type,
    /// Its key.
    pub(crate) name: String,
    pub(crate) default: bool,
    pub(crate) doc: String,
}

impl Field<'_> {
    /// The `T` of an `Option<T>`: left out when `None`, `None` when left out.
    pub(crate) fn inner(&self) -> Option<&Type> {
        let Type::Path(p) = self.ty else {
            return None;
        };
        let last = p.path.segments.last().filter(|s| s.ident == "Option")?;
        match &last.arguments {
            PathArguments::AngleBracketed(a) => match a.args.first() {
                Some(GenericArgument::Type(ty)) => Some(ty),
                _ => None,
            },
            _ => None,
        }
    }
}

pub(crate) enum Shape<'a> {
    /// `{ … }` fields; none for a unit variant.
    Fields(Vec<Field<'a>>),
    /// `Variant(Inner)`.
    Newtype,
}

pub(crate) struct Variant<'a> {
    pub(crate) ident: &'a Ident,
    pub(crate) name: String,
    pub(crate) other: bool,
    pub(crate) unit: bool,
    pub(crate) shape: Shape<'a>,
    pub(crate) doc: String,
}

pub(crate) enum Item<'a> {
    /// An object, with a constant tag member if `(key, value)` is given.
    Struct {
        tag: Option<(String, String)>,
        fields: Vec<Field<'a>>,
    },
    /// Objects told apart by the member `tag`.
    Tagged {
        tag: String,
        variants: Vec<Variant<'a>>,
    },
    /// One of some strings.
    Words(Vec<Variant<'a>>),
}

pub(crate) fn item(input: &DeriveInput) -> Result<Item<'_>> {
    let attr = Attr::read(&input.attrs, ["name", "tag"])?;
    match &input.data {
        Data::Struct(s) => {
            let tag = match (attr.tag, attr.name) {
                (Some(tag), Some(name)) => Some((tag, name)),
                (None, None) => None,
                _ => {
                    return Err(err(
                        input,
                        "a struct needs both `tag` and `name`, or neither",
                    ));
                }
            };
            match shape(&s.fields)? {
                Shape::Fields(fields) => Ok(Item::Struct { tag, fields }),
                Shape::Newtype => Err(err(input, "tuple structs are not supported")),
            }
        }
        Data::Enum(e) => {
            let variants = e
                .variants
                .iter()
                .map(|v| {
                    let a = Attr::read(&v.attrs, ["name", "other"])?;
                    Ok(Variant {
                        ident: &v.ident,
                        name: a.name.unwrap_or_else(|| snake(&v.ident.to_string())),
                        other: a.other,
                        unit: matches!(v.fields, Fields::Unit),
                        shape: shape(&v.fields)?,
                        doc: doc(&v.attrs),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            if let Some(tag) = attr.tag {
                return Ok(Item::Tagged { tag, variants });
            }
            if variants.iter().all(|v| v.unit || v.other) {
                return Ok(Item::Words(variants));
            }
            Err(err(
                input,
                "an enum with fields needs `#[json(tag = \"…\")]`",
            ))
        }
        Data::Union(_) => Err(err(input, "unions are not supported")),
    }
}

fn shape(fields: &Fields) -> Result<Shape<'_>> {
    Ok(match fields {
        Fields::Unit => Shape::Fields(Vec::new()),
        Fields::Unnamed(f) if f.unnamed.len() == 1 => Shape::Newtype,
        Fields::Unnamed(f) => return Err(err(f, "only one unnamed field is supported")),
        Fields::Named(f) => Shape::Fields(
            f.named
                .iter()
                .filter_map(|f| Some((f, f.ident.as_ref()?)))
                .map(|(f, ident)| {
                    let a = Attr::read(&f.attrs, ["name", "default"])?;
                    let plain = ident.to_string();
                    Ok(Field {
                        ident,
                        ty: &f.ty,
                        name: a
                            .name
                            .unwrap_or_else(|| plain.trim_start_matches("r#").to_owned()),
                        default: a.default,
                        doc: doc(&f.attrs),
                    })
                })
                .collect::<Result<_>>()?,
        ),
    })
}

pub(crate) fn err(at: &impl quote::ToTokens, what: &str) -> Error {
    Error::new(at.span(), what)
}

/// The doc comment, its lines joined.
fn doc(attrs: &[Attribute]) -> String {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .filter_map(|a| match &a.meta {
            Meta::NameValue(nv) => match &nv.value {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                }) => Some(s.value().trim().to_owned()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    lines.join(" ").trim().to_owned()
}

/// `MessageStart` → `message_start`.
fn snake(ident: &str) -> String {
    let mut out = String::new();
    for (i, c) in ident.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// `s` as a JSON string literal.
pub(crate) fn literal(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => put!(out, "\\u{:04x}", u32::from(c)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
