use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures_util::future::try_join_all;

use super::store::{Store, not_an_integer, overflow};
use crate::config::cache::RedisStore as RedisStoreConfig;
use crate::error::{Error, Result};
use crate::redis::client::{ExistenceCheck, RedisError, Script, SetExpiry, SetOptions};
use crate::redis::{Commands, Connection, RedisManager, milliseconds};

pub(super) struct RedisStore {
    redis: Arc<RedisManager>,
    connection: String,
    lock_connection: String,
}

static INCREMENT: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('exists', KEYS[1]) == 1 then return redis.call('incrby', KEYS[1], ARGV[1]) end
        return false",
    )
});

static INCREMENT_OR_ADD: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"redis.call('set', KEYS[1], 0, 'NX', 'PX', ARGV[2])
        return redis.call('incrby', KEYS[1], ARGV[1])",
    )
});

static COMPARE_AND_SWAP: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"local current = redis.call('get', KEYS[1])
        if (ARGV[1] == '1' and current == ARGV[2]) or (ARGV[1] == '0' and not current) then
            redis.call('set', KEYS[1], ARGV[3], 'PX', ARGV[4])
            return 1
        end
        return 0",
    )
});

static RELEASE_LOCK: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('get', KEYS[1]) == ARGV[1] then return redis.call('del', KEYS[1]) end
        return 0",
    )
});

static REFRESH_LOCK: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r"if redis.call('get', KEYS[1]) == ARGV[1] then return redis.call('pexpire', KEYS[1], ARGV[2]) end
        return 0",
    )
});

impl RedisStore {
    pub(super) fn new(redis: Arc<RedisManager>, config: &RedisStoreConfig) -> Self {
        Self {
            redis,
            connection: config.connection.clone(),
            lock_connection: config.lock_connection.clone(),
        }
    }

    fn connection(&self) -> Result<Connection> {
        self.redis.connection(&self.connection)
    }

    fn lock_connection(&self) -> Result<Connection> {
        self.redis.connection(&self.lock_connection)
    }

    fn failed(&self) -> impl FnOnce(RedisError) -> Error + '_ {
        |error| connection_failed(&self.connection, error)
    }

    fn lock_failed(&self) -> impl FnOnce(RedisError) -> Error + '_ {
        |error| connection_failed(&self.lock_connection, error)
    }
}

fn connection_failed(connection: &str, error: RedisError) -> Error {
    Error::from(error).context(format!("Redis connection `{connection}` failed"))
}

/// A counter's error: the store's own error when the value isn't an integer or would overflow,
/// since Redis works, otherwise the connection's error.
fn counter_error(connection: &str, key: &str, error: RedisError) -> Error {
    let detail = error.detail().unwrap_or_default();
    if detail.contains("not an integer") {
        not_an_integer(key)
    } else if detail.contains("overflow") {
        overflow(key)
    } else {
        connection_failed(connection, error)
    }
}

fn only_new(ttl: Duration) -> SetOptions {
    SetOptions::default()
        .conditional_set(ExistenceCheck::NX)
        .with_expiration(SetExpiry::PX(milliseconds(ttl)))
}

impl Store for RedisStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        self.connection()?.get(key).await.map_err(self.failed())
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        self.connection()?
            .pset_ex(key, value, milliseconds(ttl))
            .await
            .map_err(self.failed())
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        let stored = self
            .connection()?
            .set_options(key, value, only_new(ttl))
            .await
            .map_err(self.failed())?;

        Ok(stored.is_some())
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        INCREMENT
            .key(key)
            .arg(by)
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(|error| counter_error(&self.connection, key, error))
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        Ok(self.connection()?.del(key).await.map_err(self.failed())? > 0)
    }

    async fn flush(&self) -> Result<()> {
        self.connection()?.flushdb().await.map_err(self.failed())
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        INCREMENT_OR_ADD
            .key(key)
            .arg(by)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(|error| counter_error(&self.connection, key, error))
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        COMPARE_AND_SWAP
            .key(key)
            .arg(u8::from(current.is_some()))
            .arg(current.unwrap_or_default())
            .arg(new)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.connection()?)
            .await
            .map_err(self.failed())
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        let ttl = i64::try_from(milliseconds(ttl)).unwrap_or(i64::MAX);

        self.connection()?.pexpire(key, ttl).await.map_err(self.failed())
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        self.connection()?.mget(keys).await.map_err(self.failed())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        let connection = self.connection()?;
        let ttl = milliseconds(ttl);
        try_join_all(values.into_iter().map(|(key, value)| {
            let mut connection = connection.clone();
            async move { connection.pset_ex(key, value, ttl).await }
        }))
        .await
        .map_err(self.failed())?;

        Ok(())
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let acquired = self
            .lock_connection()?
            .set_options(name, owner, only_new(ttl))
            .await
            .map_err(self.lock_failed())?;

        Ok(acquired.is_some())
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        RELEASE_LOCK
            .key(name)
            .arg(owner)
            .invoke_async(&mut self.lock_connection()?)
            .await
            .map_err(self.lock_failed())
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.lock_connection()?.del(name).await.map_err(self.lock_failed())?;

        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        REFRESH_LOCK
            .key(name)
            .arg(owner)
            .arg(milliseconds(ttl))
            .invoke_async(&mut self.lock_connection()?)
            .await
            .map_err(self.lock_failed())
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        self.lock_connection()?.get(name).await.map_err(self.lock_failed())
    }
}
