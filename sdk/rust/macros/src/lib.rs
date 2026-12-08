//! Attribute macros for the Tako Rust SDK.
//!
//! These are re-exported from the `tako` crate. Use `#[tako::axum::main]` on an
//! Axum entry point and `#[tako::handler("name")]` on a network handler.

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use quote::quote;
use syn::{
    FnArg, GenericArgument, ItemFn, LitStr, PathArguments, ReturnType, Type, Visibility,
    parse_macro_input, parse_quote,
};

/// The path to `tako` in the downstream crate, honoring a renamed dependency.
fn tako_path() -> proc_macro2::TokenStream {
    match crate_name("tako") {
        Ok(FoundCrate::Itself) => quote!(::tako),
        Ok(FoundCrate::Name(name)) => {
            let name = syn::Ident::new(&name, proc_macro2::Span::call_site());
            quote!(::#name)
        }
        Err(_) => quote!(::tako),
    }
}

/// Serve the router returned by an async `main` through Tako.
///
/// The function may return `Router` or `Result<Router, E>`. A `Result` that
/// fails exits unsuccessfully before the SDK binds a listener or reports
/// readiness. The generated synchronous entry point starts a Tokio runtime and
/// passes the router to `tako::axum::serve`.
#[proc_macro_attribute]
pub fn main(args: TokenStream, item: TokenStream) -> TokenStream {
    if !args.is_empty() {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "`#[tako::axum::main]` takes no arguments",
        )
        .to_compile_error()
        .into();
    }
    let input = parse_macro_input!(item as ItemFn);
    match axum_main_impl(input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn axum_main_impl(input: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    if input.sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            &input.sig,
            "`#[tako::axum::main]` expects an `async fn`",
        ));
    }
    if !input.sig.inputs.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.sig,
            "`#[tako::axum::main]` expects a function with no parameters",
        ));
    }
    if !input.sig.generics.params.is_empty() || input.sig.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.sig,
            "`#[tako::axum::main]` does not support generic functions",
        ));
    }

    let startup = match &input.sig.output {
        ReturnType::Type(_, ty) => parse_router_return(ty)?,
        ReturnType::Default => {
            return Err(syn::Error::new_spanned(
                &input.sig,
                "`#[tako::axum::main]` expects `-> axum::Router` or `-> Result<axum::Router, E>`",
            ));
        }
    };

    let tako = tako_path();
    let mut inner = input;
    let original_name = inner.sig.ident.clone();
    inner.sig.ident = syn::Ident::new("__tako_axum_main", original_name.span());
    inner.vis = Visibility::Inherited;
    inner.attrs.push(parse_quote!(#[allow(dead_code)]));

    let await_router = match startup {
        RouterReturn::Router => quote! {
            let __tako_router = __tako_axum_main().await;
        },
        RouterReturn::Result => quote! {
            let __tako_router = match __tako_axum_main().await {
                Ok(__tako_router) => __tako_router,
                Err(_) => {
                    return ::std::result::Result::Err(::std::io::Error::other(
                        "application startup failed",
                    ));
                }
            };
        },
    };

    Ok(quote! {
        #inner

        fn main() {
            let __tako_result = #tako::axum::start(async {
                #await_router
                #tako::axum::serve(__tako_router).await
            });
            if let ::std::result::Result::Err(__tako_error) = __tako_result {
                eprintln!("{__tako_error}");
                ::std::process::exit(1);
            }
        }
    })
}

enum RouterReturn {
    Router,
    Result,
}

fn parse_router_return(ty: &Type) -> syn::Result<RouterReturn> {
    let Type::Path(path) = ty else {
        return Err(invalid_router_return(ty));
    };
    let Some(segment) = path.path.segments.last() else {
        return Err(invalid_router_return(ty));
    };
    if is_router_name(&segment.ident) {
        return Ok(RouterReturn::Router);
    }
    if !is_result_name(&segment.ident) {
        return Err(invalid_router_return(ty));
    }
    match &segment.arguments {
        PathArguments::AngleBracketed(arguments)
            if arguments
                .args
                .iter()
                .any(|argument| matches!(argument, GenericArgument::Type(ty) if is_router(ty))) =>
        {
            Ok(RouterReturn::Result)
        }
        PathArguments::None if segment.ident != "Result" => Ok(RouterReturn::Result),
        _ => Err(invalid_router_return(ty)),
    }
}

fn is_result_name(ident: &syn::Ident) -> bool {
    ident == "Result" || ident.to_string().ends_with("Result")
}

fn is_router_name(ident: &syn::Ident) -> bool {
    ident == "Router" || ident.to_string().ends_with("Router")
}

fn is_router(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path)
            if path
                .path
                .segments
                .last()
                .is_some_and(|segment| is_router_name(&segment.ident))
    )
}

fn invalid_router_return(ty: &Type) -> syn::Error {
    syn::Error::new_spanned(
        ty,
        "`#[tako::axum::main]` expects `-> axum::Router` or `-> Result<axum::Router, E>`",
    )
}

/// Declare a typed private network handler.
///
/// The literal is the public primitive name. The function must be async, take
/// one owned deserializable input, and return `Result<Output, Error>`.
///
/// The macro keeps the function callable directly and adds a
/// `<function>_handler()` descriptor for the shared registration list.
#[proc_macro_attribute]
pub fn handler(args: TokenStream, item: TokenStream) -> TokenStream {
    let name = parse_macro_input!(args as LitStr);
    let input = parse_macro_input!(item as ItemFn);
    match handler_impl(name, input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn handler_impl(name: LitStr, function: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    let primitive = name.value();
    if !valid_primitive_name(&primitive) {
        return Err(syn::Error::new_spanned(
            &name,
            "a handler name is 1-255 ASCII letters, digits, underscores, hyphens, or colons",
        ));
    }
    if function.sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[tako::handler]` expects an `async fn`",
        ));
    }
    if !function.sig.generics.params.is_empty() || function.sig.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[tako::handler]` does not support generic functions",
        ));
    }
    let inputs: Vec<_> = function.sig.inputs.iter().collect();
    if inputs.len() != 1 {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[tako::handler]` expects exactly one input parameter",
        ));
    }
    let FnArg::Typed(parameter) = inputs[0] else {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[tako::handler]` expects an owned input parameter, not `self`",
        ));
    };
    let input_type = &parameter.ty;
    let ReturnType::Type(_, return_type) = &function.sig.output else {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[tako::handler]` expects `-> Result<Output, Error>`",
        ));
    };
    result_output(return_type).ok_or_else(|| {
        syn::Error::new_spanned(
            return_type,
            "`#[tako::handler]` expects `-> Result<Output, Error>`",
        )
    })?;

    let function_name = function.sig.ident.clone();
    let function_name_text = function_name.to_string();
    let descriptor_name = function_name_text
        .strip_prefix("r#")
        .unwrap_or(&function_name_text);
    let descriptor = syn::Ident::new(&format!("{descriptor_name}_handler"), function_name.span());
    let tako = tako_path();

    Ok(quote! {
        #function

        /// The typed descriptor for this network handler.
        #[doc(hidden)]
        pub fn #descriptor() -> #tako::handler::Handler {
            #tako::handler::Handler::new(
                #primitive,
                |__tako_input| -> #tako::handler::HandlerFuture {
                    ::std::boxed::Box::pin(async move {
                        let __tako_input: #input_type =
                            #tako::handler::deserialize(__tako_input)?;
                        let __tako_output = match #function_name(__tako_input).await {
                            ::std::result::Result::Ok(output) => output,
                            ::std::result::Result::Err(_) => {
                                return ::std::result::Result::Err(
                                    #tako::handler::HandlerError::Application,
                                );
                            }
                        };
                        ::std::result::Result::Ok(
                            #tako::handler::HandlerOutput::new(__tako_output),
                        )
                    })
                },
                #tako::handler::schema_types::<
                    #input_type,
                    <#return_type as #tako::handler::ResultOutput>::Output,
                >(),
            )
        }
    })
}

fn result_output(ty: &Type) -> Option<()> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if !is_result_name(&segment.ident) {
        return None;
    }
    match &segment.arguments {
        PathArguments::AngleBracketed(arguments)
            if arguments
                .args
                .iter()
                .any(|argument| matches!(argument, GenericArgument::Type(_))) =>
        {
            Some(())
        }
        PathArguments::None if segment.ident != "Result" => Some(()),
        _ => None,
    }
}

fn valid_primitive_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-:".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitive_names_match_the_protocol_grammar() {
        for valid in ["lookup", "send_email", "users:lookup", "a-1"] {
            assert!(valid_primitive_name(valid), "{valid}");
        }
        for invalid in ["", "app.lookup", "look up", "café", &"a".repeat(256)] {
            assert!(!valid_primitive_name(invalid), "{invalid}");
        }
    }
}
