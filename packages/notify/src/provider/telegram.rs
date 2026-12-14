use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use super::http::{Http, Text, confirmed, http_status, http_url_or};
use crate::{Destination, Outcome};

pub(super) struct Telegram<'a> {
    http: Http,
    chat: Chat<'a>,
}

impl<'a> Telegram<'a> {
    pub(super) fn new(d: Destination<'a>) -> Option<Self> {
        if d.credential.is_empty() {
            return None;
        }
        let chat = Chat::new(d.target)?;
        let mut url = http_url_or(d.endpoint, "https://api.telegram.org")?;
        let bot = format!("bot{}", d.credential);
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend([bot.as_str(), "sendMessage"]);
        Some(Self {
            http: Http::new(url),
            chat,
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        let payload = Payload {
            chat_id: self.chat,
            text: Text { title, body },
        };
        match self.http.post(&payload).await {
            Ok(response) => confirmed(response, classify).await,
            Err(outcome) => outcome,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Chat<'a> {
    Id(i64),
    Name(&'a str),
}

impl<'a> Chat<'a> {
    fn new(target: &'a str) -> Option<Self> {
        if let Ok(id) = target.parse::<i64>() {
            (id != 0).then_some(Self::Id(id))
        } else {
            let name = target.strip_prefix('@')?;
            (!name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
                .then_some(Self::Name(target))
        }
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    chat_id: Chat<'a>,
    text: Text<'a>,
}

fn classify(body: &[u8]) -> Outcome {
    #[derive(Deserialize)]
    struct Reply {
        ok: bool,
        error_code: Option<u16>,
    }

    match serde_json::from_slice::<Reply>(body) {
        Ok(Reply { ok: true, .. }) => Outcome::Sent,
        Ok(reply) => match reply.error_code.and_then(|code| StatusCode::from_u16(code).ok()) {
            Some(status) if status.is_client_error() || status.is_server_error() => http_status(status),
            _ => Outcome::Permanent,
        },
        Err(_) => Outcome::Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::{Outcome, classify};

    #[test]
    fn telegram_can_reject_a_message_in_a_successful_http_response() {
        let body = br#"{"ok":false,"error_code":429,"description":"Too Many Requests"}"#;
        assert_eq!(classify(body), Outcome::Temporary);
    }
}
