use serde::Serialize;

use super::http::{Http, http_url_or};
use crate::{Destination, Outcome};

pub(super) struct Ntfy<'a> {
    http: Http,
    topic: &'a str,
}

impl<'a> Ntfy<'a> {
    pub(super) fn new(d: Destination<'a>) -> Option<Self> {
        if !is_topic(d.target) {
            return None;
        }
        let url = http_url_or(d.endpoint, "https://ntfy.sh")?;
        Some(Self {
            http: Http::new(url).with_bearer(d.credential)?,
            topic: d.target,
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        self.http
            .send(&Payload {
                topic: self.topic,
                title,
                message: body,
            })
            .await
    }
}

fn is_topic(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

#[derive(Serialize)]
struct Payload<'a> {
    topic: &'a str,
    title: &'a str,
    message: &'a str,
}
