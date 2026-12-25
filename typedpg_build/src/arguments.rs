//! The arguments of `sql!` and `copy_in!`, up to the string literal, as the
//! macros read them: shared by the build script and `cargo typedpg lint`.
//!
//! Not a public API.

use proc_macro2::TokenStream;
use syn::parse::{ParseStream, Parser};
use syn::{Expr, Ident, LitStr, Token};

/// The `db = name` and `role = "name"` prefixes of a macro's arguments.
pub type Prefixes = (Option<String>, Option<String>);

/// `[db = name,] [role = "name",]` (in either order) from the macro
/// arguments, as the macro's `parse_prefixes` reads them.
fn parse_prefixes(input: ParseStream<'_>) -> syn::Result<Prefixes> {
    let (mut db, mut role) = (None, None);
    while input.peek(Ident) {
        let fork = input.fork();
        let ident: Ident = fork.parse()?;
        if !fork.peek(Token![=]) {
            break;
        }
        if ident == "db" {
            let _: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let name: Ident = input.parse()?;
            input.parse::<Token![,]>()?;
            db = Some(name.to_string());
        } else if ident == "role" {
            let _: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let name: LitStr = input.parse()?;
            input.parse::<Token![,]>()?;
            role = Some(name.value());
        } else {
            break;
        }
    }
    Ok((db, role))
}

/// `(prefixes, sql, rest)` from `[db = name,] [role = "name",] executor,
/// "SQL", …`: the literal, and the tokens after it. The literal is an error
/// when the argument is not a string literal: the macro rejects it.
pub fn parse_sql_arguments(
    tokens: TokenStream,
) -> Option<(Prefixes, syn::Result<LitStr>, TokenStream)> {
    let parser =
        |input: ParseStream<'_>| -> syn::Result<(Prefixes, syn::Result<LitStr>, TokenStream)> {
            let prefixes = parse_prefixes(input)?;
            let _: Expr = input.parse()?;
            input.parse::<Token![,]>()?;
            let sql = input.parse::<LitStr>();
            // Whatever follows the literal: the `sql!` bindings.
            let rest: TokenStream = input.parse()?;
            Ok((prefixes, sql, rest))
        };
    parser.parse2(tokens).ok()
}

/// `(prefixes, target)` from `[db = name,] [role = "name",] executor,
/// "table (columns)", …`, the same grammar as the macro's `CopyInInput`.
pub fn parse_copy_in_arguments(tokens: TokenStream) -> Option<(Prefixes, LitStr)> {
    let parser = |input: ParseStream<'_>| -> syn::Result<(Prefixes, LitStr)> {
        let prefixes = parse_prefixes(input)?;
        let _: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let target: LitStr = input.parse()?;
        // The source and its `{ fields }` are irrelevant here.
        let _: TokenStream = input.parse()?;
        Ok((prefixes, target))
    };
    parser.parse2(tokens).ok()
}
