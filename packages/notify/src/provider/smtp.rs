use std::time::Duration;

use lettre::{
    Address, Message,
    message::header::ContentType,
    transport::smtp::{
        Error as SmtpError,
        authentication::{Credentials, DEFAULT_MECHANISMS},
        client::{AsyncSmtpConnection, TlsParameters},
        extension::ClientId,
    },
};
use tokio::time::timeout;

use super::http::endpoint;
use crate::{Destination, Outcome};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Smtp<'a> {
    host: String,
    port: u16,
    implicit_tls: bool,
    from: Address,
    to: Address,
    password: &'a str,
}

impl<'a> Smtp<'a> {
    pub(super) fn new(destination: Destination<'a>) -> Option<Self> {
        let url = endpoint(destination.endpoint)?;
        let (implicit_tls, default_port) = match url.scheme() {
            "smtps" => (true, 465),
            "smtp" => (false, 587),
            _ => return None,
        };
        if url.query().is_some() || !matches!(url.path(), "" | "/") || destination.credential.is_empty() {
            return None;
        }
        Some(Self {
            host: url.host_str()?.trim_matches(['[', ']']).to_owned(),
            port: url.port().unwrap_or(default_port),
            implicit_tls,
            from: destination.sender.parse().ok()?,
            to: destination.target.parse().ok()?,
            password: destination.credential,
        })
    }

    pub(super) async fn send(self, title: &str, body: &str) -> Outcome {
        let credentials = Credentials::new(self.from.to_string(), self.password.to_owned());
        let Ok(message) = Message::builder()
            .from(self.from.into())
            .to(self.to.into())
            .subject(title.replace(['\r', '\n'], " "))
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_owned())
        else {
            return Outcome::Permanent;
        };
        let Ok(tls) = TlsParameters::new(self.host.clone()) else {
            return Outcome::Permanent;
        };
        let (implicit_tls, starttls) = if self.implicit_tls {
            (Some(tls), None)
        } else {
            (None, Some(tls))
        };
        let setup = async {
            let hello = ClientId::default();
            let mut connection =
                AsyncSmtpConnection::connect_tokio1((self.host.as_str(), self.port), None, &hello, implicit_tls, None)
                    .await?;
            if let Some(tls) = starttls {
                connection.starttls(tls, &hello).await?;
            }
            connection.auth(DEFAULT_MECHANISMS, &credentials).await?;
            Ok(connection)
        };
        // Until setup has finished, no email has been submitted.
        let mut connection = match timeout(CONNECT_TIMEOUT, setup).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return smtp_error(error, Outcome::Temporary),
            Err(_) => return Outcome::Temporary,
        };
        let email = message.formatted();
        match timeout(SEND_TIMEOUT, connection.send(message.envelope(), &email)).await {
            Ok(Ok(_)) => {
                // The server has accepted the message even if it does not
                // answer QUIT.
                let _ = timeout(Duration::from_secs(1), connection.quit()).await;
                Outcome::Sent
            }
            Ok(Err(error)) => smtp_error(error, Outcome::Uncertain),
            Err(_) => Outcome::Uncertain,
        }
    }
}

fn smtp_error(error: SmtpError, otherwise: Outcome) -> Outcome {
    if error.is_permanent() || error.is_client() {
        Outcome::Permanent
    } else if error.is_transient() {
        Outcome::Temporary
    } else {
        otherwise
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::{CONNECT_TIMEOUT, Outcome, Smtp, timeout};

    #[tokio::test]
    async fn smtp_does_not_authenticate_without_starttls() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            socket.write_all(b"220 localhost SMTP\r\n").await.unwrap();

            let mut command = String::new();
            socket.read_line(&mut command).await.unwrap();
            assert!(command.starts_with("EHLO "));
            socket.write_all(b"250-localhost\r\n250 AUTH PLAIN\r\n").await.unwrap();

            command.clear();
            assert_eq!(socket.read_line(&mut command).await.unwrap(), 0);
        });

        let smtp = Smtp {
            host: addr.ip().to_string(),
            port: addr.port(),
            implicit_tls: false,
            from: "forrit@example.test".parse().unwrap(),
            to: "recipient@example.test".parse().unwrap(),
            password: "test-password",
        };
        assert_eq!(smtp.send("New release", "Test episode").await, Outcome::Permanent);
        timeout(CONNECT_TIMEOUT, relay).await.unwrap().unwrap();
    }
}
