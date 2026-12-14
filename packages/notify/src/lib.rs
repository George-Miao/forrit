//! Validate destinations and attempt delivery through native notification
//! providers.

mod provider;

/// Borrowed provider configuration for one notification destination.
#[derive(Clone, Copy)]
pub struct Destination<'a> {
    /// Provider name, such as `ntfy` or `smtp`.
    pub kind: &'a str,
    /// Service URL. Some providers supply a default.
    pub endpoint: &'a str,
    /// Provider-specific recipient, channel, or topic.
    pub target: &'a str,
    /// Sender address or display name, where supported.
    pub sender: &'a str,
    /// Token, password, or private webhook URL, depending on the provider.
    pub credential: &'a str,
}

/// Result of one delivery attempt. The caller decides whether to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The provider accepted the notification.
    Sent,
    /// The provider did not accept the notification. A later attempt can
    /// succeed.
    Temporary,
    /// This configuration or request cannot deliver the notification.
    Permanent,
    /// The provider might have accepted the notification. A retry can duplicate
    /// it.
    Uncertain,
}

impl Destination<'_> {
    /// Check the provider and its fields without connecting to it.
    #[must_use]
    pub fn is_valid(self) -> bool {
        provider::Provider::new(self).is_some()
    }

    /// Send one notification. An invalid destination returns
    /// [`Outcome::Permanent`].
    pub async fn send(self, title: &str, body: &str) -> Outcome {
        match provider::Provider::new(self) {
            Some(provider) => provider.send(title, body).await,
            None => Outcome::Permanent,
        }
    }
}
