//! NATS JetStream: the stream that stores Aret events, and the publisher the relay uses.

use std::time::Duration;

use async_nats::jetstream::message::PublishMessage;
use async_nats::jetstream::{self, stream};
use async_nats::{ConnectOptions, ServerAddr};
use uuid::Uuid;

use crate::outbox::{PublishError, Publisher};
use crate::{STREAM_NAME, STREAM_SUBJECTS};

/// Environment variable with the NATS address and this service's NATS user, e.g.
/// `nats://tracks:<password>@nats:4222` (dev/nats/nats.conf).
pub const NATS_URL_ENV: &str = "NATS_URL";

/// How long JetStream remembers message ids to drop duplicates. Long enough to cover relay
/// retries after an outage of the broker or the service.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(60 * 60);
/// How long events are kept: ids only, no personal data (spec §10).
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Publishes events to the `ARET_EVENTS` stream.
pub struct JetStreamPublisher {
    context: jetstream::Context,
}

impl JetStreamPublisher {
    /// Connects to NATS at `url` as the user it names, if any, and creates the `ARET_EVENTS`
    /// stream if it doesn't exist yet.
    pub async fn try_connect(url: &str) -> Result<Self, PublishError> {
        let address: ServerAddr = url
            .parse()
            .map_err(|error| PublishError(format!("NATS address: {error}")))?;
        let shown = shown(&address);
        // async-nats parses a user and password in the URL but doesn't send them: pass them on
        let options = match credentials(&address) {
            Some((user, password)) => {
                ConnectOptions::with_user_and_password(user.to_owned(), password.to_owned())
            }
            None => ConnectOptions::new(),
        };
        let client = options
            .connect(address)
            .await
            .map_err(|error| PublishError(format!("connecting to {shown}: {error}")))?;
        let context = jetstream::new(client);
        context
            .get_or_create_stream(stream::Config {
                name: STREAM_NAME.to_owned(),
                subjects: vec![STREAM_SUBJECTS.to_owned()],
                duplicate_window: DUPLICATE_WINDOW,
                max_age: MAX_AGE,
                ..Default::default()
            })
            .await
            .map_err(|error| PublishError(format!("creating stream {STREAM_NAME}: {error}")))?;
        Ok(Self { context })
    }

    /// The JetStream context, e.g. to create consumers.
    pub fn context(&self) -> &jetstream::Context {
        &self.context
    }
}

/// The user and password in a NATS address, if it has both.
fn credentials(address: &ServerAddr) -> Option<(&str, &str)> {
    address.username().zip(address.password())
}

/// The address for messages and logs: host and port, never the password.
fn shown(address: &ServerAddr) -> String {
    format!("{}:{}", address.host(), address.port())
}

impl Publisher for JetStreamPublisher {
    async fn publish(
        &self,
        subject: &str,
        message_id: Uuid,
        payload: Vec<u8>,
    ) -> Result<(), PublishError> {
        let message = PublishMessage::build()
            .payload(payload.into())
            .message_id(message_id.to_string());
        let acknowledgement = self
            .context
            .send_publish(subject.to_owned(), message)
            .await
            .map_err(|error| PublishError(error.to_string()))?;
        // Wait until JetStream has stored the message
        acknowledgement
            .await
            .map_err(|error| PublishError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_user_from_the_address_and_never_shows_the_password() {
        let address: ServerAddr = "nats://tracks:s3cret@nats:4222".parse().expect("address");
        assert_eq!(credentials(&address), Some(("tracks", "s3cret")));
        assert_eq!(shown(&address), "nats:4222");

        let anonymous: ServerAddr = "nats://nats:4222".parse().expect("address");
        assert_eq!(credentials(&anonymous), None);
    }
}
