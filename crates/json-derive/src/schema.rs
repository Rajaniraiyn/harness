use quote::quote;
use syn::{DeriveInput, GenericArgument, PathArguments, Type};

use crate::Tokens;
use crate::attr::{Item, err, item, literal};

pub(crate) fn derive(input: &DeriveInput) -> Tokens {
    // Pieces of the text; the fields' own schemas go in between.
    let mut parts = Vec::new();
    match item(input)? {
        Item::Struct { tag: None, fields } => {
            let mut lit = String::from("\"type\":\"object\",\"properties\":{");
            for (i, f) in fields.iter().enumerate() {
                if i > 0 {
                    lit.push(',');
                }
                put!(lit, "{}:{{", literal(&f.name));
                if !f.doc.is_empty() {
                    put!(lit, "\"description\":{},", literal(&f.doc));
                }
                let (ty, close) = match vec_item(f.ty) {
                    Some(item) => {
                        lit.push_str("\"type\":\"array\",\"items\":{");
                        (item, "}}")
                    }
                    None => (f.ty, "}"),
                };
                parts.push(quote! { #lit });
                parts.push(quote! { <#ty as ::json::Schema>::BODY });
                close.clone_into(&mut lit);
            }
            let required: Vec<_> = fields
                .iter()
                .filter(|f| !f.default && f.inner().is_none())
                .map(|f| literal(&f.name))
                .collect();
            put!(
                lit,
                "}},\"required\":[{}],\"additionalProperties\":false",
                required.join(",")
            );
            parts.push(quote! { #lit });
        }
        Item::Words(variants) => {
            let words: Vec<_> = variants
                .iter()
                .filter(|v| !v.other)
                .map(|v| literal(&v.name))
                .collect();
            let mut lit = format!("\"type\":\"string\",\"enum\":[{}]", words.join(","));
            let docs: Vec<_> = variants
                .iter()
                .filter(|v| !v.doc.is_empty())
                .map(|v| format!("{}: {}", v.name, v.doc))
                .collect();
            if !docs.is_empty() {
                put!(lit, ",\"$comment\":{}", literal(&docs.join(" ")));
            }
            parts.push(quote! { #lit });
        }
        _ => {
            return Err(err(
                &input.ident,
                "a schema needs a plain struct or a list of words",
            ));
        }
    }
    let ident = &input.ident;
    Ok(quote! {
        #[automatically_derived]
        impl ::json::Schema for #ident {
            const SCHEMA: &'static str = {
                const PARTS: &[&str] = &["{", #(#parts,)* "}"];
                const TEXT: [u8; ::json::__len(PARTS)] = ::json::__concat(PARTS);
                match ::core::str::from_utf8(&TEXT) {
                    ::core::result::Result::Ok(s) => s,
                    ::core::result::Result::Err(_) => ::core::panic!("schemas are UTF-8"),
                }
            };
            const BODY: &'static str = {
                let (_, s) = Self::SCHEMA.split_at(1);
                s.split_at(s.len() - 1).0
            };
        }
    })
}

/// `T` of a `Vec<T>`.
fn vec_item(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = ty else { return None };
    let last = p.path.segments.last().filter(|s| s.ident == "Vec")?;
    match &last.arguments {
        PathArguments::AngleBracketed(a) => match a.args.first()? {
            GenericArgument::Type(t) => Some(t),
            _ => None,
        },
        _ => None,
    }
}
