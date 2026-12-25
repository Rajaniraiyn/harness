//! `#[derive(Encode, Decode, Schema)]` for the `json` crate (which
//! re-exports them and documents the attributes).
//!
//! Each derive writes the code one would write by hand for that one type: a
//! decoder is a list of the fields' names, for one function that finds them,
//! and reads each where it is; an encoder is a run of string literals (keys,
//! tags, brackets and commas merged at compile time) and field writes; a
//! schema is one string constant.
#![forbid(unsafe_code)]

/// `format!` onto the end of a string.
macro_rules! put {
    ($to:ident, $($text:tt)*) => {{
        use std::fmt::Write as _;
        // Writing to a string cannot fail.
        let _ = write!($to, $($text)*);
    }};
}

mod attr;
mod decode;
mod encode;
mod schema;

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

type Tokens = syn::Result<proc_macro2::TokenStream>;

fn run(input: &DeriveInput, derive: fn(&DeriveInput) -> Tokens) -> TokenStream {
    derive(input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Writes the type as JSON.
#[proc_macro_derive(Encode, attributes(json))]
pub fn encode(input: TokenStream) -> TokenStream {
    run(&parse_macro_input!(input as DeriveInput), encode::derive)
}

/// Reads the type from JSON.
#[proc_macro_derive(Decode, attributes(json))]
pub fn decode(input: TokenStream) -> TokenStream {
    run(&parse_macro_input!(input as DeriveInput), decode::derive)
}

/// The type's JSON Schema, as a constant.
#[proc_macro_derive(Schema, attributes(json))]
pub fn schema(input: TokenStream) -> TokenStream {
    run(&parse_macro_input!(input as DeriveInput), schema::derive)
}
