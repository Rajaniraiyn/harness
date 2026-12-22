use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{DeriveInput, GenericParam, Lifetime, LifetimeParam, Type, parse_quote};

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
            let mut slots = Slots::default();
            let places = slots.places(&fields);
            let read = slots.read(&names(&fields), &quote!(&[#(#places),*]));
            let build = build(&quote!(Self), &fields, &places);
            quote! { r.open(b'{')?; #read #build }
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

/// One loop reads the members of every variant, into slots they share: which
/// names there are, and which slot each goes to, is data.
fn tagged(tag: &str, variants: &[Variant<'_>]) -> TokenStream {
    let known = || variants.iter().filter(|v| !v.other);
    let tags = known().map(|v| &v.name);
    let mut slots = Slots::default();
    let mut members = Vec::new();
    let mut builds = Vec::new();
    for (i, v) in known().enumerate() {
        let ident = v.ident;
        members.push(match &v.shape {
            Shape::Newtype => {
                let read = newtype(v);
                quote! { ::core::option::Option::Some(#i) => return #read, }
            }
            Shape::Fields(fields) => {
                let (names, places) = (names(fields), slots.places(fields));
                builds.push((i, build(&quote!(Self::#ident), fields, &places)));
                quote! { ::core::option::Option::Some(#i) => (#names, &[#(#places),*]), }
            }
        });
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
    let start = quote! {
        let start = *r;
        let variant = r.variant(#tag, &[#(#tags),*])?;
    };
    let Some((_, last)) = builds.pop() else {
        return quote! { #start match variant { #(#members)* _ => #rest } };
    };
    let (ids, builds): (Vec<_>, Vec<_>) = builds.into_iter().unzip();
    let read = slots.read(&quote!(names), &quote!(places));
    quote! {
        #start
        let (names, places): (&[&str], &[u8]) = match variant {
            #(#members)*
            _ => return #rest,
        };
        #read
        match variant {
            #(::core::option::Option::Some(#ids) => { #builds })*
            _ => { #last }
        }
    }
}

fn newtype(v: &Variant<'_>) -> TokenStream {
    let ident = v.ident;
    quote! { { *r = start; ::json::Decode::decode(r).map(Self::#ident) } }
}

fn names(fields: &[Field<'_>]) -> TokenStream {
    let names = fields.iter().map(|f| &f.name);
    quote! { &[#(#names),*] }
}

/// Where members are kept until all are read, each in an `Option`. Objects
/// that are never read at once share them: a slot is for a type, not a name.
#[derive(Clone, Default)]
struct Slots(Vec<Slot>);

#[derive(Clone)]
struct Slot {
    /// What is in the `Option`.
    ty: Type,
    /// It may be left out, and `null` counts as that.
    nullable: bool,
}

impl Slots {
    /// The slot of each of `fields`, made if need be.
    fn places(&mut self, fields: &[Field<'_>]) -> Vec<u8> {
        let mut places = Vec::new();
        for f in fields {
            let ty = f.inner().unwrap_or(f.ty);
            let nullable = f.default || f.inner().is_some();
            let text = |ty: &Type| quote!(#ty).to_string();
            let fits = |(i, s): (usize, &Slot)| {
                !places.contains(&(i as u8)) && s.nullable == nullable && text(&s.ty) == text(ty)
            };
            let found = self.0.iter().enumerate().position(fits);
            places.push(found.unwrap_or(self.0.len()) as u8);
            if found.is_none() {
                self.0.push(Slot {
                    ty: ty.clone(),
                    nullable,
                });
            }
        }
        places
    }

    /// Reads the open object: member `i` of `names` goes to slot `places[i]`;
    /// others are checked and passed over.
    fn read(&self, names: &TokenStream, places: &TokenStream) -> TokenStream {
        let slots: Vec<_> = (0..self.0.len()).map(slot).collect();
        let types = self.0.iter().map(|s| &s.ty);
        let arms = self.0.iter().zip(&slots).enumerate().map(|(i, (s, slot))| {
            let i = i as u8;
            if s.nullable {
                quote! { #i => #slot = ::json::Decode::decode(r)?, }
            } else {
                quote! { #i => #slot = ::core::option::Option::Some(::json::Decode::decode(r)?), }
            }
        });
        quote! {
            #(let mut #slots: ::core::option::Option<#types> = ::core::option::Option::None;)*
            let places: &[u8] = #places;
            while let ::core::option::Option::Some(at) = r.field(#names)? {
                match places[at] {
                    #(#arms)*
                    _ => {}
                }
            }
        }
    }
}

/// Makes `target` of what is in `places`.
fn build(target: &TokenStream, fields: &[Field<'_>], places: &[u8]) -> TokenStream {
    let build = fields.iter().zip(places).map(|(f, &place)| {
        let (ident, slot) = (f.ident, slot(place.into()));
        let value = if f.inner().is_some() {
            quote! { #slot }
        } else if f.default {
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
    quote! { ::core::result::Result::Ok(#target { #(#build),* }) }
}

fn slot(i: usize) -> syn::Ident {
    format_ident!("f{i}")
}
