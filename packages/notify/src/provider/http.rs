use std::{sync::LazyLock, time::Duration};

use reqwest::{
    Client, ClientBuilder, Response, StatusCode,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
    redirect, retry,
};
use serde::{Serialize, Serializer};
use url::Url;

use crate::Outcome;

const REPLY_LIMIT: usize = 64 * 1024;

static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| http_client(Client::builder()));

pub(super) fn http_client(builder: ClientBuilder) -> reqwest::Result<Client> {
    builder
        .user_agent(concat!("Forrit/", env!("CARGO_PKG_VERSION")))
        .redirect(redirect::Policy::none())
        .retry(retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
}

pub(super) struct Http {
    url: Url,
    auth: Option<(HeaderName, HeaderValue)>,
}

impl Http {
    pub(super) fn new(url: Url) -> Self {
        Self { url, auth: None }
    }

    pub(super) fn with_header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        value.set_sensitive(true);
        self.auth = Some((name, value));
        self
    }

    pub(super) fn with_bearer(self, credential: &str) -> Option<Self> {
        if credential.is_empty() {
            return Some(self);
        }
        let value = HeaderValue::try_from(format!("Bearer {credential}")).ok()?;
        Some(self.with_header(AUTHORIZATION, value))
    }

    pub(super) async fn post(self, payload: &impl Serialize) -> Result<Response, Outcome> {
        let client = HTTP.as_ref().map_err(|_| Outcome::Permanent)?;
        self.post_with(client, payload).await
    }

    pub(super) async fn post_with(self, client: &Client, payload: &impl Serialize) -> Result<Response, Outcome> {
        let mut request = client.post(self.url).json(payload);
        if let Some((name, value)) = self.auth {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| {
            if error.is_connect() {
                Outcome::Temporary
            } else if error.is_builder() {
                Outcome::Permanent
            } else {
                // The provider can accept a request before the connection
                // fails.
                Outcome::Uncertain
            }
        })?;
        match http_status(response.status()) {
            Outcome::Sent => Ok(response),
            outcome => Err(outcome),
        }
    }

    pub(super) async fn send(self, payload: &impl Serialize) -> Outcome {
        self.post(payload)
            .await
            .map_or_else(|outcome| outcome, |_| Outcome::Sent)
    }
}

pub(super) fn endpoint(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    if !url.has_host() || !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return None;
    }
    Some(url)
}

pub(super) fn http_url(value: &str) -> Option<Url> {
    let url = endpoint(value)?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

pub(super) fn http_url_or(value: &str, default: &str) -> Option<Url> {
    http_url(if value.is_empty() { default } else { value })
}

pub(super) fn http_status(status: StatusCode) -> Outcome {
    match status {
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => Outcome::Uncertain,
        StatusCode::TOO_MANY_REQUESTS => Outcome::Temporary,
        status if status.is_success() => Outcome::Sent,
        status if status.is_server_error() => Outcome::Temporary,
        _ => Outcome::Permanent,
    }
}

pub(super) async fn confirmed(mut response: Response, classify: impl FnOnce(&[u8]) -> Outcome) -> Outcome {
    if let Some(length) = response.content_length() {
        if length > REPLY_LIMIT as u64 {
            return Outcome::Uncertain;
        }
        return response
            .bytes()
            .await
            .map_or(Outcome::Uncertain, |body| classify(&body));
    }

    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= REPLY_LIMIT - body.len() => body.extend_from_slice(&chunk),
            Ok(None) => return classify(&body),
            _ => return Outcome::Uncertain,
        }
    }
}

pub(super) struct Text<'a> {
    pub title: &'a str,
    pub body: &'a str,
}

impl Serialize for Text<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match (self.title, self.body) {
            ("", body) => serializer.serialize_str(body),
            (title, "") => serializer.serialize_str(title),
            (title, body) => serializer.collect_str(&format_args!("{title}\n{body}")),
        }
    }
}
