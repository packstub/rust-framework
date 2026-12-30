use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Expr, ExprLit, ExprPath, Fields, Ident, Lit, LitStr};

pub(crate) fn expand(mailable: DeriveInput) -> syn::Result<TokenStream> {
    let options = Options::parse(&mailable)?;
    let name = &mailable.ident;
    let fields = match &mailable.data {
        Data::Struct(data) if matches!(data.fields, Fields::Named(_) | Fields::Unit) => &data.fields,
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "`Mailable` goes on a struct with named fields, or a unit struct",
            ));
        }
    };

    let mut inserts = Vec::new();
    let mut recipients = Vec::new();
    let mut attachments = Vec::new();
    for field in fields {
        let ident = field.ident.as_ref().expect("the struct has named fields");
        let span = field.ty.span();
        let role = Role::parse(field)?;
        if let Role::Attach = role {
            attachments.push(quote_spanned!(span=> .attach(::std::clone::Clone::clone(&self.#ident))));
            continue;
        }

        let key = ident.unraw().to_string();
        // Spanned at the field, so a type that isn't `Serialize` is reported there...
        // Borrowed, since a field may not be `Copy`...
        inserts.push(quote_spanned! {span=>
            #[allow(clippy::needless_borrows_for_generic_args)]
            __laravel_data.insert(#key, &self.#ident);
        });
        if let Role::Recipient(method) = role {
            recipients.push(quote_spanned!(span=> .#method(&self.#ident)));
        }
    }

    let data = if inserts.is_empty() {
        quote!(::laravel::view::ViewData::new())
    } else {
        quote! {{
            let mut __laravel_data = ::laravel::view::ViewData::new();
            #(#inserts)*
            __laravel_data
        }}
    };
    let words = words(&name.unraw().to_string());
    let subject = match options.subject {
        Some(Subject::Function(function)) => quote!(#function(self)),
        Some(Subject::Text(subject)) => {
            let fields = fields.iter().map(|field| &field.ident);
            let values = placeholders(&subject.value()).into_iter().map(|placeholder| {
                let format = LitStr::new(&format!("{{{placeholder}}}"), subject.span());

                quote!((#placeholder, ::std::format!(#format)))
            });
            quote! {{
                #[allow(unused_variables)]
                let Self { #(#fields),* } = self;
                ::laravel::mail::__subject(#subject, ::std::format!(#subject), &[#(#values),*])
            }}
        }
        None => {
            let subject = words.join(" ");
            quote!(::laravel::mail::__subject(#subject, #subject.to_owned(), &[]))
        }
    };
    let body = match (options.view, options.text) {
        (view, None) => {
            let view =
                view.unwrap_or_else(|| LitStr::new(&format!("mail.{}", words.join("-").to_lowercase()), name.span()));
            quote!(let __laravel_message = __laravel_message.view(::laravel::view::view(#view, #data));)
        }
        (None, Some(text)) => {
            quote!(let __laravel_message = __laravel_message.text(::laravel::view::view(#text, #data));)
        }
        (Some(view), Some(text)) => quote! {
            let __laravel_data = #data;
            let __laravel_message = __laravel_message
                .view(::laravel::view::view(#view, ::std::clone::Clone::clone(&__laravel_data)))
                .text(::laravel::view::view(#text, __laravel_data));
        },
    };
    let (impl_generics, type_generics, where_clause) = mailable.generics.split_for_impl();

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics ::laravel::mail::Mailable for #name #type_generics #where_clause {
            fn build(&self) -> ::laravel::Result<::laravel::mail::Message> {
                let __laravel_message = ::laravel::mail::Message::new().subject(#subject) #(#recipients)*;
                #body
                ::std::result::Result::Ok(__laravel_message #(#attachments)*)
            }
        }

        #[automatically_derived]
        impl #impl_generics ::laravel::http::IntoResponse for #name #type_generics #where_clause {
            fn into_response(self) -> ::laravel::http::Response {
                match ::laravel::mail::render(self) {
                    ::std::result::Result::Ok(email) => ::laravel::http::IntoResponse::into_response(email),
                    ::std::result::Result::Err(error) => ::laravel::http::IntoResponse::into_response(error),
                }
            }
        }
    })
}

#[derive(Default)]
struct Options {
    view: Option<LitStr>,
    text: Option<LitStr>,
    subject: Option<Subject>,
}

enum Subject {
    /// The subject itself, with `{field}` placeholders.
    Text(LitStr),
    /// A function that takes the mailable and returns the subject, such as `Self::subject`.
    Function(ExprPath),
}

impl syn::parse::Parse for Subject {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        match input.parse()? {
            Expr::Lit(ExprLit {
                lit: Lit::Str(text), ..
            }) => Ok(Self::Text(text)),
            Expr::Path(function) => Ok(Self::Function(function)),
            other => Err(syn::Error::new_spanned(
                other,
                "`subject` is a string or a function, such as `Self::subject`",
            )),
        }
    }
}

impl Options {
    fn parse(mailable: &DeriveInput) -> syn::Result<Self> {
        let mut options = Self::default();
        for attribute in mailable
            .attrs
            .iter()
            .filter(|attribute| attribute.path().is_ident("mail"))
        {
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("subject") {
                    if options.subject.is_some() {
                        return Err(meta.error("duplicate mail option"));
                    }
                    options.subject = Some(meta.value()?.parse()?);
                    return Ok(());
                }
                let slot = if meta.path.is_ident("view") {
                    &mut options.view
                } else if meta.path.is_ident("text") {
                    &mut options.text
                } else {
                    return Err(meta.error("expected `view`, `text`, or `subject`"));
                };
                if slot.is_some() {
                    return Err(meta.error("duplicate mail option"));
                }
                *slot = Some(meta.value()?.parse()?);
                Ok(())
            })?;
        }

        Ok(options)
    }
}

/// What a field adds to the message besides its view data.
enum Role {
    Data,
    Recipient(Ident),
    Attach,
}

impl Role {
    fn parse(field: &syn::Field) -> syn::Result<Self> {
        let mut role = Self::Data;
        for attribute in field.attrs.iter().filter(|attribute| attribute.path().is_ident("mail")) {
            attribute.parse_nested_meta(|meta| {
                if !matches!(role, Self::Data) {
                    return Err(meta.error("give a field one mail option"));
                }
                role = match meta.path.get_ident() {
                    Some(ident) if ["to", "cc", "bcc", "reply_to"].iter().any(|name| ident == name) => {
                        Self::Recipient(ident.clone())
                    }
                    Some(ident) if ident == "attach" => Self::Attach,
                    _ => return Err(meta.error("expected `to`, `cc`, `bcc`, `reply_to`, or `attach`")),
                };
                Ok(())
            })?;
        }

        Ok(role)
    }
}

/// What's inside the braces of each placeholder of a format string: `id` and `total:.2` for
/// `#{id} costs {total:.2}`.
fn placeholders(format: &str) -> Vec<String> {
    let mut placeholders = Vec::new();
    // `{{` is a literal brace...
    let mut rest = format;
    while let Some(start) = rest.find('{') {
        rest = &rest[start + 1..];
        if let Some(literal) = rest.strip_prefix('{') {
            rest = literal;
        } else if let Some(end) = rest.find('}') {
            placeholders.push(rest[..end].to_owned());
            rest = &rest[end + 1..];
        }
    }

    placeholders
}

/// A type's name split into words: `OrderShipped` is `Order` and `Shipped`, and `HTTPError` is
/// `HTTP` and `Error`.
fn words(name: &str) -> Vec<String> {
    let characters: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    for (index, &character) in characters.iter().enumerate() {
        if character == '_' {
            words.push(String::new());
            continue;
        }
        let previous = index.checked_sub(1).map(|index| characters[index]);
        let next = characters.get(index + 1);
        let starts_word = character.is_uppercase()
            && previous.is_some_and(|previous| {
                previous.is_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_uppercase() && next.is_some_and(|next| next.is_lowercase()))
            });
        match words.last_mut() {
            Some(word) if !starts_word => word.push(character),
            _ => words.push(character.to_string()),
        }
    }
    words.retain(|word| !word.is_empty());

    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_into_words_at_case_changes() {
        for (name, expected) in [
            ("OrderShipped", vec!["Order", "Shipped"]),
            ("HTTPError", vec!["HTTP", "Error"]),
            ("Step2Done", vec!["Step2", "Done"]),
            ("Welcome", vec!["Welcome"]),
            ("Password_Reset", vec!["Password", "Reset"]),
        ] {
            assert_eq!(words(name), expected, "{name}");
        }
    }

    #[test]
    fn placeholders_leave_out_literal_braces() {
        assert_eq!(placeholders("{{{topic}}} costs ${price:.2}"), ["topic", "price:.2"]);
        assert_eq!(placeholders("{{topic}}"), [""; 0]);
    }

    #[test]
    fn invalid_mailables_have_actionable_errors() {
        for (input, message) in [
            ("struct Example(u64);", "named fields, or a unit struct"),
            ("enum Example { A }", "named fields, or a unit struct"),
            (
                "#[mail(layout = \"x\")] struct Example;",
                "expected `view`, `text`, or `subject`",
            ),
            (
                "#[mail(view = \"a\", view = \"b\")] struct Example;",
                "duplicate mail option",
            ),
            (
                "#[mail(subject = \"a\", subject = Self::subject)] struct Example;",
                "duplicate mail option",
            ),
            (
                "#[mail(subject = self.subject())] struct Example;",
                "a string or a function",
            ),
            ("struct Example { #[mail(from)] user: u64 }", "expected `to`, `cc`"),
            ("struct Example { #[mail(to, cc)] user: u64 }", "one mail option"),
        ] {
            let error = expand(syn::parse_str(input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(message), "{input}: {error}");
        }
    }
}
