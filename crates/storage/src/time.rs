use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use uuid::Uuid;

/// Current UTC Unix timestamp in milliseconds.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Generates a compact, URL-safe, prefix-tagged unique identifier.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

/// Converts `u64` timestamps safely to SQLite signed 64-bit integer.
#[inline]
pub fn u64_to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Converts SQLite signed 64-bit integer back to non-negative `u64`.
#[inline]
pub fn i64_to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}
