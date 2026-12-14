use serde::Serialize;

use super::http::{Http, http_url};
use crate::{Destination, Outcome};

pub(super) struct Webhook {
    http: Http,
}

impl Webhook {
    pub(super) fn new(d: Destination<'_>) -> Option<Self> {
        Some(Self {
            http: Http::new(http_url(d.endpoint)?).with_bearer(d.credential)?,
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        self.http.send(&Payload { title, body }).await
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    title: &'a str,
    body: &'a str,
}
