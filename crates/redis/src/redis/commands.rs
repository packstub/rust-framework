use std::collections::{HashMap, HashSet};

use ::redis::{AsyncTypedCommands, IntegerReplyOrNoOp, ToRedisArgs, ToSingleRedisArg};

use super::default_connection;
use crate::Result;
use crate::time::ZonedDateTimeArithmetic;

fn seconds(ttl: impl Into<ZonedDateTimeArithmetic>) -> u64 {
    let duration = crate::clock::exact_duration(ttl);

    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
}

/// Get the string value of `key` on the default Redis connection, or `None` when the key doesn't exist.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn get<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<Option<String>> {
    Ok(default_connection()?.get(key).await?)
}

/// Set `key` to `value` on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn set<K: ToSingleRedisArg + Send + Sync, V: ToSingleRedisArg + Send + Sync>(key: K, value: V) -> Result<()> {
    Ok(default_connection()?.set(key, value).await?)
}

/// Set `key` to `value` on the default Redis connection, expiring after `ttl` (such as
/// `5.minutes()`).
///
/// Sub-second positive durations round up to one second to match Redis's `SETEX` granularity.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn set_ex<K: ToSingleRedisArg + Send + Sync, V: ToSingleRedisArg + Send + Sync>(
    key: K,
    value: V,
    ttl: impl Into<ZonedDateTimeArithmetic>,
) -> Result<()> {
    Ok(default_connection()?.set_ex(key, value, seconds(ttl)).await?)
}

/// Set `key` to `value` on the default Redis connection only if `key` doesn't already exist.
/// Returns `true` when the key was set.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn set_nx<K: ToSingleRedisArg + Send + Sync, V: ToSingleRedisArg + Send + Sync>(
    key: K,
    value: V,
) -> Result<bool> {
    Ok(default_connection()?.set_nx(key, value).await?)
}

/// Delete one or more keys on the default Redis connection, and return how many were removed.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn del<K: ToRedisArgs + Send + Sync>(key: K) -> Result<usize> {
    Ok(default_connection()?.del(key).await?)
}

/// Return whether one or more keys exist on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn exists<K: ToRedisArgs + Send + Sync>(key: K) -> Result<bool> {
    Ok(default_connection()?.exists(key).await?)
}

/// Make `key` expire after `ttl` (such as `5.minutes()`) on the default Redis connection, and
/// return `true` when the key exists.
///
/// Sub-second positive durations round up to one second to match Redis's `EXPIRE` granularity.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn expire<K: ToSingleRedisArg + Send + Sync>(
    key: K,
    ttl: impl Into<ZonedDateTimeArithmetic>,
) -> Result<bool> {
    let seconds = i64::try_from(seconds(ttl)).unwrap_or(i64::MAX);
    Ok(default_connection()?.expire(key, seconds).await?)
}

/// Return the remaining lifetime of `key` in seconds on the default Redis connection.
///
/// The [`IntegerReplyOrNoOp`](crate::redis::client::IntegerReplyOrNoOp) it returns also says when the key doesn't
/// exist, or exists without a lifetime.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn ttl<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<IntegerReplyOrNoOp> {
    Ok(default_connection()?.ttl(key).await?)
}

/// Increment the integer stored at `key` by `delta` on the default Redis connection and return the new value.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn incr<K: ToSingleRedisArg + Send + Sync, V: ToSingleRedisArg + Send + Sync>(
    key: K,
    delta: V,
) -> Result<isize> {
    Ok(default_connection()?.incr(key, delta).await?)
}

/// Decrement the integer stored at `key` by `delta` on the default Redis connection and return the new value.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn decr<K: ToSingleRedisArg + Send + Sync, V: ToSingleRedisArg + Send + Sync>(
    key: K,
    delta: V,
) -> Result<isize> {
    Ok(default_connection()?.decr(key, delta).await?)
}

/// Get the value of `field` in the hash at `key` on the default Redis connection, or `None` when the field is
/// missing.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn hget<K: ToSingleRedisArg + Send + Sync, F: ToSingleRedisArg + Send + Sync>(
    key: K,
    field: F,
) -> Result<Option<String>> {
    Ok(default_connection()?.hget(key, field).await?)
}

/// Set `field` to `value` in the hash at `key` on the default Redis connection, and return how many new fields
/// were added.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn hset<
    K: ToSingleRedisArg + Send + Sync,
    F: ToSingleRedisArg + Send + Sync,
    V: ToSingleRedisArg + Send + Sync,
>(
    key: K,
    field: F,
    value: V,
) -> Result<usize> {
    Ok(default_connection()?.hset(key, field, value).await?)
}

/// Remove one or more fields from the hash at `key` on the default Redis connection, and return how many were
/// removed.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn hdel<K: ToSingleRedisArg + Send + Sync, F: ToRedisArgs + Send + Sync>(key: K, field: F) -> Result<usize> {
    Ok(default_connection()?.hdel(key, field).await?)
}

/// Get all fields and values in the hash at `key` on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn hgetall<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<HashMap<String, String>> {
    Ok(default_connection()?.hgetall(key).await?)
}

/// Prepend one or more values to the list at `key` on the default Redis connection, and return the list's new
/// length.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn lpush<K: ToSingleRedisArg + Send + Sync, V: ToRedisArgs + Send + Sync>(key: K, value: V) -> Result<usize> {
    Ok(default_connection()?.lpush(key, value).await?)
}

/// Append one or more values to the list at `key` on the default Redis connection, and return the list's new
/// length.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn rpush<K: ToSingleRedisArg + Send + Sync, V: ToRedisArgs + Send + Sync>(key: K, value: V) -> Result<usize> {
    Ok(default_connection()?.rpush(key, value).await?)
}

/// Remove and return the first element of the list at `key` on the default Redis connection, or `None` when the
/// list is empty.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn lpop<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<Option<String>> {
    let mut connection = default_connection()?;
    Ok(::redis::AsyncCommands::lpop(&mut connection, key, None).await?)
}

/// Remove and return the last element of the list at `key` on the default Redis connection, or `None` when the
/// list is empty.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn rpop<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<Option<String>> {
    let mut connection = default_connection()?;
    Ok(::redis::AsyncCommands::rpop(&mut connection, key, None).await?)
}

/// Get the elements of the list at `key` from `start` through `stop` on the default Redis connection. Negative
/// indexes count from the end of the list.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn lrange<K: ToSingleRedisArg + Send + Sync>(key: K, start: isize, stop: isize) -> Result<Vec<String>> {
    Ok(default_connection()?.lrange(key, start, stop).await?)
}

/// Return the length of the list at `key` on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn llen<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<usize> {
    Ok(default_connection()?.llen(key).await?)
}

/// Add one or more members to the set at `key` on the default Redis connection, and return how many new members
/// were added.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn sadd<K: ToSingleRedisArg + Send + Sync, M: ToRedisArgs + Send + Sync>(key: K, member: M) -> Result<usize> {
    Ok(default_connection()?.sadd(key, member).await?)
}

/// Remove one or more members from the set at `key` on the default Redis connection, and return how many were
/// removed.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn srem<K: ToSingleRedisArg + Send + Sync, M: ToRedisArgs + Send + Sync>(key: K, member: M) -> Result<usize> {
    Ok(default_connection()?.srem(key, member).await?)
}

/// Return all members of the set at `key` on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn smembers<K: ToSingleRedisArg + Send + Sync>(key: K) -> Result<HashSet<String>> {
    Ok(default_connection()?.smembers(key).await?)
}

/// Return whether `member` belongs to the set at `key` on the default Redis connection.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn sismember<K: ToSingleRedisArg + Send + Sync, M: ToSingleRedisArg + Send + Sync>(
    key: K,
    member: M,
) -> Result<bool> {
    Ok(default_connection()?.sismember(key, member).await?)
}

/// Add `member` with `score` to the sorted set at `key` on the default Redis connection, or update the score of an
/// existing member, and return how many new members were added.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn zadd<
    K: ToSingleRedisArg + Send + Sync,
    M: ToSingleRedisArg + Send + Sync,
    S: ToSingleRedisArg + Send + Sync,
>(
    key: K,
    member: M,
    score: S,
) -> Result<usize> {
    Ok(default_connection()?.zadd(key, member, score).await?)
}

/// Remove one or more members from the sorted set at `key` on the default Redis connection, and return how many
/// were removed.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn zrem<K: ToSingleRedisArg + Send + Sync, M: ToRedisArgs + Send + Sync>(
    key: K,
    members: M,
) -> Result<usize> {
    Ok(default_connection()?.zrem(key, members).await?)
}

/// Return the members of the sorted set at `key` from rank `start` through rank `stop` on the default Redis
/// connection, ordered by score from lowest to highest.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn zrange<K: ToSingleRedisArg + Send + Sync>(key: K, start: isize, stop: isize) -> Result<Vec<String>> {
    Ok(default_connection()?.zrange(key, start, stop).await?)
}

/// Return the score of `member` in the sorted set at `key` on the default Redis connection, or `None` when the
/// member is missing.
///
/// # Errors
///
/// Fails when the default connection isn't defined or its configuration is invalid, or when Redis returns an
/// error.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn zscore<K: ToSingleRedisArg + Send + Sync, M: ToSingleRedisArg + Send + Sync>(
    key: K,
    member: M,
) -> Result<Option<f64>> {
    Ok(default_connection()?.zscore(key, member).await?)
}
