use serde::Serialize;
use url::form_urlencoded;

use super::http::{Http, Text, http_url};
use crate::{Destination, Outcome};

pub(super) struct Discord<'a> {
    http: Http,
    username: Option<&'a str>,
}

impl<'a> Discord<'a> {
    pub(super) fn new(d: Destination<'a>) -> Option<Self> {
        if !d.endpoint.is_empty() {
            return None;
        }
        let mut url = http_url(d.credential)?;
        // Discord does not guarantee an error for unsaved messages unless wait
        // is true.
        if url.query_pairs().any(|(key, _)| key == "wait") {
            let mut query = form_urlencoded::Serializer::new(String::new());
            query
                .extend_pairs(url.query_pairs().filter(|(key, _)| key != "wait"))
                .append_pair("wait", "true");
            url.set_query(Some(&query.finish()));
        } else {
            url.query_pairs_mut().append_pair("wait", "true");
        }
        Some(Self {
            http: Http::new(url),
            username: (!d.sender.is_empty()).then_some(d.sender),
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        self.http.send(&Payload::new(title, body, self.username)).await
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    content: Text<'a>,
    allowed_mentions: Mentions,

    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
}

impl<'a> Payload<'a> {
    fn new(title: &'a str, body: &'a str, username: Option<&'a str>) -> Self {
        Self {
            content: Text { title, body },
            allowed_mentions: Mentions { parse: [] },
            username,
        }
    }
}

#[derive(Serialize)]
struct Mentions {
    parse: [&'static str; 0],
}

#[cfg(test)]
mod tests {
    use reqwest::Client;
    use tokio::{
        io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::{Destination, Discord, Outcome, Payload};
    use crate::provider::http::http_client;

    #[tokio::test]
    async fn discord_does_not_contact_a_redirect_target() {
        let endpoint = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let redirect = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = endpoint.local_addr().unwrap();
        let location = redirect.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = endpoint.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            let mut size = 0;
            loop {
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    size = value.trim().parse().unwrap();
                }
                line.clear();
            }
            io::copy(&mut (&mut socket).take(size), &mut io::sink()).await.unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/other\r\nContent-Length: \
                         0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let credential = format!("http://{addr}/webhook/test");
        let destination = Destination {
            kind: "discord",
            endpoint: "",
            target: "",
            sender: "",
            credential: &credential,
        };
        let client = http_client(Client::builder().no_proxy()).unwrap();
        let discord = Discord::new(destination).unwrap();
        let payload = Payload::new("New release", "Test episode", discord.username);
        tokio::select! {
            result = discord.http.post_with(&client, &payload) => assert_eq!(result.unwrap_err(), Outcome::Permanent),
            result = redirect.accept() => panic!("Unexpected redirect connection: {result:?}"),
        }
        server.await.unwrap();
    }
}
