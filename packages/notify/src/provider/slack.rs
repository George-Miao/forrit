use serde::Serialize;

use super::http::{Http, Text, confirmed, http_url};
use crate::{Destination, Outcome};

pub(super) struct Slack {
    http: Http,
}

impl Slack {
    pub(super) fn new(d: Destination<'_>) -> Option<Self> {
        if !d.endpoint.is_empty() {
            return None;
        }
        Some(Self {
            http: Http::new(http_url(d.credential)?),
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        let payload = Payload {
            text: Text { title, body },
            mrkdwn: false,
        };
        match self.http.post(&payload).await {
            Ok(response) => confirmed(response, classify).await,
            Err(outcome) => outcome,
        }
    }
}

fn classify(body: &[u8]) -> Outcome {
    if body.trim_ascii() == b"ok" {
        Outcome::Sent
    } else {
        Outcome::Uncertain
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    text: Text<'a>,
    mrkdwn: bool,
}
