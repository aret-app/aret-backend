//! Usernames (ADR-0021): a public name for future interactions, chosen at registration, also a sign-in
//! identifier. Kratos stores the current one and keeps it unique; this module keeps the history and
//! enforces what Kratos can't:
//!
//! - a user changes their username at most once every [`CHANGE_INTERVAL`] (30 days), except once
//!   right after registering (to fix a typo);
//! - a released name (renamed away, or the account erased) stays reserved for [`RESERVED_FOR`] (30
//!   days): nobody else can take it, so nobody can pose as its previous owner.
//!
//! It also checks the format (3–30 lowercase letters, digits, `.` and `_`, starting and ending with a
//! letter or digit) and the [`RESERVED`] words, here rather than in the Kratos schema so the person
//! gets a clear message instead of a JSON-schema error.

use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// Shortest time between two username changes.
pub const CHANGE_INTERVAL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How long a released name stays reserved for nobody else.
pub const RESERVED_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Shortest and longest username, in characters.
pub const LENGTH: std::ops::RangeInclusive<usize> = 3..=30;

/// Names nobody can take: they would look official or confuse people.
pub const RESERVED: &[&str] = &[
    "admin",
    "administrator",
    "aret",
    "aretapp",
    "root",
    "support",
    "help",
    "privacy",
    "security",
    "staff",
    "team",
    "moderator",
    "mod",
    "official",
    "system",
    "api",
    "www",
    "mail",
    "info",
    "contact",
    "abuse",
    "noreply",
    "cai",
    "null",
    "undefined",
    "me",
    "you",
    "everyone",
];

/// Why a username can't be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Wrong length or characters.
    BadFormat,
    /// A reserved word.
    Reserved,
    /// Another account released it less than 30 days ago.
    RecentlyReleased,
    /// This account changed its username less than 30 days ago.
    ChangedRecently,
}

impl Refusal {
    /// Message for the person, shown by Kratos next to the username field.
    pub fn message(self) -> &'static str {
        match self {
            Self::BadFormat => {
                "Use 3 to 30 lowercase letters, digits, dots or underscores, starting and ending with a letter or digit."
            }
            Self::Reserved => "This username is reserved; choose another.",
            Self::RecentlyReleased => {
                "This username was used by another account until recently; choose another."
            }
            Self::ChangedRecently => "You can change your username once every 30 days.",
        }
    }
}

/// The format and reserved-word rules alone.
pub fn format_problem(name: &str) -> Option<Refusal> {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_';
    let edge_ok = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !LENGTH.contains(&name.chars().count())
        || !name.chars().all(allowed)
        || !edge_ok(name.chars().next())
        || !edge_ok(name.chars().last())
    {
        return Some(Refusal::BadFormat);
    }
    RESERVED.contains(&name).then_some(Refusal::Reserved)
}

/// Whether `user` (`None` while registering) may take `name`.
pub async fn check(
    pool: &PgPool,
    user: Option<Uuid>,
    name: &str,
) -> Result<Option<Refusal>, sqlx::Error> {
    if let Some(problem) = format_problem(name) {
        return Ok(Some(problem));
    }
    // Released by someone else within the reservation period
    let reserved: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM usernames WHERE name = $1 AND released_at IS NOT NULL \
            AND released_at > now() - $2 * interval '1 second' AND user_id IS DISTINCT FROM $3)",
    )
    .bind(name)
    .bind(RESERVED_FOR.as_secs_f64())
    .bind(user)
    .fetch_one(pool)
    .await?;
    if reserved {
        return Ok(Some(Refusal::RecentlyReleased));
    }
    let Some(user) = user else {
        return Ok(None);
    };
    // A change: not the current name, not the first change after registering, and too soon
    let (current, claims, current_since): (Option<String>, i64, Option<bool>) = sqlx::query_as(
        "SELECT (SELECT name FROM usernames WHERE user_id = $1 AND released_at IS NULL), \
                (SELECT count(*) FROM usernames WHERE user_id = $1), \
                (SELECT claimed_at > now() - $2 * interval '1 second' FROM usernames \
                   WHERE user_id = $1 AND released_at IS NULL)",
    )
    .bind(user)
    .bind(CHANGE_INTERVAL.as_secs_f64())
    .fetch_one(pool)
    .await?;
    let changing = current.as_deref().is_some_and(|current| current != name);
    if changing && claims > 1 && current_since == Some(true) {
        return Ok(Some(Refusal::ChangedRecently));
    }
    Ok(None)
}

/// Records `name` as `user`'s current username (after Kratos saved it); the previous one, if
/// different, is released. Recording the current name again does nothing.
pub async fn record(pool: &PgPool, user: Uuid, name: &str) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT name FROM usernames WHERE user_id = $1 AND released_at IS NULL FOR UPDATE",
    )
    .bind(user)
    .fetch_optional(&mut *transaction)
    .await?;
    if current.as_deref() != Some(name) {
        release_current(&mut transaction, user).await?;
        sqlx::query("INSERT INTO usernames (name, user_id) VALUES ($1, $2)")
            .bind(name)
            .bind(user)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await
}

/// Releases `user`'s current username (renamed away, or the account erased); it stays reserved for
/// nobody else for [`RESERVED_FOR`].
pub async fn release_current(
    transaction: &mut Transaction<'_, Postgres>,
    user: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE usernames SET released_at = now() WHERE user_id = $1 AND released_at IS NULL",
    )
    .bind(user)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Deletes the usernames of erased accounts once nobody needs them reserved any more: an erased
/// account keeps ids and times only. Returns how many were deleted.
pub async fn forget_erased(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(
        "DELETE FROM usernames WHERE released_at < now() - $1 * interval '1 second' \
           AND user_id IN (SELECT id FROM users WHERE deleted_at IS NOT NULL)",
    )
    .bind(RESERVED_FOR.as_secs_f64())
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}

/// `user`'s current username, if recorded.
pub async fn current(pool: &PgPool, user: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM usernames WHERE user_id = $1 AND released_at IS NULL")
        .bind(user)
        .fetch_optional(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_format_and_reserved_words() {
        let longest = "a".repeat(30);
        for good in ["mario", "m4r.io_1", "abc", longest.as_str()] {
            assert_eq!(format_problem(good), None, "{good}");
        }
        let too_long = "a".repeat(31);
        for bad in [
            "ab",
            "Mario",
            "mario!",
            ".mario",
            "mario_",
            "ma rio",
            "màrio",
            too_long.as_str(),
        ] {
            assert_eq!(format_problem(bad), Some(Refusal::BadFormat), "{bad}");
        }
        assert_eq!(format_problem("admin"), Some(Refusal::Reserved));
        assert_eq!(format_problem("support"), Some(Refusal::Reserved));
    }
}
