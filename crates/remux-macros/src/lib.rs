use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote, ToTokens};
use syn::{
    parse_macro_input, Fields, GenericArgument, ItemFn, ItemStruct, LitStr,
    PathArguments, Type,
};

struct MultiPath(Vec<LitStr>, RouteOpts);

/// Optional `key = value` arguments of the route macros, used for the
/// generated OpenAPI document:
/// `response = Type` documents the JSON response of a handler that returns
/// `impl IntoResponse`, and `summary = "..."` adds an operation summary.
#[derive(Default)]
struct RouteOpts {
    response: Option<Type>,
    summary: Option<LitStr>,
}

impl RouteOpts {
    /// Parse `key = value` pairs until the input is exhausted. A leading comma
    /// must already have been consumed.
    fn parse_rest(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut opts = RouteOpts::default();
        while !input.is_empty() {
            let key: syn::Ident = input.parse()?;
            input.parse::<syn::Token![=]>()?;
            if key == "response" {
                opts.response = Some(input.parse()?);
            } else if key == "summary" {
                opts.summary = Some(input.parse()?);
            } else {
                return Err(syn::Error::new_spanned(
                    key,
                    "expected `response` or `summary`",
                ));
            }
            if input.peek(syn::Token![,]) {
                input.parse::<syn::Token![,]>()?;
            }
        }
        Ok(opts)
    }
}

/// Route paths must be lowercase outside their `{params}`: the request path
/// normaliser lowercases plain segments before routing, so a route with an
/// uppercase letter would never match (it silently 404s).
fn lowercase_route(path: LitStr) -> syn::Result<LitStr> {
    let mut in_param = false;
    for c in path
        .value()
        .chars()
    {
        match c {
            '{' => in_param = true,
            '}' => in_param = false,
            c if !in_param && c.is_ascii_uppercase() => {
                return Err(syn::Error::new_spanned(
                    &path,
                    "route paths must be lowercase: requests are lowercased before \
                     routing, so this route would never match",
                ));
            }
            _ => {}
        }
    }
    Ok(path)
}

impl syn::parse::Parse for MultiPath {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let mut paths = vec![lowercase_route(input.parse::<LitStr>()?)?];
        while input.peek(syn::Token![,]) {
            input.parse::<syn::Token![,]>()?;
            if input.is_empty() {
                break;
            }
            // Stop if next token looks like `method = ...` (for #[route])
            if input.peek(syn::Ident) {
                break;
            }
            paths.push(lowercase_route(input.parse::<LitStr>()?)?);
        }
        let opts = RouteOpts::parse_rest(input)?;
        Ok(MultiPath(paths, opts))
    }
}

/// Type of the handler's `Query<T>` extractor, if any.
fn query_type(func: &ItemFn) -> Option<Type> {
    func.sig
        .inputs
        .iter()
        .find_map(|arg| match arg {
            syn::FnArg::Typed(pt) => match &*pt.ty {
                Type::Path(tp) => {
                    let seg = tp
                        .path
                        .segments
                        .last()?;
                    if seg.ident != "Query" {
                        return None;
                    }
                    match &seg.arguments {
                        PathArguments::AngleBracketed(args) => args
                            .args
                            .iter()
                            .find_map(|a| match a {
                                GenericArgument::Type(t) => Some(t.clone()),
                                _ => None,
                            }),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        })
}

/// True when the handler takes a `Json<..>` extractor, i.e. a request body.
fn takes_json_body(func: &ItemFn) -> bool {
    func.sig
        .inputs
        .iter()
        .any(|arg| match arg {
            syn::FnArg::Typed(pt) => match &*pt.ty {
                Type::Path(tp) => tp
                    .path
                    .segments
                    .last()
                    .is_some_and(|seg| seg.ident == "Json"),
                _ => false,
            },
            _ => false,
        })
}

/// First `Json<T>` found in a type, looking through `Result`, `Vec`, tuples etc.
fn find_json_inner(ty: &Type) -> Option<Type> {
    match ty {
        Type::Path(tp) => {
            let seg = tp
                .path
                .segments
                .last()?;
            let PathArguments::AngleBracketed(args) = &seg.arguments else {
                return None;
            };
            let inner = args
                .args
                .iter()
                .find_map(|a| match a {
                    GenericArgument::Type(t) => Some(t),
                    _ => None,
                });
            if seg.ident == "Json" {
                return inner.cloned();
            }
            args.args
                .iter()
                .find_map(|a| match a {
                    GenericArgument::Type(t) => find_json_inner(t),
                    _ => None,
                })
        }
        Type::Tuple(t) => t
            .elems
            .iter()
            .find_map(find_json_inner),
        _ => None,
    }
}

/// Type of the handler's `Json<T>` request body extractor, if any.
fn json_body_type(func: &ItemFn) -> Option<Type> {
    func.sig
        .inputs
        .iter()
        .find_map(|arg| match arg {
            syn::FnArg::Typed(pt) => find_json_inner(&pt.ty).filter(|_| {
                matches!(&*pt.ty, Type::Path(tp)
                if tp.path.segments.last().is_some_and(|s| s.ident == "Json"))
            }),
            _ => None,
        })
}

/// Type of the `Json<T>` in an explicit return type, if any.
fn json_response_type(func: &ItemFn) -> Option<Type> {
    match &func
        .sig
        .output
    {
        syn::ReturnType::Type(_, ty) => find_json_inner(ty),
        _ => None,
    }
}

/// Emit the `RouteDoc` inventory entry that feeds the generated OpenAPI spec.
fn route_doc(
    methods: &[String],
    path: &LitStr,
    func: &ItemFn,
    opts: &RouteOpts,
) -> proc_macro2::TokenStream {
    let handler = func
        .sig
        .ident
        .to_string();
    let summary = opts
        .summary
        .as_ref()
        .map(|s| s.value())
        .unwrap_or_default();
    let body = takes_json_body(func);
    let schema_fn = |ty: Option<Type>| match ty {
        Some(ty) => quote! {
            ::core::option::Option::Some(
                (|g: &mut ::schemars::SchemaGenerator| {
                    #[allow(unused_imports)]
                    use crate::openapi::probe::{SchemaMissing as _, SchemaPresent as _};
                    (&crate::openapi::probe::Probe::<#ty>(::core::marker::PhantomData))
                        .schema(g)
                })
                    as crate::openapi::SchemaFn
            )
        },
        None => quote! { ::core::option::Option::None },
    };
    let body_schema = schema_fn(json_body_type(func));
    let query_schema = schema_fn(query_type(func));
    let response_schema = schema_fn(
        opts.response
            .clone()
            .or_else(|| json_response_type(func)),
    );
    quote! {
        ::inventory::submit! {
            crate::openapi::RouteDoc {
                methods: &[#(#methods),*],
                path: #path,
                handler: #handler,
                module: ::core::module_path!(),
                summary: #summary,
                json_body: #body,
                body_schema: #body_schema,
                response_schema: #response_schema,
                query_schema: #query_schema,
            }
        }
    }
}

/// Internal: generates a handler function + inventory registration(s) for a given HTTP method.
/// Accepts one or more paths: `#[get("/a", "/b")]` registers both.
fn route_macro(method: &str, args: TokenStream, input: TokenStream) -> TokenStream {
    let MultiPath(paths, opts) = parse_macro_input!(args as MultiPath);
    let func = parse_macro_input!(input as ItemFn);

    let fn_name = &func
        .sig
        .ident;
    let vis = &func.vis;
    let method_ident = format_ident!("{}", method);

    let registrations = paths.iter().enumerate().map(|(i, path)| {
        let doc = route_doc(&[method.to_uppercase()], path, &func, &opts);
        let register_fn = if i == 0 {
            format_ident!("__register_route_{}", fn_name)
        } else {
            format_ident!("__register_route_{}_{}", fn_name, i)
        };
        quote! {
            #[doc(hidden)]
            #[allow(non_snake_case)]
            #vis fn #register_fn(router: ::axum::Router<crate::AppState>) -> ::axum::Router<crate::AppState> {
                router.route(#path, ::axum::routing::#method_ident(#fn_name))
            }

            ::inventory::submit! {
                crate::RouteRegistration(#register_fn)
            }

            #doc
        }
    });

    let output = quote! {
        #func
        #(#registrations)*
    };

    output.into()
}

/// Register a GET handler. Accepts multiple paths: `#[get("/a", "/b")]`.
#[proc_macro_attribute]
pub fn get(args: TokenStream, input: TokenStream) -> TokenStream {
    route_macro("get", args, input)
}

/// Register a POST handler.
#[proc_macro_attribute]
pub fn post(args: TokenStream, input: TokenStream) -> TokenStream {
    route_macro("post", args, input)
}

/// Register a PUT handler.
#[proc_macro_attribute]
pub fn put(args: TokenStream, input: TokenStream) -> TokenStream {
    route_macro("put", args, input)
}

/// Register a DELETE handler.
#[proc_macro_attribute]
pub fn delete(args: TokenStream, input: TokenStream) -> TokenStream {
    route_macro("delete", args, input)
}

/// Register a PATCH handler.
#[proc_macro_attribute]
pub fn patch(args: TokenStream, input: TokenStream) -> TokenStream {
    route_macro("patch", args, input)
}

/// Register a handler for multiple HTTP methods on a path.
///
/// ```ignore
/// #[route("/hello/{name}", method = "GET", method = "POST")]
/// async fn hello(Path(name): Path<String>) -> impl IntoResponse {
///     format!("hello {name}")
/// }
/// ```
#[proc_macro_attribute]
pub fn route(args: TokenStream, input: TokenStream) -> TokenStream {
    let func = parse_macro_input!(input as ItemFn);

    // Parse: "path", method = "GET", method = "POST", ...
    let args2: proc_macro2::TokenStream = args.into();
    let parsed = match syn::parse2::<RouteArgs>(args2) {
        Ok(a) => a,
        Err(e) => {
            return e
                .to_compile_error()
                .into()
        }
    };

    let path = &parsed.path;
    let fn_name = &func
        .sig
        .ident;
    let vis = &func.vis;
    let register_fn = format_ident!("__register_route_{}", fn_name);

    // Build chained method_router: get(handler).post(handler)...
    let methods: Vec<_> = parsed
        .methods
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let method_ident = format_ident!(
                "{}",
                m.value()
                    .to_lowercase()
            );
            if i == 0 {
                quote! { ::axum::routing::#method_ident(#fn_name) }
            } else {
                quote! { .#method_ident(#fn_name) }
            }
        })
        .collect();

    let doc = route_doc(
        &parsed
            .methods
            .iter()
            .map(|m| {
                m.value()
                    .to_uppercase()
            })
            .collect::<Vec<_>>(),
        path,
        &func,
        &parsed.opts,
    );

    let output = quote! {
        #func

        #[doc(hidden)]
        #[allow(non_snake_case)]
        #vis fn #register_fn(router: ::axum::Router<crate::AppState>) -> ::axum::Router<crate::AppState> {
            router.route(#path, #(#methods)*)
        }

        ::inventory::submit! {
            crate::RouteRegistration(#register_fn)
        }

        #doc
    };

    output.into()
}

/// Parsed arguments for #[route("path", method = "GET", method = "POST")]
struct RouteArgs {
    path: LitStr,
    methods: Vec<LitStr>,
    opts: RouteOpts,
}

impl syn::parse::Parse for RouteArgs {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        let path: LitStr = lowercase_route(input.parse()?)?;
        let mut methods = Vec::new();
        let mut opts = RouteOpts::default();

        while input.peek(syn::Token![,]) {
            input.parse::<syn::Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let next_is_method = input
                .fork()
                .parse::<syn::Ident>()
                .is_ok_and(|ident| ident == "method");
            if input.peek(syn::Ident) && !next_is_method {
                opts = RouteOpts::parse_rest(input)?;
                break;
            }
            let meta: syn::MetaNameValue = input.parse()?;
            if !meta
                .path
                .is_ident("method")
            {
                return Err(syn::Error::new_spanned(meta.path, "expected `method`"));
            }
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            }) = meta.value
            {
                methods.push(lit);
            } else {
                return Err(syn::Error::new_spanned(
                    meta.value,
                    "expected string literal for method",
                ));
            }
        }

        if methods.is_empty() {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                "#[route] requires at least one `method = \"METHOD\"`",
            ));
        }

        Ok(RouteArgs {
            path,
            methods,
            opts,
        })
    }
}

/// Attribute macro that makes a query-parameter struct case-insensitive.
///
/// Adds `#[serde(alias = "...")]` attributes for the camelCase, PascalCase,
/// lowercase, and SCREAMING_SNAKE_CASE variants of every field name.
/// Boolean and optional-boolean fields also accept case-insensitive string
/// values such as `True` and `FALSE`.
/// Also strips any struct-level `#[serde(rename_all = "...")]` and
/// injects `#[derive(serde::Deserialize)]` if not already present.
///
/// ```ignore
/// #[query]
/// pub struct AddItemsQuery {
///     #[serde(default)]
///     pub ids: CommaSeparatedList<Uuid>,
/// }
/// ```
#[proc_macro_attribute]
pub fn query(_args: TokenStream, input: TokenStream) -> TokenStream {
    let mut item = parse_macro_input!(input as ItemStruct);

    // Check whether Deserialize is already derived so we don't add it twice.
    let has_deser = item
        .attrs
        .iter()
        .any(|a| {
            a.path()
                .is_ident("derive")
                && a.to_token_stream()
                    .to_string()
                    .contains("Deserialize")
        });

    let has_schema = item
        .attrs
        .iter()
        .any(|a| {
            a.path()
                .is_ident("derive")
                && a.to_token_stream()
                    .to_string()
                    .contains("JsonSchema")
        });

    // Drop struct-level #[serde(rename_all = "...")] — aliases cover all cases
    // when reading. A serialize-only rename_all stays: it sets the names an
    // SDK writes, e.g. `ParentId`.
    item.attrs
        .retain(|a| {
            if !a
                .path()
                .is_ident("serde")
            {
                return true;
            }
            let tokens = a
                .to_token_stream()
                .to_string();
            !tokens.contains("rename_all")
                || (tokens.contains("serialize") && !tokens.contains("deserialize"))
        });

    // Inject per-field aliases.
    if let Fields::Named(ref mut fields) = item.fields {
        for field in &mut fields.named {
            let Some(ident) = &field.ident else { continue };

            let bool_kind = query_bool_kind(&field.ty);
            let has_custom_deserializer =
                has_serde_field_meta(field, "deserialize_with");

            if !has_custom_deserializer {
                match bool_kind {
                    Some(QueryBoolKind::Optional) => {
                        let has_default = has_serde_field_meta(field, "default");
                        if has_default {
                            field.attrs.push(syn::parse_quote!(
                                #[serde(
                                    deserialize_with = "::remux_sdks::remux::deserialize_option_bool_from_anything"
                                )]
                            ));
                        } else {
                            field.attrs.push(syn::parse_quote!(
                                #[serde(
                                    default,
                                    deserialize_with = "::remux_sdks::remux::deserialize_option_bool_from_anything"
                                )]
                            ));
                        }
                    }
                    Some(QueryBoolKind::Required) => {
                        field.attrs.push(syn::parse_quote!(
                            #[serde(
                                deserialize_with = "::remux_sdks::remux::deserialize_query_bool_from_anything"
                            )]
                        ));
                    }
                    None if is_option_uuid(&field.ty) => {
                        let has_default = has_serde_field_meta(field, "default");
                        if has_default {
                            field.attrs.push(syn::parse_quote!(
                                #[serde(
                                    deserialize_with = "::remux_sdks::remux::deserialize_option_uuid_empty_as_none"
                                )]
                            ));
                        } else {
                            field.attrs.push(syn::parse_quote!(
                                #[serde(
                                    default,
                                    deserialize_with = "::remux_sdks::remux::deserialize_option_uuid_empty_as_none"
                                )]
                            ));
                        }
                    }
                    None => {}
                }
            }

            for variant in query_field_aliases(&ident.to_string()) {
                let lit = LitStr::new(&variant, Span::call_site());
                field
                    .attrs
                    .push(syn::parse_quote!(#[serde(alias = #lit)]));
            }
        }
    }

    let derive_deser = if has_deser {
        quote! {}
    } else {
        quote! { #[derive(serde::Deserialize)] }
    };
    let derive_schema = if has_schema {
        quote! {}
    } else {
        quote! { #[derive(::schemars::JsonSchema)] }
    };

    quote! {
        #derive_deser
        #derive_schema
        #item
    }
    .into()
}

fn has_serde_field_meta(field: &syn::Field, name: &str) -> bool {
    field
        .attrs
        .iter()
        .filter(|attr| {
            attr.path()
                .is_ident("serde")
        })
        .any(|attr| {
            let mut found = false;
            let _ = attr.parse_nested_meta(|meta| {
                if meta
                    .path
                    .is_ident(name)
                {
                    found = true;
                }
                if meta
                    .input
                    .peek(syn::Token![=])
                {
                    let _: syn::Expr = meta
                        .value()?
                        .parse()?;
                }
                Ok(())
            });
            found
        })
}

#[derive(Clone, Copy)]
enum QueryBoolKind {
    Required,
    Optional,
}

fn query_bool_kind(ty: &Type) -> Option<QueryBoolKind> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let Some(segment) = type_path
        .path
        .segments
        .last()
    else {
        return None;
    };

    if segment.ident == "bool" {
        return Some(QueryBoolKind::Required);
    }

    if segment.ident != "Option" {
        return None;
    }

    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let Some(GenericArgument::Type(Type::Path(inner))) = args
        .args
        .first()
    else {
        return None;
    };

    inner
        .path
        .segments
        .last()
        .filter(|inner| inner.ident == "bool")
        .map(|_| QueryBoolKind::Optional)
}

/// Whether `ty` is `Option<Uuid>`: clients send an unset id as `""`.
fn is_option_uuid(ty: &Type) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };
    let Some(segment) = type_path
        .path
        .segments
        .last()
    else {
        return false;
    };
    if segment.ident != "Option" {
        return false;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return false;
    };
    let Some(GenericArgument::Type(Type::Path(inner))) = args
        .args
        .first()
    else {
        return false;
    };
    inner
        .path
        .segments
        .last()
        .is_some_and(|inner| inner.ident == "Uuid")
}

/// Returns the case variants of a snake_case field name that differ from the
/// original, so they can be registered as serde aliases.
fn query_field_aliases(snake: &str) -> Vec<String> {
    let words: Vec<&str> = snake
        .split('_')
        .collect();

    let camel = {
        let mut s = words[0].to_lowercase();
        for w in &words[1..] {
            let mut chars = w.chars();
            if let Some(f) = chars.next() {
                s.extend(f.to_uppercase());
                s.push_str(chars.as_str());
            }
        }
        s
    };

    let pascal: String = words
        .iter()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(f) => {
                    f.to_uppercase()
                        .to_string()
                        + chars.as_str()
                }
            }
        })
        .collect();

    let lower: String = snake
        .chars()
        .filter(|&c| c != '_')
        .collect::<String>()
        .to_lowercase();

    let screaming = snake.to_uppercase();

    let mut variants = vec![camel, pascal, lower, screaming];
    variants.sort();
    variants.dedup();
    variants.retain(|v| v != snake);
    variants
}

/// Bundles the standard DTO boilerplate onto a struct:
/// `#[serde_with::skip_serializing_none]`, `Debug + Clone + Serialize + Deserialize +
/// default2::Default`, and `#[serde(rename_all = "PascalCase", default)]`.
///
/// `default2::Default` is included because `#[serde(default)]` requires `Default::default()`
/// on the struct. Field-level `#[default(...)]` annotations work without a separate derive.
///
/// Add extra derives (`PartialEq`, `Hash`, etc.) as a separate `#[derive(...)]` above `#[dto]`.
///
/// `#[dto(required)]` leaves the defaults out: reading it without a field that isn't an
/// `Option` is an error, and it has no `Default` of its own. For what a client posts, where
/// a made-up value would be saved as if it was sent.
#[proc_macro_attribute]
pub fn dto(args: TokenStream, input: TokenStream) -> TokenStream {
    let mut item = parse_macro_input!(input as ItemStruct);
    let required = match args
        .to_string()
        .as_str()
    {
        "" => false,
        "required" => true,
        other => {
            let message = format!("unknown dto option `{other}`, expected `required`");
            return quote!(compile_error!(#message);).into();
        }
    };

    // Inject #[serde(with = "remux_utils::uuid_serde[::opt|::vec|::opt_vec]")]
    // on every field whose type is Uuid / Option<Uuid> / Vec<Uuid> / Option<Vec<Uuid>>.
    if let Fields::Named(ref mut fields) = item.fields {
        for field in &mut fields.named {
            let with_path = match uuid_serde_path(&field.ty) {
                Some(p) => p,
                None => continue,
            };
            // Skip if the field already carries an explicit #[serde(with = ...)]
            let already = field
                .attrs
                .iter()
                .any(|a| {
                    a.path()
                        .is_ident("serde")
                        && a.to_token_stream()
                            .to_string()
                            .contains("with")
                });
            if already {
                continue;
            }
            let lit = LitStr::new(&with_path, Span::call_site());
            // The wire format is dashless, so describe it with the schema-only
            // `JellyfinUuid` instead of `Uuid`'s RFC 4122 `format: uuid`.
            let schema_ty = {
                let ty = jellyfin_uuid_type(&field.ty);
                LitStr::new(&quote!(#ty).to_string(), Span::call_site())
            };
            field
                .attrs
                .push(syn::parse_quote!(#[serde(with = #lit)]));
            // `serde(with)` makes even an `Option` required.
            if required
                && with_path.contains("::opt")
                && !has_serde_field_meta(field, "default")
            {
                field
                    .attrs
                    .push(syn::parse_quote!(#[serde(default)]));
            }
            // `serde(with)` names a module, so tell schemars the real type.
            field
                .attrs
                .push(syn::parse_quote!(#[schemars(with = #schema_ty)]));
        }
    }

    let defaults = if required {
        quote!(#[serde(rename_all = "PascalCase")])
    } else {
        quote!(
            #[derive(default2::Default)]
            #[serde(rename_all = "PascalCase", default)]
        )
    };
    quote! {
        #[serde_with::skip_serializing_none]
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, ::schemars::JsonSchema)]
        #defaults
        #item
    }
    .into()
}

/// `ty` with every `Uuid` replaced by the schema-only `JellyfinUuid`
/// (`Option<Vec<Uuid>>` becomes `Option<Vec<JellyfinUuid>>`).
fn jellyfin_uuid_type(ty: &Type) -> Type {
    let Type::Path(path) = ty else {
        return ty.clone();
    };
    let mut path = path.clone();
    if path
        .path
        .segments
        .last()
        .is_some_and(|seg| seg.ident == "Uuid")
    {
        return syn::parse_quote!(::remux_sdks::JellyfinUuid);
    }
    if let Some(seg) = path
        .path
        .segments
        .last_mut()
    {
        if let PathArguments::AngleBracketed(args) = &mut seg.arguments {
            for arg in args
                .args
                .iter_mut()
            {
                if let GenericArgument::Type(inner) = arg {
                    *inner = jellyfin_uuid_type(inner);
                }
            }
        }
    }
    Type::Path(path)
}

/// Returns the `remux_utils::uuid_serde` sub-module path for a UUID-containing type,
/// or `None` if the type is not UUID-based.
fn uuid_serde_path(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(p) => {
            let seg = p
                .path
                .segments
                .last()?;
            if seg.ident == "Uuid" {
                return Some("remux_utils::uuid_serde".into());
            }
            if seg.ident == "Option" {
                let inner = first_generic_type(&seg.arguments)?;
                if is_plain_uuid(inner) {
                    return Some("remux_utils::uuid_serde::opt".into());
                }
                if is_vec_uuid(inner) {
                    return Some("remux_utils::uuid_serde::opt_vec".into());
                }
            }
            if seg.ident == "Vec" {
                let inner = first_generic_type(&seg.arguments)?;
                if is_plain_uuid(inner) {
                    return Some("remux_utils::uuid_serde::vec".into());
                }
            }
            None
        }
        _ => None,
    }
}

fn is_plain_uuid(ty: &syn::Type) -> bool {
    if let syn::Type::Path(p) = ty {
        if let Some(seg) = p
            .path
            .segments
            .last()
        {
            return seg.ident == "Uuid";
        }
    }
    false
}

fn is_vec_uuid(ty: &syn::Type) -> bool {
    if let syn::Type::Path(p) = ty {
        if let Some(seg) = p
            .path
            .segments
            .last()
        {
            if seg.ident == "Vec" {
                if let Some(inner) = first_generic_type(&seg.arguments) {
                    return is_plain_uuid(inner);
                }
            }
        }
    }
    false
}

fn first_generic_type(args: &syn::PathArguments) -> Option<&syn::Type> {
    if let syn::PathArguments::AngleBracketed(ab) = args {
        if let Some(syn::GenericArgument::Type(ty)) = ab
            .args
            .first()
        {
            return Some(ty);
        }
    }
    None
}
