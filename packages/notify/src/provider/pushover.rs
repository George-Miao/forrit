use serde::{Deserialize, Serialize};

use super::http::{Http, confirmed, http_url_or};
use crate::{Destination, Outcome};

pub(super) struct Pushover<'a> {
    http: Http,
    token: &'a str,
    user: &'a str,
}

impl<'a> Pushover<'a> {
    pub(super) fn new(d: Destination<'a>) -> Option<Self> {
        if d.target.is_empty() || d.credential.is_empty() {
            return None;
        }
        let url = http_url_or(d.endpoint, "https://api.pushover.net/1/messages.json")?;
        Some(Self {
            http: Http::new(url),
            token: d.credential,
            user: d.target,
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        let payload = Payload {
            token: self.token,
            user: self.user,
            title,
            message: body,
        };
        match self.http.post(&payload).await {
            Ok(response) => confirmed(response, classify).await,
            Err(outcome) => outcome,
        }
    }
}

fn classify(body: &[u8]) -> Outcome {
    #[derive(Deserialize)]
    struct Reply {
        status: u8,
    }

    match serde_json::from_slice::<Reply>(body) {
        Ok(Reply { status: 1 }) => Outcome::Sent,
        Ok(_) => Outcome::Permanent,
        Err(_) => Outcome::Uncertain,
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    token: &'a str,
    user: &'a str,
    title: &'a str,
    message: &'a str,
}
