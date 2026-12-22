use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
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
            let read = object(&quote!(Self), &fields);
            quote! { r.open(b'{')?; #read }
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
        Item::Tagged { tag, variants } => {
            let known = || variants.iter().filter(|v| !v.other);
            let names = known().map(|v| &v.name);
            let arms = known().enumerate().map(|(i, v)| {
                let ident = v.ident;
                let read = match &v.shape {
                    Shape::Newtype => newtype(v),
                    Shape::Fields(fields) => object(&quote!(Self::#ident), fields),
                };
                quote! { ::core::option::Option::Some(#i) => { #read } }
            });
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
                match r.variant(#tag, &[#(#names),*])? { #(#arms,)* _ => #rest }
            }
        }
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

fn newtype(v: &Variant<'_>) -> TokenStream {
    let ident = v.ident;
    quote! { { *r = start; ::json::Decode::decode(r).map(Self::#ident) } }
}

/// Reads the open object into `target`'s fields; members it does not name are
/// checked and passed over.
fn object(target: &TokenStream, fields: &[Field<'_>]) -> TokenStream {
    let slots: Vec<_> = (0..fields.len()).map(|i| format_ident!("f{i}")).collect();
    let names = fields.iter().map(|f| &f.name);
    let arms = fields.iter().zip(&slots).enumerate().map(|(i, (f, slot))| {
        // `null` counts as left out where that is allowed.
        if f.default {
            quote! { #i => #slot = ::json::Decode::decode(r)?, }
        } else {
            quote! { #i => #slot = ::core::option::Option::Some(::json::Decode::decode(r)?), }
        }
    });
    let kinds = fields.iter().map(|f| {
        let ty = f.ty;
        quote! { ::core::option::Option<#ty> }
    });
    let build = fields.iter().zip(&slots).map(|(f, slot)| {
        let ident = f.ident;
        let value = if f.default || f.optional() {
            quote! { #slot.unwrap_or_default() }
        } else {
            let what = format!("missing `{}`", f.name);
            quote! {
                match #slot {
                    ::core::option::Option::Some(v) => v,
                    ::core::option::Option::None => return r.fail(#what),
                }
            }
        };
        quote! { #ident: #value }
    });
    quote! {
        #(let mut #slots: #kinds = ::core::option::Option::None;)*
        while let ::core::option::Option::Some(at) = r.field(&[#(#names),*])? {
            match at {
                #(#arms)*
                _ => {}
            }
        }
        ::core::result::Result::Ok(#target { #(#build),* })
    }
}
