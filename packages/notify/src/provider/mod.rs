mod discord;
mod gotify;
mod http;
mod ntfy;
mod pushover;
mod slack;
mod smtp;
mod telegram;
mod webhook;

use crate::{Destination, Outcome};

pub(super) struct Provider<'a>(Kind<'a>);

enum Kind<'a> {
    Discord(discord::Discord<'a>),
    Gotify(gotify::Gotify),
    Ntfy(ntfy::Ntfy<'a>),
    Pushover(pushover::Pushover<'a>),
    Slack(slack::Slack),
    Smtp(smtp::Smtp<'a>),
    Telegram(telegram::Telegram<'a>),
    Webhook(webhook::Webhook),
}

impl<'a> Provider<'a> {
    pub(super) fn new(destination: Destination<'a>) -> Option<Self> {
        let kind = match destination.kind {
            "discord" => Kind::Discord(discord::Discord::new(destination)?),
            "gotify" => Kind::Gotify(gotify::Gotify::new(destination)?),
            "ntfy" => Kind::Ntfy(ntfy::Ntfy::new(destination)?),
            "pushover" => Kind::Pushover(pushover::Pushover::new(destination)?),
            "slack" => Kind::Slack(slack::Slack::new(destination)?),
            "smtp" => Kind::Smtp(smtp::Smtp::new(destination)?),
            "telegram" => Kind::Telegram(telegram::Telegram::new(destination)?),
            "webhook" => Kind::Webhook(webhook::Webhook::new(destination)?),
            _ => return None,
        };
        Some(Self(kind))
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        match self.0 {
            Kind::Discord(provider) => provider.send(title, body).await,
            Kind::Gotify(provider) => provider.send(title, body).await,
            Kind::Ntfy(provider) => provider.send(title, body).await,
            Kind::Pushover(provider) => provider.send(title, body).await,
            Kind::Slack(provider) => provider.send(title, body).await,
            Kind::Smtp(provider) => provider.send(title, body).await,
            Kind::Telegram(provider) => provider.send(title, body).await,
            Kind::Webhook(provider) => provider.send(title, body).await,
        }
    }
}
