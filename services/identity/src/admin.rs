//! Support commands, run inside the identity container. An account is its id, email or username.
//!
//! ```text
//! aret-identity admin add-tester <email> [username]     closed beta: create a tester's account
//! aret-identity admin reset-password <account>          a new password, signed out everywhere
//! aret-identity admin restore <account>                 undo a deletion during the grace period
//! aret-identity admin erase-now <account>               erase at once (verified request by email)
//! aret-identity admin status <account>                  where the account's deletion stands
//! ```
//!
//! Locally: `docker compose exec identity /service admin status someone@example.com`.
//!
//! **Closed beta** (sign-up closed: `ARET_SIGNUP_OPEN=false`): `add-tester` creates the account with
//! a free Pokémon name as username (or the one given), a generated password and the email already
//! verified, since no email is sent yet; it prints what to send the tester. `reset-password`
//! replaces the "forgot password" email.
//!
//! **Before `erase-now` for a request by email, check it comes from the account owner** (GDPR
//! Art. 12(6)): e.g. answer only to the account's own address and ask them to confirm. The commands
//! use the service's own database and Kratos admin settings; `user.deleted` is published by the
//! running service's outbox relay.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::kratos::{self, KratosAdmin};
use crate::usernames;
use crate::users;

/// Usernames for the closed beta's testers, separated by spaces: pseudonyms that say nothing about the
/// person, all valid usernames (a test checks it).
pub const TESTER_NAMES: &str = "\
    bulbasaur ivysaur venusaur charmander charmeleon charizard squirtle wartortle blastoise \
    caterpie metapod butterfree weedle kakuna beedrill pidgey pidgeotto pidgeot rattata raticate \
    spearow fearow ekans arbok pikachu raichu sandshrew sandslash clefairy clefable vulpix \
    ninetales jigglypuff wigglytuff zubat golbat oddish gloom vileplume paras parasect venonat \
    venomoth diglett dugtrio meowth persian psyduck golduck mankey primeape growlithe arcanine \
    poliwag poliwhirl poliwrath abra kadabra alakazam machop machoke machamp bellsprout \
    weepinbell victreebel tentacool tentacruel geodude graveler golem ponyta rapidash slowpoke \
    slowbro magnemite magneton doduo dodrio seel dewgong grimer muk shellder cloyster gastly \
    haunter gengar onix drowzee hypno krabby kingler voltorb electrode exeggcute exeggutor \
    cubone marowak hitmonlee hitmonchan lickitung koffing weezing rhyhorn rhydon chansey tangela \
    kangaskhan horsea seadra goldeen seaking staryu starmie scyther jynx electabuzz magmar \
    pinsir tauros magikarp gyarados lapras ditto eevee vaporeon jolteon flareon porygon omanyte \
    omastar kabuto kabutops aerodactyl snorlax articuno zapdos moltres dratini dragonair \
    dragonite mewtwo mew";

/// A new password: 16 characters in groups of four (`abcd-efgh-jkmn-pqrs`), 80 random bits from the
/// system's secure generator, without look-alike characters (no l, o, 0, 1), so it survives being
/// typed from a message. The tester can change it in the app.
pub fn generate_password() -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    // A version-4 UUID: random except the version and variant bits (bytes 6 and 8)
    let bytes = Uuid::new_v4().into_bytes();
    let random: [u8; 10] = [
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[9], bytes[10], bytes[11],
        bytes[12],
    ];
    let bits = random
        .iter()
        .fold(0u128, |all, &byte| (all << 8) | u128::from(byte));
    let mut password = String::new();
    for i in 0..16 {
        if i > 0 && i % 4 == 0 {
            password.push('-');
        }
        let index = (bits >> (75 - 5 * i)) & 0b11111;
        password.push(char::from(ALPHABET[index as usize]));
    }
    password
}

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
pub const USAGE: &str = "usage: aret-identity admin add-tester <email> [username]\n       \
     aret-identity admin <reset-password|restore|erase-now|status> <account id, email or username>";

/// Runs `admin <command> <account>` and returns what to print.
pub async fn run(
    pool: &PgPool,
    kratos: &KratosAdmin,
    args: &[String],
) -> Result<String, AdminError> {
    match args {
        [command, email] if command == "add-tester" => {
            return add_tester(pool, kratos, email, None).await;
        }
        [command, email, name] if command == "add-tester" => {
            return add_tester(pool, kratos, email, Some(name)).await;
        }
        _ => {}
    }
    let [command, account] = args else {
        return Err(AdminError::Usage(USAGE.to_owned()));
    };
    let user_id = resolve(kratos, account).await?;
    match command.as_str() {
        "reset-password" => {
            let password = generate_password();
            kratos.set_password(user_id, &password).await?;
            Ok(format!(
                "account {user_id}: new password {password}\n\
                 It is signed out everywhere: send the new password to its owner."
            ))
        }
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

/// Creates a closed-beta tester's account: `name`, or a free Pokémon name, and a generated password.
async fn add_tester(
    pool: &PgPool,
    kratos: &KratosAdmin,
    email: &str,
    name: Option<&String>,
) -> Result<String, AdminError> {
    let email = email.trim().to_lowercase();
    if !email.contains('@') {
        return Err(AdminError::Usage(format!(
            "{email} is not an email\n{USAGE}"
        )));
    }
    if kratos.find_by_identifier(&email).await?.is_some() {
        return Err(AdminError::Refused(format!(
            "{email} already has an account"
        )));
    }
    // The given name, or every Pokémon name from a random one on
    let candidates: Vec<String> = match name {
        Some(name) => vec![name.trim().to_lowercase()],
        None => {
            let names: Vec<&str> = TESTER_NAMES.split_whitespace().collect();
            let start = usize::from(Uuid::new_v4().as_bytes()[0]) % names.len();
            names[start..]
                .iter()
                .chain(&names[..start])
                .map(|&name| name.to_owned())
                .collect()
        }
    };
    let password = generate_password();
    for username in &candidates {
        if let Some(refusal) = usernames::check(pool, None, username).await? {
            if name.is_some() {
                return Err(AdminError::Refused(format!(
                    "{username}: {}",
                    refusal.message()
                )));
            }
            continue;
        }
        // Taken in Kratos (another account has it now): the next name
        let Some(id) = kratos.create_identity(&email, username, &password).await? else {
            if name.is_some() {
                return Err(AdminError::Refused(format!("{username} is taken")));
            }
            continue;
        };
        users::record(pool, &[id]).await?;
        usernames::record(pool, id, username).await?;
        return Ok(format!(
            "account {id} created for {email}, email verified\n  \
             username: {username}\n  password: {password}\n\
             Send both to the tester; the password can be changed in the app."
        ));
    }
    Err(AdminError::Refused(
        "every tester name is taken: give one".to_owned(),
    ))
}

/// An account id, or the id of the account signing in with this email or username.
async fn resolve(kratos: &KratosAdmin, account: &str) -> Result<Uuid, AdminError> {
    if let Ok(id) = Uuid::parse_str(account) {
        return Ok(id);
    }
    kratos
        .find_by_identifier(&account.trim().to_lowercase())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tester_names_are_valid_and_unique() {
        let names: Vec<&str> = TESTER_NAMES.split_whitespace().collect();
        for name in &names {
            assert_eq!(usernames::format_problem(name), None, "{name}");
        }
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
        assert_eq!(names.len(), 143);
    }

    #[test]
    fn passwords_are_long_random_and_readable() {
        let passwords: Vec<String> = (0..1000).map(|_| generate_password()).collect();
        for password in &passwords {
            assert_eq!(password.len(), 19, "{password}");
            assert!(
                password.split('-').all(|group| group.len() == 4
                    && group
                        .bytes()
                        .all(|b| b"abcdefghijkmnpqrstuvwxyz23456789".contains(&b))),
                "{password}"
            );
        }
        let mut unique = passwords.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), passwords.len(), "no repeats in 1000");
        // Every character position varies: no bit stuck by the UUID's version or variant
        for position in 0..19 {
            let seen: std::collections::HashSet<u8> =
                passwords.iter().map(|p| p.as_bytes()[position]).collect();
            assert!(seen.len() > 1 || position % 5 == 4, "position {position}");
        }
    }
}
