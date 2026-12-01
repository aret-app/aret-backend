//! Support commands for account deletion (ADR-0020), run inside the identity container:
//!
//! ```text
//! aret-identity admin restore <account id or email>     undo a deletion during the grace period
//! aret-identity admin erase-now <account id or email>   erase at once (verified request by email)
//! aret-identity admin status <account id or email>      where the account's deletion stands
//! ```
//!
//! Locally: `docker compose exec identity /service admin status someone@example.com`.
//!
//! **Before `erase-now` for a request by email, check it comes from the account owner** (GDPR
//! Art. 12(6)): e.g. answer only to the account's own address and ask them to confirm. The commands
//! use the service's own database and Kratos admin settings; `user.deleted` is published by the
//! running service's outbox relay.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::kratos::{self, KratosAdmin};
use crate::users;

/// An admin command failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    /// Wrong arguments.
    #[error("{0}")]
    Usage(String),
    /// No account with that id or email.
    #[error("no account found for {0}")]
    NotFound(String),
    /// The account is in a state where the command can't apply.
    #[error("{0}")]
    Refused(String),
    /// Kratos failed.
    #[error(transparent)]
    Kratos(#[from] kratos::KratosError),
    /// The database or the erasure failed.
    #[error(transparent)]
    Erase(#[from] kratos::CatchUpError),
    /// The database failed.
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
}

/// Usage text.
pub const USAGE: &str =
    "usage: aret-identity admin <restore|erase-now|status> <account id or email>";

/// Runs `admin <command> <account>` and returns what to print.
pub async fn run(
    pool: &PgPool,
    kratos: &KratosAdmin,
    args: &[String],
) -> Result<String, AdminError> {
    let [command, account] = args else {
        return Err(AdminError::Usage(USAGE.to_owned()));
    };
    let user_id = resolve(kratos, account).await?;
    match command.as_str() {
        "restore" => {
            if !users::cancel_deletion(pool, user_id).await? {
                let reason = if users::is_erased(pool, user_id).await? {
                    "already erased: it can't be restored"
                } else {
                    "no deletion is scheduled for it"
                };
                return Err(AdminError::Refused(format!("account {user_id}: {reason}")));
            }
            kratos.enable_identity(user_id).await?;
            Ok(format!("account {user_id} restored: it can sign in again"))
        }
        "erase-now" => {
            kratos::erase(pool, kratos, user_id).await?;
            Ok(format!(
                "account {user_id} erased: user.deleted queued, the services purge its data now"
            ))
        }
        "status" => status(pool, user_id).await,
        other => Err(AdminError::Usage(format!(
            "unknown command {other}\n{USAGE}"
        ))),
    }
}

/// An account id, or the id of the account signing in with this email.
async fn resolve(kratos: &KratosAdmin, account: &str) -> Result<Uuid, AdminError> {
    if let Ok(id) = Uuid::parse_str(account) {
        return Ok(id);
    }
    if !account.contains('@') {
        return Err(AdminError::Usage(format!(
            "{account} is neither an account id nor an email"
        )));
    }
    kratos
        .find_by_email(account)
        .await?
        .ok_or_else(|| AdminError::NotFound(account.to_owned()))
}

/// One line on where the account's deletion stands.
async fn status(pool: &PgPool, user_id: Uuid) -> Result<String, AdminError> {
    type Row = (
        Option<OffsetDateTime>,
        Option<OffsetDateTime>,
        Option<OffsetDateTime>,
        Option<OffsetDateTime>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT deletion_requested_at, erase_after, deleted_at, kratos_deleted_at FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => format!("account {user_id}: not known to identity-svc (yet)"),
        Some((_, _, Some(erased), kratos_gone)) => format!(
            "account {user_id}: erased at {erased}{}",
            if kratos_gone.is_some() {
                ""
            } else {
                " (Kratos removal pending)"
            }
        ),
        Some((Some(requested), Some(erase_after), None, _)) => format!(
            "account {user_id}: disabled since {requested}, erased after {erase_after} unless restored"
        ),
        Some(_) => format!("account {user_id}: active"),
    })
}
