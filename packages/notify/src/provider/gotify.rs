use reqwest::header::{HeaderName, HeaderValue};
use serde::Serialize;

use super::http::{Http, http_url};
use crate::{Destination, Outcome};

pub(super) struct Gotify {
    http: Http,
}

impl Gotify {
    pub(super) fn new(d: Destination<'_>) -> Option<Self> {
        if d.credential.is_empty() {
            return None;
        }
        let mut url = http_url(d.endpoint)?;
        url.path_segments_mut().ok()?.pop_if_empty().push("message");
        let key = HeaderValue::from_str(d.credential).ok()?;
        Some(Self {
            http: Http::new(url).with_header(HeaderName::from_static("x-gotify-key"), key),
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        self.http.send(&Payload { title, message: body }).await
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    title: &'a str,
    message: &'a str,
}
