use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{ItemImpl, Meta, ReturnType, Token};

use crate::queue::{self, Provided};
use crate::syntax;

#[derive(Default)]
pub(crate) struct Options {
    name: Option<syn::LitStr>,
    queue: Option<syn::LitStr>,
}

impl Parse for Options {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut options = Self::default();
        for option in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            let Meta::NameValue(option) = option else {
                return Err(syn::Error::new_spanned(
                    option,
                    "expected an option such as `queue = \"workflows\"`: `name` or `queue`",
                ));
            };
            let key = option.path.get_ident().map(ToString::to_string).unwrap_or_default();
            let slot = match key.as_str() {
                "name" => &mut options.name,
                "queue" => &mut options.queue,
                _ => {
                    return Err(syn::Error::new_spanned(
                        &option.path,
                        "unknown workflow option: expected `name` or `queue`",
                    ));
                }
            };
            if slot.is_some() {
                return Err(syn::Error::new_spanned(&option.path, format!("`{key}` is given twice")));
            }
            *slot = Some(syntax::string(&option.value, &key)?);
        }

        Ok(options)
    }
}

pub(crate) fn expand(options: Options, implementation: ItemImpl) -> syn::Result<TokenStream> {
    let ident = syntax::inherent_impl(&implementation, "workflow")?;
    let ty = &implementation.self_ty;
    let owner = quote!(<Self as ::laravel::workflow::Workflow>::NAME);

    let handler = syntax::consuming_method(&implementation, "handle")?.ok_or_else(|| {
        syn::Error::new_spanned(&implementation.self_ty, "a workflow requires an async `handle` method")
    })?;
    let signature = &handler.sig;
    let queue::Arguments {
        resolve,
        values,
        resolved,
    } = queue::method_arguments(
        signature,
        &[Provided::Run],
        &owner,
        "`handle` takes an `&Run`, `Inject<T>` services and `Section<T>` config sections: a workflow's input belongs in its fields",
    )?;
    let output_span = syntax::output_span(signature);
    let returned = match &signature.output {
        ReturnType::Type(_, output) => quote!(#output),
        ReturnType::Default => quote!(()),
    };
    let output = quote_spanned! {output_span=> <#returned as ::laravel::workflow::__WorkflowResult>::Output };
    let result = quote_spanned! {output_span=> ::laravel::workflow::__WorkflowResult::into_result(__laravel_output) };

    let failed = if let Some(method) = syntax::consuming_method(&implementation, "failed")? {
        let call = queue::call(
            quote!(<#ty>::failed),
            quote!(self),
            &method.sig,
            &[Provided::Error],
            owner,
            "`failed` takes an `&laravel::Error`, `Inject<T>` services and `Section<T>` config sections",
        )?;
        quote! {
            async fn failed(self, __laravel_error: &::laravel::Error) -> ::laravel::Result<()> {
                #call
            }
        }
    } else {
        TokenStream::new()
    };

    let name = syntax::registered_name(options.name.as_ref(), ident);
    let queue = options.queue.map(|queue| {
        quote! {
            fn queue() -> ::std::option::Option<&'static str> {
                ::std::option::Option::Some(#queue)
            }
        }
    });

    Ok(quote! {
        #implementation

        impl ::laravel::workflow::Workflow for #ty {
            const NAME: &'static str = #name;

            type Output = #output;

            #queue

            async fn handle(self, __laravel_run: &::laravel::workflow::Run) -> ::laravel::Result<Self::Output> {
                let (#(#resolved,)*) = __laravel_run
                    .__prepare(async {
                        #(#resolve)*
                        ::std::result::Result::Ok::<_, ::laravel::Error>((#(#resolved,)*))
                    })
                    .await?;
                let __laravel_output = <#ty>::handle(self, #(#values),*).await;
                #result
            }

            #failed
        }

        impl #ty {
            /// Start a run of this workflow.
            ///
            /// Await the returned start to save the run and queue its first advance. To learn more, see
            /// [`laravel::workflow::Workflow::start`](::laravel::workflow::Workflow::start).
            #[track_caller]
            pub fn start(self) -> ::laravel::workflow::PendingStart<Self> {
                <Self as ::laravel::workflow::Workflow>::start(self)
            }
        }

        ::laravel::__inventory::submit! {
            ::laravel::workflow::__Registration::new::<#ty>()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(options: &str, input: &str) -> String {
        let options = match syn::parse_str::<Options>(options) {
            Ok(options) => options,
            Err(error) => return error.to_string(),
        };
        expand(options, syn::parse_str(input).unwrap()).unwrap_err().to_string()
    }

    #[test]
    fn invalid_workflows_have_actionable_errors() {
        for (options, input, expected) in [
            ("", "impl Example {}", "requires an async `handle`"),
            (
                "",
                "impl Example { async fn handle(&self, run: &Run) {} }",
                "consume `self`",
            ),
            (
                "",
                "impl Example { async fn handle(self, id: i64) {} }",
                "belongs in its fields",
            ),
            (
                "",
                "impl Example { async fn handle(self, a: &Run, b: &Run) {} }",
                "at most one `&Run`",
            ),
            (
                "",
                "impl Workflow for Example { async fn handle(self) {} }",
                "inherent impl",
            ),
            (
                "tries = 3",
                "impl Example { async fn handle(self) {} }",
                "unknown workflow option",
            ),
            (
                "queue = workflows",
                "impl Example { async fn handle(self) {} }",
                "is a string",
            ),
            (
                "name = \"a\", name = \"b\"",
                "impl Example { async fn handle(self) {} }",
                "given twice",
            ),
        ] {
            let error = error(options, input);
            assert!(error.contains(expected), "{options} {input}: {error}");
        }
    }
}
