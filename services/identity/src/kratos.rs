//! Kratos admin API client, and the catch-up loop that keeps identity-svc and Kratos in step.
//!
//! Every few minutes the loop:
//! - lists all Kratos identities and records any it hasn't seen ([`crate::users::record`]), which
//!   queues their `user.created`: the registration web hook is fire-and-forget, so a call can be
//!   lost (identity-svc restarting, a network error)
//! - disables in Kratos any account waiting for erasure that isn't disabled yet (the first attempt
//!   failed)
//! - erases the accounts whose grace period has ended ([`erase_due`], ADR-0020)
//! - deletes from Kratos any erased account still there (the first attempt failed)
//! - forgets erased accounts' usernames once their 30-day reservation is over
//! - warns about erased accounts whose purge some service hasn't confirmed

use std::time::Duration;

use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::users;

/// Environment variable with the Kratos admin API address, e.g. `http://kratos:4434`. Private
/// network only: the admin API has no authentication.
pub const KRATOS_ADMIN_URL_ENV: &str = "KRATOS_ADMIN_URL";

/// Identities per page when listing (Kratos allows up to 1000).
const PAGE_SIZE: u32 = 500;
/// Time limit for one admin API request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Warn when a service hasn't confirmed a purge this long after the deletion. GDPR allows one
/// month in total; this leaves time to fix the service.
const PURGE_WARN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// A Kratos admin API call failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum KratosError {
    /// Network error, timeout, or a response that isn't the expected JSON. Holds the whole cause
    /// chain: reqwest's own message ("error sending request") hides the reason.
    #[error("Kratos admin API request failed: {0}")]
    Request(String),
}

impl From<reqwest::Error> for KratosError {
    fn from(error: reqwest::Error) -> Self {
        use std::error::Error;

        let mut message = error.to_string();
        let mut cause = error.source();
        while let Some(inner) = cause {
            message.push_str(": ");
            message.push_str(&inner.to_string());
            cause = inner.source();
        }
        Self::Request(message)
    }
}

/// The catch-up pass failed; it is retried on the next interval.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum CatchUpError {
    /// Listing the identities failed.
    #[error(transparent)]
    Kratos(#[from] KratosError),
    /// Recording them failed.
    #[error("recording identities failed: {0}")]
    Database(#[from] sqlx::Error),
}

/// Client for the Kratos admin API. Cheap to clone (the HTTP client is shared).
#[derive(Clone)]
pub struct KratosAdmin {
    client: reqwest::Client,
    base_url: String,
}

/// The identity fields identity-svc reads: the id and the public username. Other traits (the email
/// address) are skipped.
#[derive(Debug, Deserialize)]
struct IdentityId {
    id: Uuid,
    #[serde(default)]
    traits: Option<PublicTraits>,
}

#[derive(Debug, Deserialize)]
struct PublicTraits {
    #[serde(default)]
    username: Option<String>,
}

/// An identity as listed: its id and username, if it has one.
type Listed = (Uuid, Option<String>);

impl KratosAdmin {
    /// Client for the admin API at `base_url`, e.g. `http://kratos:4434`.
    pub fn try_new(base_url: &str) -> Result<Self, KratosError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_owned(),
        })
    }

    /// Deletes an identity: its email, password and every session. Already gone counts as done.
    pub async fn delete_identity(&self, id: Uuid) -> Result<(), KratosError> {
        let url = format!("{}/admin/identities/{id}", self.base_url);
        let response = self.client.delete(&url).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        response.error_for_status()?;
        Ok(())
    }

    /// Disables an identity: state `inactive` (it can't sign in) and every session revoked. Its data
    /// stays, so it can be restored. Already gone counts as done.
    pub async fn disable_identity(&self, id: Uuid) -> Result<(), KratosError> {
        if self.set_state(id, "inactive").await? {
            let url = format!("{}/admin/identities/{id}/sessions", self.base_url);
            let response = self.client.delete(&url).send().await?;
            if response.status() != reqwest::StatusCode::NOT_FOUND {
                response.error_for_status()?;
            }
        }
        Ok(())
    }

    /// Enables a disabled identity again (support restoring an account).
    pub async fn enable_identity(&self, id: Uuid) -> Result<(), KratosError> {
        if self.set_state(id, "active").await? {
            Ok(())
        } else {
            Err(KratosError::Request(format!(
                "identity {id} not found in Kratos"
            )))
        }
    }

    /// Sets an identity's state with a JSON Patch; `false` if Kratos doesn't know the identity.
    async fn set_state(&self, id: Uuid, state: &str) -> Result<bool, KratosError> {
        let url = format!("{}/admin/identities/{id}", self.base_url);
        let patch = serde_json::json!([{ "op": "replace", "path": "/state", "value": state }]);
        let response = self.client.patch(&url).json(&patch).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        response.error_for_status()?;
        Ok(true)
    }

    /// Creates an account that can sign in at once with `password`, its email already verified (the
    /// closed beta: the team creates testers' accounts, and no email is sent). `None` when the email
    /// or the username already belongs to an account.
    pub async fn create_identity(
        &self,
        email: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<Uuid>, KratosError> {
        let body = serde_json::json!({
            "schema_id": "default",
            "state": "active",
            "traits": { "email": email, "username": username },
            "credentials": { "password": { "config": { "password": password } } },
            "verifiable_addresses": [
                { "value": email, "verified": true, "via": "email", "status": "completed" }
            ],
        });
        let url = format!("{}/admin/identities", self.base_url);
        let response = self.client.post(&url).json(&body).send().await?;
        if response.status() == reqwest::StatusCode::CONFLICT {
            return Ok(None);
        }
        let created: IdentityId = response.error_for_status()?.json().await?;
        Ok(Some(created.id))
    }

    /// Gives an identity a new password and signs it out everywhere (support, while no recovery
    /// email can be sent). The rest of the identity stays as it is.
    pub async fn set_password(&self, id: Uuid, password: &str) -> Result<(), KratosError> {
        let url = format!("{}/admin/identities/{id}", self.base_url);
        let identity: serde_json::Value = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let body = serde_json::json!({
            "schema_id": identity["schema_id"],
            "state": identity["state"],
            "traits": identity["traits"],
            "credentials": { "password": { "config": { "password": password } } },
        });
        self.client
            .put(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let sessions = format!("{url}/sessions");
        let response = self.client.delete(&sessions).send().await?;
        if response.status() != reqwest::StatusCode::NOT_FOUND {
            response.error_for_status()?;
        }
        Ok(())
    }

    /// The identity signing in with `identifier` (an email or a username), if any.
    pub async fn find_by_identifier(&self, identifier: &str) -> Result<Option<Uuid>, KratosError> {
        let url = format!(
            "{}/admin/identities?credentials_identifier={}",
            self.base_url,
            percent_encode(identifier)
        );
        let identities: Vec<IdentityId> = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(identities.first().map(|identity| identity.id))
    }

    /// One page of identity ids, and the token of the next page if there is one.
    async fn identity_page(
        &self,
        page_token: Option<&str>,
    ) -> Result<(Vec<Listed>, Option<String>), KratosError> {
        let mut url = format!("{}/admin/identities?page_size={PAGE_SIZE}", self.base_url);
        if let Some(token) = page_token {
            // Copied as-is from Kratos's own Link header, so already URL-encoded
            url.push_str("&page_token=");
            url.push_str(token);
        }
        let response = self.client.get(&url).send().await?.error_for_status()?;
        let next_token = response
            .headers()
            .get(reqwest::header::LINK)
            .and_then(|value| value.to_str().ok())
            .and_then(next_page_token);
        let identities: Vec<IdentityId> = response.json().await?;
        Ok((
            identities
                .into_iter()
                .map(|identity| (identity.id, identity.traits.and_then(|t| t.username)))
                .collect(),
            next_token,
        ))
    }
}

/// `text` for a URL query value: every byte except unreserved ones (RFC 3986) as `%XX`.
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The `page_token` of the `rel="next"` entry in a Link header, e.g.
/// `</admin/identities?page_size=500&page_token=abc>; rel="next"`.
fn next_page_token(link_header: &str) -> Option<String> {
    let next = link_header
        .split(',')
        .find(|entry| entry.contains("rel=\"next\""))?;
    let target = next.split_once('<')?.1.split_once('>')?.0;
    let query = target.split_once('?')?.1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("page_token="))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// Lists every Kratos identity, records the ones not seen before and their current usernames (a
/// lost web hook call is caught here). Returns the new ids.
pub async fn catch_up_once(pool: &PgPool, kratos: &KratosAdmin) -> Result<Vec<Uuid>, CatchUpError> {
    let mut new_ids = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let (listed, next) = kratos.identity_page(page_token.as_deref()).await?;
        let ids: Vec<Uuid> = listed.iter().map(|&(id, _)| id).collect();
        new_ids.extend(users::record(pool, &ids).await?);
        for (id, username) in &listed {
            // An erased account still in Kratos (its removal failed) must not get its name back
            if let Some(name) = username
                && !users::is_erased(pool, *id).await?
            {
                crate::usernames::record(pool, *id, name).await?;
            }
        }
        match next {
            // Stop on an empty page too, in case a server keeps returning a next link
            Some(token) if !ids.is_empty() => page_token = Some(token),
            _ => return Ok(new_ids),
        }
    }
}

/// Disables in Kratos every account waiting for erasure that isn't disabled yet. Returns how many.
pub async fn finish_disables(pool: &PgPool, kratos: &KratosAdmin) -> Result<usize, CatchUpError> {
    let pending = users::pending_kratos_disables(pool).await?;
    for &user_id in &pending {
        kratos.disable_identity(user_id).await?;
        users::mark_disabled_in_kratos(pool, user_id).await?;
    }
    Ok(pending.len())
}

/// Erases every account whose grace period has ended: queues `user.deleted` (the services purge
/// its data) and removes it from Kratos. Returns how many were erased.
pub async fn erase_due(pool: &PgPool, kratos: &KratosAdmin) -> Result<usize, CatchUpError> {
    let due = users::due_erasures(pool).await?;
    for &user_id in &due {
        erase(pool, kratos, user_id).await?;
    }
    Ok(due.len())
}

/// Erases one account now. If Kratos is unreachable the erasure is still recorded and announced,
/// and [`finish_deletions`] removes the identity later.
pub async fn erase(pool: &PgPool, kratos: &KratosAdmin, user_id: Uuid) -> Result<(), CatchUpError> {
    if users::mark_deleted(pool, user_id).await? {
        tracing::info!(%user_id, "account erased");
    }
    match kratos.delete_identity(user_id).await {
        Ok(()) => users::mark_removed_from_kratos(pool, user_id).await?,
        Err(error) => {
            tracing::warn!(%error, %user_id, "removing the identity from Kratos failed; will retry");
        }
    }
    Ok(())
}

/// Deletes from Kratos every deleted account still there. Returns how many were removed.
pub async fn finish_deletions(pool: &PgPool, kratos: &KratosAdmin) -> Result<usize, CatchUpError> {
    let pending = users::pending_kratos_deletions(pool).await?;
    for &user_id in &pending {
        kratos.delete_identity(user_id).await?;
        users::mark_removed_from_kratos(pool, user_id).await?;
    }
    Ok(pending.len())
}

/// Runs the catch-up steps now and then every `interval`, forever.
pub async fn run_catch_up(pool: PgPool, kratos: KratosAdmin, interval: Duration) {
    loop {
        match catch_up_once(&pool, &kratos).await {
            Ok(new_ids) if !new_ids.is_empty() => {
                tracing::info!(
                    count = new_ids.len(),
                    "catch-up recorded accounts the web hook missed"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "catch-up failed; retrying later"),
        }
        match finish_disables(&pool, &kratos).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "accounts disabled in Kratos on retry"),
            Err(error) => {
                tracing::warn!(%error, "disabling accounts in Kratos failed; retrying later")
            }
        }
        match erase_due(&pool, &kratos).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "accounts erased at the end of their grace period"),
            Err(error) => tracing::warn!(%error, "erasing due accounts failed; retrying later"),
        }
        match finish_deletions(&pool, &kratos).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "deleted accounts removed from Kratos on retry"),
            Err(error) => {
                tracing::warn!(%error, "removing deleted accounts from Kratos failed; retrying later")
            }
        }
        if let Err(error) = crate::usernames::forget_erased(&pool).await {
            tracing::warn!(%error, "forgetting erased accounts' usernames failed; retrying later");
        }
        match users::overdue_purges(&pool, PURGE_WARN_AFTER).await {
            Ok(overdue) => {
                for purge in overdue {
                    tracing::warn!(user_id = %purge.user_id, missing = ?purge.missing, "account deleted over a day ago, but these services haven't confirmed purging its data");
                }
            }
            Err(error) => tracing::warn!(%error, "checking purge confirmations failed"),
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_emails_for_the_query() {
        assert_eq!(
            percent_encode("mario+aret@example.it"),
            "mario%2Baret%40example.it"
        );
        assert_eq!(percent_encode("a.b_c-d~e"), "a.b_c-d~e");
    }

    #[test]
    fn finds_the_next_page_token() {
        let header = "</admin/identities?page_size=500&page_token=eyJ2IjoxfQ%3D%3D>; rel=\"next\"";
        assert_eq!(next_page_token(header).as_deref(), Some("eyJ2IjoxfQ%3D%3D"));
    }

    #[test]
    fn ignores_other_relations() {
        let header = "</admin/identities?page_size=500&page_token=a>; rel=\"first\", \
                      </admin/identities?page_token=b&page_size=500>; rel=\"next\"";
        assert_eq!(next_page_token(header).as_deref(), Some("b"));
        let last_page = "</admin/identities?page_size=500&page_token=a>; rel=\"first\"";
        assert_eq!(next_page_token(last_page), None);
    }
}
