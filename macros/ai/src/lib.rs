//! Laravel for Rust's procedural macros for the AI SDK, re-exported by `laravel-rust`:
//!
//! - `#[derive(laravel::ai::Schema)]`
//! - `#[derive(laravel::ai::Choice)]`
//! - `#[derive(laravel::ai::Classify)]`
//! - `#[laravel::ai::agent]`
//! - `#[laravel::ai::tool]`
//! - `laravel::ai::tools![...]`
//! - `laravel::ai::tables!()`

mod agent;
mod classify;
mod schema;
mod tool;

use laravel_rust_macro_support::{attribute, expand};
use proc_macro::TokenStream;
use quote::quote;
use syn::parse::Nothing;
use syn::punctuated::Punctuated;
use syn::{Expr, Token};

#[proc_macro_derive(Schema, attributes(validate, serde))]
pub fn derive_schema(input: TokenStream) -> TokenStream {
    expand(input, schema::expand)
}

#[proc_macro_derive(Choice, attributes(choice, serde))]
pub fn derive_choice(input: TokenStream) -> TokenStream {
    expand(input, classify::expand_choice)
}

#[proc_macro_derive(Classify, attributes(classify, ask, score))]
pub fn derive_classify(input: TokenStream) -> TokenStream {
    expand(input, classify::expand_classify)
}

#[proc_macro_attribute]
pub fn agent(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[agent]` goes on a `struct` or an `impl Agent for ..` block",
        agent::expand,
    )
}

#[proc_macro_attribute]
pub fn tool(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(args, input, "`#[tool]` goes on an async function", tool::expand)
}

#[proc_macro]
pub fn tools(input: TokenStream) -> TokenStream {
    expand(input, |input: ToolListInput| Ok(expand_tool_list(input.items)))
}

#[proc_macro]
pub fn tables(input: TokenStream) -> TokenStream {
    expand(input, |Nothing| Ok(expand_tables()))
}

struct ToolListInput {
    items: Punctuated<Expr, Token![,]>,
}

impl syn::parse::Parse for ToolListInput {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        Ok(Self {
            items: Punctuated::parse_terminated(input)?,
        })
    }
}

pub(crate) fn expand_tool_list(items: impl IntoIterator<Item = Expr>) -> proc_macro2::TokenStream {
    let mut chain = quote! { ::laravel::ai::Tools::new() };
    for expr in items {
        let built = match expr {
            Expr::Path(path) if path.attrs.is_empty() && path.qself.is_none() => {
                quote! { <#path as ::laravel::ai::__ToolFactory<_>>::build() }
            }
            other => {
                quote! { ::laravel::ai::IntoTool::into_tool(#other) }
            }
        };
        chain = quote! { #chain.with(#built) };
    }
    chain
}

fn expand_tables() -> proc_macro2::TokenStream {
    quote! {
        pub async fn migrate(tx: &mut ::laravel::db::Transaction<'_>) -> ::laravel::Result<()> {
            tx.schema()
                .create("agent_conversations", |table| {
                    table.string("id").length(36).primary();
                    table.string("participant_type");
                    table.string("participant_id");
                    table.string("title");
                    table.long_text("meta").nullable();
                    table.timestamp("created_at");
                    table.timestamp("updated_at");

                    table
                        .index(["participant_type", "participant_id", "updated_at"])
                        .name("agent_conversations_participant_index");
                    table.index(["updated_at"]);
                })
                .await?;

            tx.schema()
                .create("agent_conversation_messages", |table| {
                    table.id();
                    table.string("conversation_id").length(36);
                    table.string("agent");
                    table.string("role").length(32);
                    table.string("status").length(32);
                    table.long_text("content");
                    table.long_text("payload");
                    table.long_text("usage").nullable();
                    table.long_text("meta").nullable();
                    table.timestamp("created_at");

                    table.index(["conversation_id", "id"]);
                    table
                        .index(["conversation_id", "status", "created_at"])
                        .name("agent_conversation_messages_status_index");
                })
                .await
        }
    }
}
