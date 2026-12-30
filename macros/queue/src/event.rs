use proc_macro2::TokenStream;
use quote::quote;
use std::collections::HashSet;
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Fields, Ident, LitStr, Visibility};

pub(crate) fn expand(event: DeriveInput) -> syn::Result<TokenStream> {
    let options = Options::parse(&event)?;
    let at_dispatch = options.at_dispatch;
    let name = &event.ident;
    let (impl_generics, type_generics, where_clause) = event.generics.split_for_impl();
    if at_dispatch && (!event.generics.params.is_empty() || where_clause.is_some()) {
        return Err(syn::Error::new_spanned(
            &event.generics,
            "`#[event(at_dispatch)]` requires an event type without generic parameters",
        ));
    }
    let predicates = where_clause.map(|clause| &clause.predicates);
    let marker = at_dispatch.then(|| {
        quote! {
            ::laravel::__inventory::submit! {
                ::laravel::event::__AtDispatch {
                    type_id: || ::std::any::TypeId::of::<#name>(),
                }
            }
        }
    });
    let broadcast = match options.broadcast {
        Some(broadcast) => broadcast.expand(&event)?,
        None => {
            if let Data::Struct(data) = &event.data {
                for field in &data.fields {
                    for attribute in &field.attrs {
                        if attribute.path().is_ident("event") {
                            return Err(syn::Error::new_spanned(
                                attribute,
                                "field event options require broadcasting",
                            ));
                        }
                    }
                }
            }
            TokenStream::new()
        }
    };

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #name #type_generics
        where
            Self: ::std::marker::Send + ::std::marker::Sync + 'static,
            #predicates
        {
            /// Dispatch this event to its listeners, awaiting each listener in turn.
            ///
            /// To learn more, see [`laravel::event::dispatch`](::laravel::event::dispatch).
            #[track_caller]
            pub fn dispatch(self) -> impl ::std::future::Future<Output = ::laravel::Result<()>> + ::std::marker::Send {
                ::laravel::event::dispatch(self)
            }

            /// Dispatch this event in a background task, without waiting for its listeners.
            ///
            /// To learn more, see [`laravel::event::dispatch_background`](::laravel::event::dispatch_background).
            #[track_caller]
            pub fn dispatch_background(self) -> ::laravel::Result<()> {
                ::laravel::event::dispatch_background(self)
            }
        }

        #marker
        #broadcast
    })
}

#[derive(Default)]
struct Options {
    at_dispatch: bool,
    broadcast: Option<Broadcast>,
}

impl Options {
    fn parse(event: &DeriveInput) -> syn::Result<Self> {
        let mut options = Self::default();
        for attribute in event
            .attrs
            .iter()
            .filter(|attribute| attribute.path().is_ident("event"))
        {
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("at_dispatch") {
                    if options.at_dispatch {
                        return Err(meta.error("duplicate `at_dispatch`"));
                    }
                    options.at_dispatch = true;
                } else if meta.path.is_ident("broadcast") {
                    if options.broadcast.is_some() {
                        return Err(meta.error("duplicate `broadcast`"));
                    }
                    let mut broadcast = Broadcast {
                        immediately: false,
                        channels: Vec::new(),
                        name: None,
                    };
                    if meta.input.peek(syn::token::Paren) {
                        meta.parse_nested_meta(|channel| {
                            if channel.path.is_ident("immediately") {
                                if broadcast.immediately {
                                    return Err(channel.error("duplicate `immediately`"));
                                }
                                broadcast.immediately = true;
                            } else if channel.path.is_ident("name") {
                                if broadcast.name.is_some() {
                                    return Err(channel.error("duplicate broadcast `name`"));
                                }
                                broadcast.name = Some(channel.value()?.parse()?);
                            } else if channel.path.is_ident("public")
                                || channel.path.is_ident("private")
                                || channel.path.is_ident("presence")
                            {
                                let kind = channel.path.get_ident().expect("the path is a channel kind").clone();
                                broadcast.channels.push((kind, channel.value()?.parse()?));
                            } else {
                                return Err(channel.error("expected `public`, `private`, `presence`, `name`, or `immediately`"));
                            }
                            Ok(())
                        })?;
                        if broadcast.channels.is_empty() && broadcast.name.is_some() {
                            return Err(meta.error("broadcast `name` requires at least one channel; a manual implementation names itself with `broadcast_as`"));
                        }
                    }
                    options.broadcast = Some(broadcast);
                } else {
                    return Err(meta.error("expected `at_dispatch` or `broadcast`"));
                }
                Ok(())
            })?;
        }
        Ok(options)
    }
}

struct Broadcast {
    immediately: bool,
    channels: Vec<(Ident, LitStr)>,
    name: Option<LitStr>,
}

impl Broadcast {
    fn expand(&self, event: &DeriveInput) -> syn::Result<TokenStream> {
        if !event.generics.params.is_empty() || event.generics.where_clause.is_some() {
            return Err(syn::Error::new_spanned(
                &event.generics,
                "broadcast events require a type without generic parameters",
            ));
        }
        let fields = match &event.data {
            Data::Struct(data) if matches!(data.fields, Fields::Named(_) | Fields::Unit) => &data.fields,
            _ => {
                return Err(syn::Error::new_spanned(
                    event,
                    "broadcast events require a named-field or unit struct",
                ));
            }
        };
        let mut payload = Vec::new();
        let mut keys = HashSet::new();
        for field in fields {
            let mut skip = false;
            let mut rename: Option<LitStr> = None;
            for attribute in field
                .attrs
                .iter()
                .filter(|attribute| attribute.path().is_ident("event"))
            {
                attribute.parse_nested_meta(|meta| {
                    if meta.path.is_ident("skip") {
                        if skip {
                            return Err(meta.error("duplicate `skip`"));
                        }
                        skip = true;
                    } else if meta.path.is_ident("rename") {
                        if rename.is_some() {
                            return Err(meta.error("duplicate `rename`"));
                        }
                        rename = Some(meta.value()?.parse()?);
                    } else {
                        return Err(meta.error("expected field option `skip` or `rename`"));
                    }
                    Ok(())
                })?;
            }
            if skip && rename.is_some() {
                return Err(syn::Error::new_spanned(field, "`skip` and `rename` cannot be combined"));
            }
            if skip || !matches!(field.vis, Visibility::Public(_)) {
                continue;
            }
            let ident = field.ident.as_ref().expect("broadcast events have named fields");
            let key = rename.unwrap_or_else(|| LitStr::new(&ident.unraw().to_string(), ident.span()));
            if !keys.insert(key.value()) {
                return Err(syn::Error::new_spanned(key, "duplicate broadcast payload key"));
            }
            payload.push(quote! {
                payload.insert(::std::string::String::from(#key), ::laravel::broadcast::__serde_json::to_value(&self.#ident)?);
            });
        }
        let mutable = (!payload.is_empty()).then(|| quote! { mut });
        let name = &event.ident;
        let default_name = LitStr::new(&name.unraw().to_string(), name.span());
        let broadcast_name = self.name.as_ref().unwrap_or(&default_name);
        let immediately = self.immediately;
        let channels = self
            .channels
            .iter()
            .map(|(kind, template)| {
                let formatted = channel_template(template, fields)?;
                Ok(quote! { ::laravel::broadcast::Channel::#kind(#formatted)? })
            })
            .collect::<syn::Result<Vec<_>>>()?;
        let implementation = (!channels.is_empty()).then(|| {
            quote! {
                #[automatically_derived]
                impl ::laravel::broadcast::Broadcast for #name {
                    fn broadcast_on(&self) -> ::laravel::Result<::std::vec::Vec<::laravel::broadcast::Channel>> {
                        ::laravel::Result::Ok(::std::vec![#(#channels),*])
                    }
                }
            }
        });

        Ok(quote! {
            #[automatically_derived]
            impl ::laravel::broadcast::__Event for #name {
                const __NAME: &'static str = #broadcast_name;

                fn __payload(&self) -> ::laravel::Result<::laravel::broadcast::__serde_json::Value> {
                    let #mutable payload = ::laravel::broadcast::__serde_json::Map::new();
                    #(#payload)*
                    ::laravel::Result::Ok(::laravel::broadcast::__serde_json::Value::Object(payload))
                }
            }
            #implementation
            ::laravel::__inventory::submit! {
                ::laravel::broadcast::__Registration::new::<#name>(#immediately)
            }
        })
    }
}

fn channel_template(template: &LitStr, fields: &Fields) -> syn::Result<TokenStream> {
    let value = template.value();
    let mut chars = value.chars().peekable();
    let mut format = String::new();
    let mut arguments = Vec::new();
    while let Some(character) = chars.next() {
        match character {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                format.push_str("{{");
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                format.push_str("}}");
            }
            '{' => {
                let mut field_name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some('{') | None => {
                            return Err(syn::Error::new_spanned(
                                template,
                                "unclosed channel placeholder; use `{{` and `}}` for literal braces",
                            ));
                        }
                        Some(character) => field_name.push(character),
                    }
                }
                let field = fields.iter().filter_map(|field| field.ident.as_ref()).find(|ident| {
                    ident.unraw() == field_name
                }).ok_or_else(|| syn::Error::new_spanned(template, format!("unknown channel field `{field_name}`; expected a named field without formatting specifiers")))?;
                format.push_str("{}");
                arguments.push(quote! { (&::laravel::broadcast::__placeholder::Part(&self.#field)).part() });
            }
            '}' => {
                return Err(syn::Error::new_spanned(
                    template,
                    "unmatched `}` in channel template; use `}}` for a literal brace",
                ));
            }
            character => format.push(character),
        }
    }
    let format = LitStr::new(&format, template.span());
    Ok(quote! {{
        #[allow(unused_imports)]
        use ::laravel::broadcast::__placeholder::{DisplayPart as _, RoutePart as _};
        ::std::format!(#format #(, #arguments)*)
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_events_cant_run_their_listeners_in_the_transaction() {
        for input in [
            "#[event(at_dispatch)] struct Example<T>(T);",
            "#[event(at_dispatch)] struct Example<'a>(&'a str);",
        ] {
            let error = expand(syn::parse_str(input).unwrap()).unwrap_err();
            assert!(error.to_string().contains("without generic parameters"), "{error}");
        }
        assert!(expand(syn::parse_str("struct Example<T>(T);").unwrap()).is_ok());
    }

    fn generated(input: &str) -> String {
        let output = expand(syn::parse_str(input).unwrap()).unwrap();
        syn::parse2::<syn::File>(output.clone()).unwrap();
        output.to_string()
    }

    #[test]
    fn unit_and_empty_named_events_generate_empty_payloads() {
        for shape in ["struct Example;", "struct Example {}"] {
            let output = generated(&format!(
                "#[event(broadcast(public = \"updates\", immediately))] {shape}"
            ));
            assert!(output.contains("__Registration :: new :: < Example > (true)"));
            assert!(output.contains("Value :: Object (payload)"));
            assert!(!output.contains("let mut payload"));
            assert!(output.contains("const __NAME : & 'static str = \"Example\""));
        }
    }

    #[test]
    fn channel_templates_escape_braces_and_borrow_fields() {
        let event: DeriveInput = syn::parse_str("struct Example { id: String, r#type: String }").unwrap();
        let Data::Struct(data) = event.data else { panic!() };
        let template = LitStr::new("{{room}}.{{{id}}}.{type}.{id}", proc_macro2::Span::call_site());
        let output = channel_template(&template, &data.fields).unwrap().to_string();
        syn::parse2::<syn::Expr>(channel_template(&template, &data.fields).unwrap()).unwrap();
        assert_eq!(
            output,
            quote! {{
                #[allow(unused_imports)]
                use ::laravel::broadcast::__placeholder::{DisplayPart as _, RoutePart as _};
                ::std::format!(
                    "{{room}}.{{{}}}.{}.{}",
                    (&::laravel::broadcast::__placeholder::Part(&self.id)).part(),
                    (&::laravel::broadcast::__placeholder::Part(&self.r#type)).part(),
                    (&::laravel::broadcast::__placeholder::Part(&self.id)).part()
                )
            }}
            .to_string()
        );
    }

    #[test]
    fn invalid_options_are_errors() {
        for (options, expected) in [
            ("in_transacton", "expected `at_dispatch`"),
            ("broadcast, broadcast", "duplicate"),
            ("broadcast(immediately, immediately)", "duplicate"),
            ("at_dispatch, at_dispatch", "duplicate"),
            ("broadcast()", "expected nested attribute"),
            ("broadcast(name = \"custom\")", "requires at least one channel"),
            (
                "broadcast(immediately, name = \"custom\")",
                "requires at least one channel",
            ),
            ("broadcast(public = \"a\", name = \"a\", name = \"b\")", "duplicate"),
            ("broadcast(with = \"payload\")", "expected `public`"),
            ("broadcast(public = 5)", "expected string literal"),
            ("broadcast = true", "expected `,`"),
            ("broadcast(public = \"{missing}\")", "unknown channel field"),
            ("broadcast(public = \"{id:?}\")", "unknown channel field"),
            ("broadcast(public = \"{id\")", "unclosed channel placeholder"),
            ("broadcast(public = \"id}\")", "unmatched `}`"),
        ] {
            let input = format!("#[event({options})] struct Example {{ pub id: u64 }}");
            let error = expand(syn::parse_str(&input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(expected), "{input}: {error}");
        }
    }

    #[test]
    fn invalid_field_options_and_payload_collisions_are_errors() {
        for (fields, expected) in [
            ("#[event(skip, skip)] pub id: u64", "duplicate `skip`"),
            (
                "#[event(rename = \"a\", rename = \"b\")] pub id: u64",
                "duplicate `rename`",
            ),
            ("#[event(skip, rename = \"a\")] pub id: u64", "cannot be combined"),
            ("#[event(skip = true)] pub id: u64", "expected `,`"),
            ("#[event(rename = 1)] pub id: u64", "expected string literal"),
            ("#[event(unknown)] pub id: u64", "expected field option"),
            (
                "#[event(rename = \"id\")] pub other: u64, pub id: u64",
                "duplicate broadcast payload key",
            ),
            (
                "#[event(rename = \"x\")] pub a: u64, #[event(rename = \"x\")] pub b: u64",
                "duplicate broadcast payload key",
            ),
        ] {
            let input = format!("#[event(broadcast)] struct Example {{ {fields} }}");
            let error = expand(syn::parse_str(&input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(expected), "{input}: {error}");
        }
        assert!(expand(syn::parse_str("struct Example { #[event(skip)] pub id: u64 }").unwrap()).is_err());
        generated(
            r#"#[event(broadcast)] struct Example {
            #[event(rename = "same")] hidden: u64,
            #[event(rename = "same")] pub visible: u64,
            #[event(skip)] pub same: u64,
        }"#,
        );
    }

    #[test]
    fn broadcast_rejects_generics_and_unsupported_shapes() {
        for shape in [
            "struct Example<T> { pub value: T }",
            "struct Example<'a> { pub value: &'a str }",
            "struct Example<const N: usize> { pub value: [u8; N] }",
            "struct Example(u64);",
            "enum Example { Value }",
            "union Example { value: u64 }",
        ] {
            let input = format!("#[event(broadcast)] {shape}");
            assert!(expand(syn::parse_str(&input).unwrap()).is_err(), "{input}");
        }
        let output = generated("struct Example<T> where T: Send { value: T }");
        assert!(output.contains("impl < T > Example < T >"));
        assert!(!output.contains(":: broadcast"));
    }
}
