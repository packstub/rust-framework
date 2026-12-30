//! Migrations for the tables the framework's database drivers use. Each macro defines the `migrate`
//! function of the migration file it's in.

use proc_macro2::TokenStream;
use quote::quote;

/// The tables of the `database` cache store.
pub(crate) fn cache() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("cache", |table| {
                table.string("key").primary();
                table.medium_text("value");
                table.timestamp("expiration").index();
            })
            .await?;

        tx.schema()
            .create("cache_locks", |table| {
                table.string("key").primary();
                table.string("owner");
                table.timestamp("expiration").index();
            })
            .await
    })
}

/// The tables of the `database` queue driver, failed jobs, and job batches.
pub(crate) fn queue() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("jobs", |table| {
                table.id();
                table.string("queue");
                table.long_text("payload");
                table.integer("attempts").default(0);
                table.timestamp("reserved_at").nullable();
                table.timestamp("available_at");
                table.timestamp("created_at");

                table.index(["queue", "id"]);
            })
            .await?;

        tx.schema()
            .create("failed_jobs", |table| {
                table.id();
                table.string("job_id").length(36).unique();
                table.string("connection");
                table.string("queue");
                table.long_text("payload");
                table.long_text("error");
                table.timestamp("failed_at");

                table.index(["connection", "queue", "failed_at"]);
            })
            .await?;

        tx.schema()
            .create("job_batches", |table| {
                table.string("id").length(36).primary();
                table.string("name").nullable();
                table.integer("total_jobs");
                table.integer("pending_jobs");
                table.integer("failed_jobs");
                table.long_text("options");
                table.timestamp("created_at");
                table.timestamp("cancelled_at").nullable();
                table.timestamp("finished_at").nullable();
            })
            .await?;

        tx.schema()
            .create("job_batch_jobs", |table| {
                table.string("batch_id").length(36);
                table.string("job_id").length(36);
                table.string("status").length(16);

                table.primary(["batch_id", "job_id"]);
            })
            .await
    })
}

/// Personal access tokens for the session guard's users.
pub(crate) fn tokens() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("personal_access_tokens", |table| {
                table.id();
                table.foreign_id("user_id").index().constrained().cascade_on_delete();
                table.string("name");
                table.string("token").length(64);
                table.text("scopes");
                table.timestamp("last_used_at").nullable();
                table.timestamp("expires_at").nullable().index();
                table.timestamp("created_at");
            })
            .await
    })
}

/// The table of the `database` session driver.
pub(crate) fn session() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("sessions", |table| {
                table.string("id").primary();
                table.foreign_id("user_id").nullable().index();
                table.string("ip_address").length(45).nullable();
                table.text("user_agent").nullable();
                table.long_text("payload");
                table.timestamp("last_activity").index();
            })
            .await
    })
}

/// The table of the `database` feature flag store.
pub(crate) fn feature() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("features", |table| {
                table.id();
                table.string("name");
                table.string("scope");
                table.text("value");
                table.timestamps();

                table.unique(["name", "scope"]);
            })
            .await
    })
}

/// The tables of the `database` workflow store.
pub(crate) fn workflow() -> TokenStream {
    migration(quote! {
        tx.schema()
            .create("workflow_runs", |table| {
                table.string("id").length(36).primary();
                table.string("workflow");
                table.long_text("input");
                table.long_text("context");
                table.string("connection");
                table.string("queue");
                table.string("status").length(16);
                table.long_text("output").nullable();
                table.text("error").nullable();
                table.timestamp("wake_at").nullable();
                table.timestamp("leased_until").nullable();
                table.string("lease_token").length(36).nullable();
                table.timestamp("created_at");
                table.timestamp("finished_at").nullable();
                table.string("unique_key").nullable().unique();
                table.boolean("purge_data").default(false);

                table.index(["workflow", "id"]);
                table.index(["status", "wake_at"]);
                table.index("finished_at");
            })
            .await?;

        tx.schema()
            .create("workflow_steps", |table| {
                table.id();
                table.string("run_id").length(36);
                table.string("kind").length(8);
                table.string("name");
                table.string("status").length(16);
                table.integer("tries");
                table.long_text("output").nullable();
                table.text("error").nullable();
                table.timestamp("wake_at").nullable();
                table.timestamp("started_at");
                table.timestamp("finished_at").nullable();

                table.unique(["run_id", "kind", "name"]);
            })
            .await?;

        tx.schema()
            .create("workflow_waits", |table| {
                table.string("token").primary();
                table.string("run_id").length(36);
                table.integer("number").nullable();
                table.timestamp("resumed_at").nullable();

                table.index("run_id");
            })
            .await?;

        tx.schema()
            .create("workflow_resumes", |table| {
                table.string("run_id").length(36);
                table.string("token");
                table.big_integer("number");
                table.long_text("value");
                table.timestamp("created_at");

                table.primary(["run_id", "token", "number"]);
            })
            .await?;

        tx.schema()
            .create("workflow_attributes", |table| {
                table.string("run_id").length(36);
                table.string("name");
                table.string("value");

                table.primary(["run_id", "name"]);
                table.index(["name", "value"]);
            })
            .await
    })
}

fn migration(body: TokenStream) -> TokenStream {
    quote! {
        pub async fn migrate(tx: &mut ::laravel::db::Transaction<'_>) -> ::laravel::Result<()> {
            #body
        }
    }
}
