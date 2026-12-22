use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{DeriveInput, parse_quote};

use crate::Tokens;
use crate::attr::{Field, Item, Shape, err, item, literal};

pub(crate) fn derive(input: &DeriveInput) -> Tokens {
    let body = match item(input)? {
        Item::Struct { tag, fields } => {
            let names = fields.iter().map(|f| f.ident);
            let write = object(tag, &fields);
            quote! { let Self { #(#names),* } = self; #write }
        }
        Item::Words(variants) => {
            let arms = variants.iter().map(|v| {
                let ident = v.ident;
                if v.unit {
                    let text = literal(&v.name);
                    quote! { Self::#ident => w.raw(#text) }
                } else {
                    quote! { Self::#ident(other) => ::json::Encode::encode(other, w) }
                }
            });
            quote! { match self { #(#arms),* } }
        }
        Item::Tagged { tag, variants } => {
            let mut arms = Vec::new();
            for v in &variants {
                let ident = v.ident;
                arms.push(match &v.shape {
                    Shape::Newtype if v.other => {
                        quote! { Self::#ident(other) => ::json::Encode::encode(other, w) }
                    }
                    Shape::Newtype => {
                        return Err(err(ident, "write the fields out to encode this variant"));
                    }
                    Shape::Fields(fields) => {
                        let names = fields.iter().map(|f| f.ident);
                        let write = object(Some((tag.clone(), v.name.clone())), fields);
                        quote! { Self::#ident { #(#names),* } => { #write } }
                    }
                });
            }
            quote! { match self { #(#arms),* } }
        }
    };
    let ident = &input.ident;
    let mut generics = input.generics.clone();
    for p in generics.type_params_mut() {
        p.bounds.push(parse_quote!(::json::Encode));
    }
    let (imp, ty, wh) = generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #imp ::json::Encode for #ident #ty #wh {
            fn encode(&self, w: &mut ::json::Writer) { #body }
        }
    })
}

/// Writes an object of the bindings in scope. Everything known now goes into
/// as few literals as possible.
fn object(tag: Option<(String, String)>, fields: &[Field<'_>]) -> TokenStream {
    // The literal text not written yet, and whether a member certainly
    // precedes what comes next (`None`: only known at run time).
    let mut lit = String::from("{");
    let mut before = Some(false);
    let mut out = vec![quote! { w.comma(); }];
    if let Some((key, value)) = tag {
        put!(lit, "{}:{}", literal(&key), literal(&value));
        before = Some(true);
    }
    for f in fields {
        let (ident, key) = (f.ident, format!("{}:", literal(&f.name)));
        if f.inner().is_some() {
            if !lit.is_empty() {
                out.push(quote! { w.lit(#lit); });
                lit.clear();
            }
            let key = if before == Some(true) {
                format!(",{key}")
            } else {
                key
            };
            let comma = before.is_none().then(|| quote! { w.comma(); });
            let value = format_ident!("value");
            out.push(quote! {
                if let ::core::option::Option::Some(#value) = #ident {
                    #comma
                    w.lit(#key);
                    ::json::Encode::encode(#value, w);
                }
            });
            if before == Some(false) {
                before = None;
            }
            continue;
        }
        match before {
            Some(true) => lit.push(','),
            Some(false) => {}
            None => out.push(quote! { w.comma(); }),
        }
        lit.push_str(&key);
        out.push(quote! { w.lit(#lit); ::json::Encode::encode(#ident, w); });
        lit.clear();
        before = Some(true);
    }
    lit.push('}');
    out.push(quote! { w.lit(#lit); });
    quote! { #(#out)* }
}
