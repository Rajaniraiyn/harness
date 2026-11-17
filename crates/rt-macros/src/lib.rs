//! `#[rt::main]` — turn `async fn main` into a sync entry that calls [`rt::run`].

use proc_macro::TokenStream;
use quote::quote;
use syn::{ItemFn, ReturnType, Type, parse_macro_input};

/// Marks an `async fn main` as the process entry point.
///
/// ```ignore
/// #[rt::main]
/// async fn main() {
///     rt::sleep(std::time::Duration::from_millis(1)).await;
/// }
/// ```
///
/// Expands to a synchronous `fn main` that drives the body with `rt::run`.
#[proc_macro_attribute]
pub fn main(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(item as ItemFn);
    if input.sig.asyncness.take().is_none() {
        return syn::Error::new_spanned(input.sig.fn_token, "#[rt::main] requires `async fn`")
            .to_compile_error()
            .into();
    }
    if input.sig.ident != "main" {
        return syn::Error::new_spanned(
            &input.sig.ident,
            "#[rt::main] can only be applied to `async fn main`",
        )
        .to_compile_error()
        .into();
    }
    if !input.sig.inputs.is_empty() {
        return syn::Error::new_spanned(
            &input.sig.inputs,
            "#[rt::main] `main` must take no arguments",
        )
        .to_compile_error()
        .into();
    }

    let attrs = &input.attrs;
    let vis = &input.vis;
    let name = &input.sig.ident;
    let body = &input.block;

    let expanded = match &input.sig.output {
        ReturnType::Default => quote! {
            #(#attrs)*
            #vis fn #name() {
                ::rt::run(async #body);
            }
        },
        ReturnType::Type(_, ty) if is_unit(ty) => quote! {
            #(#attrs)*
            #vis fn #name() {
                ::rt::run(async #body);
            }
        },
        ReturnType::Type(_, ty) => quote! {
            #(#attrs)*
            #vis fn #name() -> #ty {
                ::rt::run(async #body)
            }
        },
    };

    expanded.into()
}

fn is_unit(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(t) if t.elems.is_empty())
}
