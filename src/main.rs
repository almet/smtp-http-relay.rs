//! A tiny SMTP relay: an HTTP `POST /send` with a JSON body becomes an email sent over SMTP.
//!
//! Every request carries the SMTP server and credentials to use, so the binary is stateless.

//! There is nothing to configure: every request carries the SMTP server and credentials
//! to use.
//!
//! `smtp-http-relay [--bind ADDRESS]` listens on 127.0.0.1:8025 by default, or on 0.0.0.0:$PORT
//! when the `PORT` environment variable is set (as hosting platforms do).

use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    extract::State,
    http::{header, Method, StatusCode},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use lettre::{
    message::{header::ContentType, Attachment, Mailbox, MultiPart, SinglePart},
    transport::smtp::authentication::Credentials,
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
};
use serde::{Deserialize, Serialize};
use tower_http::{cors::CorsLayer, limit::RequestBodyLimitLayer};

/// Max attachments 25MiB, should be plenty!
pub const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;

/// Body of `POST /send`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct SendRequest {
    pub smtp: Smtp,
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    #[serde(default)]
    pub text: String,
    /// HTML body, optional.
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    #[serde(default)]
    pub bcc: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentIn>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Smtp {
    pub host: String,
    /// Defaults to 465 (tls), 587 (starttls) or 25 (none).
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub encryption: Encryption,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    #[default]
    Tls,
    StartTls,
    /// No encryption: only for tests or local server.
    None,
}

impl Smtp {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.encryption {
            Encryption::Tls => 465,
            Encryption::StartTls => 587,
            Encryption::None => 25,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AttachmentIn {
    pub filename: String,
    pub content_type: String,
    pub content_base64: String,
}

pub fn build_message(req: &SendRequest) -> Result<Message, String> {
    let parse = |address: &str| -> Result<Mailbox, String> {
        address
            .parse::<Mailbox>()
            .map_err(|e| format!("invalid address \"{address}\": {e}"))
    };
    if req.to.is_empty() {
        return Err("no recipient (to)".to_string());
    }
    let mut message = Message::builder()
        .from(parse(&req.from)?)
        .subject(&req.subject);
    for to in &req.to {
        message = message.to(parse(to)?);
    }
    for cc in &req.cc {
        message = message.cc(parse(cc)?);
    }
    for bcc in &req.bcc {
        message = message.bcc(parse(bcc)?);
    }
    if let Some(reply_to) = &req.reply_to {
        message = message.reply_to(parse(reply_to)?);
    }
    let body = match &req.html {
        Some(html) => MultiPart::alternative_plain_html(req.text.clone(), html.clone()),
        None => MultiPart::mixed().singlepart(SinglePart::plain(req.text.clone())),
    };
    let mut mixed = MultiPart::mixed().multipart(body);
    for a in &req.attachments {
        let content = base64::engine::general_purpose::STANDARD
            .decode(a.content_base64.trim())
            .map_err(|e| format!("attachment \"{}\": invalid base64 ({e})", a.filename))?;
        let content_type = ContentType::parse(&a.content_type)
            .map_err(|e| format!("attachment \"{}\": invalid MIME type ({e})", a.filename))?;
        mixed = mixed.singlepart(Attachment::new(a.filename.clone()).body(content, content_type));
    }
    message
        .multipart(mixed)
        .map_err(|e| format!("invalid message: {e}"))
}

/// We use a trait here to us a recorder in the tests.
#[async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, smtp: &Smtp, message: Message) -> Result<(), String>;
}

pub struct SmtpMailer;

#[async_trait]
impl Mailer for SmtpMailer {
    async fn send(&self, smtp: &Smtp, message: Message) -> Result<(), String> {
        let config_error = |e: lettre::transport::smtp::Error| format!("smtp configuration: {e}");
        let mut transport = match smtp.encryption {
            Encryption::Tls => {
                AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host).map_err(config_error)?
            }
            Encryption::StartTls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
                    .map_err(config_error)?
            }
            Encryption::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host),
        }
        .port(smtp.port());
        if let (Some(u), Some(p)) = (&smtp.username, &smtp.password) {
            transport = transport.credentials(Credentials::new(u.clone(), p.clone()));
        }
        transport
            .build()
            .send(message)
            .await
            .map(|_| ())
            .map_err(|e| format!("smtp: {e}"))
    }
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn app(mailer: Arc<dyn Mailer>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE]);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/send", post(send))
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(cors)
        .with_state(mailer)
}

async fn send(
    State(mailer): State<Arc<dyn Mailer>>,
    Json(req): Json<SendRequest>,
) -> (StatusCode, Json<Reply>) {
    let message = match build_message(&req) {
        Ok(m) => m,
        Err(e) => return reply(StatusCode::BAD_REQUEST, &e),
    };
    match mailer.send(&req.smtp, message).await {
        Ok(()) => (
            StatusCode::OK,
            Json(Reply {
                ok: true,
                error: None,
            }),
        ),
        Err(e) => reply(StatusCode::BAD_GATEWAY, &e),
    }
}

fn reply(code: StatusCode, error: &str) -> (StatusCode, Json<Reply>) {
    (
        code,
        Json(Reply {
            ok: false,
            error: Some(error.to_string()),
        }),
    )
}

fn bind_address() -> String {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--bind" || a == "-b") {
        if let Some(addr) = args.get(i + 1) {
            return addr.clone();
        }
    }
    if let Some(flag) = args.iter().find(|a| a.starts_with("--bind=")) {
        return flag["--bind=".len()..].to_string();
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: smtp-http-relay [--bind ADDRESS]   (default 127.0.0.1:8025, or 0.0.0.0:$PORT)"
        );
        std::process::exit(0);
    }
    match std::env::var("PORT") {
        Ok(port) => format!("0.0.0.0:{port}"),
        Err(_) => "127.0.0.1:8025".to_string(),
    }
}

#[tokio::main]
async fn main() {
    let bind = bind_address();
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| {
            eprintln!("cannot listen on {bind}: {e}");
            std::process::exit(2);
        });
    println!("smtp-http-relay listening on http://{bind}  (POST /send, GET /health)");
    axum::serve(listener, app(Arc::new(SmtpMailer)))
        .await
        .expect("http server");
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{header, Request, StatusCode},
    };
    use std::sync::Mutex;
    use tower::ServiceExt;

    /// A mailer that records what it would have sent.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    #[async_trait]
    impl Mailer for Recorder {
        async fn send(&self, _: &Smtp, message: Message) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8(message.formatted()).unwrap());
            Ok(())
        }
    }

    /// A mailer whose SMTP server is down.
    struct Down;

    #[async_trait]
    impl Mailer for Down {
        async fn send(&self, _: &Smtp, _: Message) -> Result<(), String> {
            Err("smtp: connection refused".into())
        }
    }

    const TIP: &str = r#"{
        "smtp": {"host": "smtp.anonymous.ninja", "encryption": "starttls"},
        "from": "tipper@anonymous.ninja",
        "to": ["April O'Neil <april.oneil@channel6.press>"],
        "subject": "Documents",
        "text": "You will want to see these.",
        "attachments": [{"filename": "documents.pdf", "content_type": "application/pdf", "content_base64": "JVBERi0xLjcgZmFrZQ=="}]
    }"#;

    async fn post(mailer: Arc<dyn Mailer>, json: &str) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/send")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://channel6.press")
            .body(Body::from(json.to_string()))
            .unwrap();
        let response = app(mailer).oneshot(request).await.unwrap();
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "*",
            "CORS header missing"
        );
        response.status()
    }

    #[test]
    fn builds_the_message_with_its_attachment() {
        let raw = String::from_utf8(
            build_message(&serde_json::from_str(TIP).unwrap())
                .unwrap()
                .formatted(),
        )
        .unwrap();
        assert!(raw.contains("From: tipper@anonymous.ninja"));
        assert!(raw.contains("<april.oneil@channel6.press>"));
        assert!(raw.contains("Subject: Documents"));
        assert!(raw.contains("filename=\"documents.pdf\""));
    }

    #[tokio::test]
    async fn relays_a_request_to_the_mailer() {
        let recorder = Arc::new(Recorder::default());
        assert_eq!(post(recorder.clone(), TIP).await, StatusCode::OK);
        let sent = recorder.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("You will want to see these."));
    }

    #[tokio::test]
    async fn rejects_a_request_without_recipient() {
        let json = TIP.replace(r#"["April O'Neil <april.oneil@channel6.press>"]"#, "[]");
        assert_eq!(
            post(Arc::new(Recorder::default()), &json).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn reports_a_failing_smtp_server() {
        assert_eq!(post(Arc::new(Down), TIP).await, StatusCode::BAD_GATEWAY);
    }
}
