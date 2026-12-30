use futures_util::future::BoxFuture;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use super::{Credential, PersonalAccessToken, TokenInsert, TokenStore};
use crate::console::{Commands, Console, clap};
use crate::db::{self, Builder, FromRow, Row, col, values};
use crate::error::Result;

const TABLE: &str = "personal_access_tokens";
const COLUMNS: [&str; 6] = ["id", "name", "scopes", "last_used_at", "expires_at", "created_at"];

fn tokens() -> Builder {
    // A replica may still have a token its owner just revoked...
    db::table(TABLE).use_write_connection()
}

fn owned(user_id: &Value) -> Builder {
    tokens().filter(col("user_id").eq(db::user_id_value(user_id)))
}

pub(crate) struct DatabaseTokens;

impl TokenStore for DatabaseTokens {
    fn insert(&self, token: TokenInsert) -> BoxFuture<'_, Result<PersonalAccessToken>> {
        Box::pin(async move {
            let connection = db::default_connection()?;
            let precision = connection.configuration().time_precision;
            let created_at = db::truncate_timestamp(token.created_at, precision);
            let expires_at = token.expires_at.map(|at| db::truncate_timestamp(at, precision));
            let id = connection
                .table(TABLE)
                .insert_get_id(
                    values! {
                        user_id: db::user_id_value(&token.user_id),
                        name: &token.name,
                        token: token.hash,
                        scopes: serde_json::to_string(&token.scopes)?,
                        expires_at: expires_at,
                        created_at: created_at,
                    },
                    "id",
                )
                .await?;

            Ok(PersonalAccessToken {
                id,
                name: token.name,
                scopes: token.scopes,
                last_used_at: None,
                expires_at,
                created_at,
            })
        })
    }

    fn owned(&self, owner: Value) -> BoxFuture<'_, Result<Vec<PersonalAccessToken>>> {
        Box::pin(async move {
            let records = owned(&owner).select(COLUMNS).order_by("id").get::<Record>().await?;
            Ok(records.into_iter().map(|record| record.0).collect())
        })
    }

    fn find(&self, owner: Value, id: i64) -> BoxFuture<'_, Result<Option<PersonalAccessToken>>> {
        Box::pin(async move {
            let record = owned(&owner)
                .select(COLUMNS)
                .filter(col("id").eq(id))
                .first::<Record>()
                .await?;
            Ok(record.map(|record| record.0))
        })
    }

    fn revoke(&self, id: i64) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            tokens().filter(col("id").eq(id)).delete().await?;
            Ok(())
        })
    }

    fn revoke_all(&self, owner: Value) -> BoxFuture<'_, Result<u64>> {
        Box::pin(owned(&owner).delete())
    }

    fn lookup(&self, id: i64) -> BoxFuture<'_, Result<Option<Credential>>> {
        Box::pin(async move {
            let record = tokens().filter(col("id").eq(id)).first::<StoredCredential>().await?;
            Ok(record.map(|record| record.0))
        })
    }

    fn touch(&self, id: i64, now: Timestamp) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            tokens()
                .filter(col("id").eq(id))
                .update(values! { last_used_at: now })
                .await?;
            Ok(())
        })
    }
}

struct Record(PersonalAccessToken);

impl FromRow for Record {
    fn from_row(row: &Row) -> Result<Self> {
        let scopes: String = row.try_get("scopes")?;

        Ok(Self(PersonalAccessToken {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            scopes: serde_json::from_str::<Vec<String>>(&scopes)?.into_iter().collect(),
            last_used_at: row.try_get("last_used_at")?,
            expires_at: row.try_get("expires_at")?,
            created_at: row.try_get("created_at")?,
        }))
    }
}

struct StoredCredential(Credential);

impl FromRow for StoredCredential {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self(Credential {
            user_id: user_id(row)?,
            hash: row.try_get("token")?,
            token: Record::from_row(row)?.0,
        }))
    }
}

/// The `user_id` column, as JSON, whether it holds integers, UUIDs, or other strings.
fn user_id(row: &Row) -> Result<serde_json::Value> {
    if let Ok(id) = row.try_get::<i64>("user_id") {
        return Ok(id.into());
    }
    if let Ok(id) = row.try_get::<u64>("user_id") {
        return Ok(id.into());
    }
    if let Ok(id) = row.try_get::<uuid::Uuid>("user_id") {
        return Ok(id.to_string().into());
    }

    Ok(row.try_get::<String>("user_id")?.into())
}

pub(crate) fn register_commands(commands: &mut Commands) {
    commands.add::<PruneTokens>();
}

/// Delete expired personal access tokens.
#[derive(clap::Parser)]
#[command(name = "auth:prune-tokens")]
struct PruneTokens {
    /// Delete tokens that expired more than this many hours ago.
    #[arg(long, default_value_t = 24, value_name = "HOURS")]
    hours: u32,
}

#[crate::console::command]
impl PruneTokens {
    async fn handle(self, console: &mut Console) -> Result<()> {
        let before = crate::now()
            .timestamp()
            .checked_sub(SignedDuration::from_hours(i64::from(self.hours)))
            .unwrap_or(Timestamp::MIN);
        let deleted = tokens().filter(col("expires_at").lt(before)).delete().await?;

        match deleted {
            0 => console.info("No expired personal access tokens found."),
            1 => console.success("1 expired personal access token deleted."),
            deleted => console.success(format!("{deleted} expired personal access tokens deleted.")),
        }
        Ok(())
    }
}
