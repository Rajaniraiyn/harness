use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{DeriveInput, GenericParam, Lifetime, LifetimeParam, parse_quote};

use crate::Tokens;
use crate::attr::{Field, Item, Shape, Variant, item};

pub(crate) fn derive(input: &DeriveInput) -> Tokens {
    let mut generics = input.generics.clone();
    let life = generics.lifetimes().next().map(|l| l.lifetime.clone());
    let life = life.unwrap_or_else(|| {
        let life = Lifetime::new("'json", Span::call_site());
        let param = GenericParam::Lifetime(LifetimeParam::new(life.clone()));
        generics.params.insert(0, param);
        life
    });
    for p in generics.type_params_mut() {
        p.bounds.push(parse_quote!(::json::Decode<#life>));
    }
    let body = match item(input)? {
        Item::Struct { fields, .. } => {
            let (names, count) = (names(&fields), fields.len());
            let build = build(&quote!(Self), &fields);
            quote! {
                let mut places = [0_usize; #count];
                r.object(&#names, &mut places)?;
                #build
            }
        }
        Item::Words(variants) => {
            let arms = variants.iter().filter(|v| !v.other).map(|v| {
                let (ident, name) = (v.ident, &v.name);
                quote! { #name => Self::#ident }
            });
            let rest = match variants.iter().find(|v| v.other) {
                Some(Variant {
                    ident, unit: true, ..
                }) => quote! { Self::#ident },
                Some(Variant { ident, .. }) => {
                    quote! { Self::#ident(::core::convert::From::from(word)) }
                }
                None => {
                    let known: Vec<_> = variants.iter().map(|v| &*v.name).collect();
                    let what = format!("expected one of: {}", known.join(", "));
                    quote! { return r.fail(#what) }
                }
            };
            quote! {
                let word = r.string()?;
                ::core::result::Result::Ok(match &*word { #(#arms,)* _ => #rest })
            }
        }
        Item::Tagged { tag, variants } => tagged(&tag, &variants),
    };
    let ident = &input.ident;
    let (imp, _, wh) = generics.split_for_impl();
    let (_, ty, _) = input.generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #imp ::json::Decode<#life> for #ident #ty #wh {
            fn decode(
                r: &mut ::json::Reader<#life>,
            ) -> ::core::result::Result<Self, ::json::Error> { #body }
        }
    })
}

/// What members each variant has is data, for one call that finds them.
fn tagged(tag: &str, variants: &[Variant<'_>]) -> TokenStream {
    let mut most = 0;
    let (mut known, mut arms) = (Vec::new(), Vec::new());
    for (i, v) in variants.iter().filter(|v| !v.other).enumerate() {
        let (ident, name) = (v.ident, &v.name);
        let (names, make) = match &v.shape {
            Shape::Newtype => (quote!([]), newtype(v)),
            Shape::Fields(fields) => {
                most = most.max(fields.len());
                (names(fields), build(&quote!(Self::#ident), fields))
            }
        };
        known.push(quote! { (#name, &#names) });
        arms.push(quote! { ::core::option::Option::Some(#i) => #make });
    }
    let rest = match variants.iter().find(|v| v.other) {
        Some(v) if v.unit => {
            let ident = v.ident;
            quote! { { *r = start; r.skip()?; ::core::result::Result::Ok(Self::#ident) } }
        }
        Some(v) => newtype(v),
        None => {
            let what = format!("unknown `{tag}`");
            quote! { r.fail(#what) }
        }
    };
    quote! {
        let start = *r;
        let mut places = [0_usize; #most];
        match r.variant(#tag, &[#(#known),*], &mut places)? { #(#arms,)* _ => #rest }
    }
}

fn newtype(v: &Variant<'_>) -> TokenStream {
    let ident = v.ident;
    quote! { { *r = start; ::json::Decode::decode(r).map(Self::#ident) } }
}

fn names(fields: &[Field<'_>]) -> TokenStream {
    let names = fields.iter().map(|f| &f.name);
    quote! { [#(#names),*] }
}

/// Makes `target` of what is at `places`.
fn build(target: &TokenStream, fields: &[Field<'_>]) -> TokenStream {
    let build = fields.iter().enumerate().map(|(i, f)| {
        let ident = f.ident;
        let value = if f.inner().is_some() {
            quote! { r.may(places[#i])? }
        } else if f.default {
            quote! { r.may(places[#i])?.unwrap_or_default() }
        } else {
            let what = format!("missing `{}`", f.name);
            quote! { r.must(places[#i], #what)? }
        };
        quote! { #ident: #value }
    });
    quote! { ::core::result::Result::Ok(#target { #(#build),* }) }
}
