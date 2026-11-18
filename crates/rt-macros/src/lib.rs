//! `#[rt::main]` — turn `async fn main` into a sync entry that calls [`rt::run`].

use proc_macro::TokenStream;
use quote::quote;
use syn::spanned::Spanned;
use syn::{ItemFn, parse_macro_input};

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
/// `main` takes no arguments and may return any type `fn main` may; other
/// signature parts (generics, `where`, `const`, `unsafe`, `extern`) are
/// errors at their span. Configure a custom runtime with `rt::Builder`.
///
/// `crate = path` names the runtime crate when the dependency is renamed:
/// `#[runtime::main(crate = runtime)]`.
///
/// On Apple UI platforms the entry blocks the main thread, so nothing runs
/// the main dispatch queue meanwhile: a future that waits on work sent to
/// `rt::main_queue` never completes. Run the UI event loop on the main
/// thread instead and spawn the async work.
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut krate: syn::Path = syn::parse_quote!(::rt);
    let args = syn::meta::parser(|meta| {
        if meta.path.is_ident("crate") {
            krate = meta.value()?.parse()?;
            Ok(())
        } else {
            Err(meta.error("#[rt::main] takes only `crate = path`"))
        }
    });
    parse_macro_input!(attr with args);
    let mut input = parse_macro_input!(item as ItemFn);
    match check(&mut input) {
        Ok(()) => {}
        Err(e) => return e.to_compile_error().into(),
    }

    let attrs = &input.attrs;
    let vis = &input.vis;
    let name = &input.sig.ident;
    let output = &input.sig.output;
    let body = &input.block;

    quote! {
        #(#attrs)*
        #vis fn #name() #output {
            #krate::run(async #body)
        }
    }
    .into()
}

/// Every signature part the expansion would otherwise drop is an error.
fn check(input: &mut ItemFn) -> syn::Result<()> {
    let sig = &mut input.sig;
    if sig.asyncness.take().is_none() {
        return Err(syn::Error::new_spanned(
            sig.fn_token,
            "#[rt::main] requires `async fn`",
        ));
    }
    if sig.ident != "main" {
        return Err(syn::Error::new_spanned(
            &sig.ident,
            "#[rt::main] can only be applied to `async fn main`",
        ));
    }
    let unsupported = [
        sig.constness.map(|t| (t.span(), "`const`")),
        (!matches!(sig.safety, syn::Safety::Default)).then(|| (sig.safety.span(), "`unsafe`")),
        sig.abi.as_ref().map(|a| (a.span(), "an ABI")),
        (!sig.generics.params.is_empty()).then(|| (sig.generics.span(), "generics")),
        sig.generics
            .where_clause
            .as_ref()
            .map(|w| (w.span(), "a `where` clause")),
        sig.variadic.as_ref().map(|v| (v.span(), "variadics")),
        (!sig.inputs.is_empty()).then(|| (sig.inputs.span(), "arguments")),
    ];
    let mut errors = unsupported.into_iter().flatten().map(|(span, what)| {
        syn::Error::new(
            span,
            format!("#[rt::main] does not support {what} on `main`"),
        )
    });
    match errors.next() {
        None => Ok(()),
        Some(mut first) => {
            errors.for_each(|e| first.combine(e));
            Err(first)
        }
    }
}
