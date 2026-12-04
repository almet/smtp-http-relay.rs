//! A tiny SMTP relay: an HTTP `POST /send` with a JSON body becomes an email sent over SMTP.
//!
//! Every request carries the SMTP server and credentials to use, so the binary is stateless.
//!
//! `smtp-http-relay [--bind ADDRESS]` listens on 127.0.0.1:8025 by default, or on `$IP:$PORT`
//! when hosting platforms set these environment variables (`IP` defaults to 0.0.0.0).

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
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

pub const CONFIG_FILE: &str = "smtp-http-relay.toml";

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tokens: Option<Vec<String>>,
}

impl Config {
    pub fn parse(toml: &str) -> Result<Config, String> {
        toml::from_str(toml).map_err(|e| e.to_string())
    }

    pub fn load(path: &std::path::Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn default_path() -> Result<PathBuf, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate the binary: {e}"))?;
        let dir = exe
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", exe.display()))?;
        Ok(dir.join(CONFIG_FILE))
    }
}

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

#[derive(Clone)]
pub struct AppState {
    pub mailer: Arc<dyn Mailer>,
    pub config: Arc<Config>,
}

pub fn app(mailer: Arc<dyn Mailer>, config: Config) -> Router {
    let state = AppState {
        mailer,
        config: Arc::new(config),
    };
    let cors = CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/send",
            post(send).layer(middleware::from_fn_with_state(state.clone(), require_token)),
        )
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(cors)
        .with_state(state)
}

/// Lets the request through when no tokens are configured, or when it carries one of them.
async fn require_token(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(tokens) = &state.config.tokens else {
        return next.run(request).await;
    };
    match bearer_token(request.headers()) {
        Some(presented) if tokens.iter().any(|t| constant_time_eq(t, presented)) => {
            next.run(request).await
        }
        _ => (
            [(header::WWW_AUTHENTICATE, "Bearer")],
            reply(
                StatusCode::UNAUTHORIZED,
                "missing or invalid token (expected header: Authorization: Bearer <token>)",
            ),
        )
            .into_response(),
    }
}

/// The token of an `Authorization: Bearer <token>` header, if any.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

/// Compares two secrets without leaking where they differ through timing.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn send(
    State(state): State<AppState>,
    Json(req): Json<SendRequest>,
) -> (StatusCode, Json<Reply>) {
    let message = match build_message(&req) {
        Ok(m) => m,
        Err(e) => return reply(StatusCode::BAD_REQUEST, &e),
    };
    match state.mailer.send(&req.smtp, message).await {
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
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: smtp-http-relay [--bind ADDRESS]   (default 127.0.0.1:8025, or $IP:$PORT)\n\
             Reads {CONFIG_FILE} next to the binary, if present (tokens = [\"…\"])."
        );
        std::process::exit(0);
    }
    bind_address_from(
        &args,
        std::env::var("IP").ok().as_deref(),
        std::env::var("PORT").ok().as_deref(),
    )
}

pub fn bind_address_from(args: &[String], ip: Option<&str>, port: Option<&str>) -> String {
    if let Some(i) = args.iter().position(|a| a == "--bind" || a == "-b") {
        if let Some(addr) = args.get(i + 1) {
            return addr.clone();
        }
    }
    if let Some(flag) = args.iter().find(|a| a.starts_with("--bind=")) {
        return flag["--bind=".len()..].to_string();
    }
    let Some(port) = port else {
        return "127.0.0.1:8025".to_string();
    };
    match ip.map(str::trim).filter(|ip| !ip.is_empty()) {
        Some(ip) if ip.contains(':') && !ip.starts_with('[') => format!("[{ip}]:{port}"),
        Some(ip) => format!("{ip}:{port}"),
        None => format!("0.0.0.0:{port}"),
    }
}

fn load_config() -> (Config, String) {
    let path = Config::default_path().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    let config = Config::load(&path).unwrap_or_else(|e| {
        eprintln!("invalid configuration: {e}");
        std::process::exit(2);
    });
    let summary = match &config.tokens {
        Some(tokens) => format!(
            "{} token(s) from {} required on POST /send",
            tokens.len(),
            path.display()
        ),
        None => format!("none ({} not found or without tokens)", path.display()),
    };
    (config, summary)
}

#[tokio::main]
async fn main() {
    let (config, auth) = load_config();
    let bind = bind_address();
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| {
            eprintln!("cannot listen on {bind}: {e}");
            std::process::exit(2);
        });
    println!("smtp-http-relay listening on http://{bind}  (POST /send, GET /health)");
    println!("authentication: {auth}");
    axum::serve(listener, app(Arc::new(SmtpMailer), config))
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
        post_with(mailer, Config::default(), None, json).await
    }

    async fn post_with(
        mailer: Arc<dyn Mailer>,
        config: Config,
        authorization: Option<&str>,
        json: &str,
    ) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri("/send")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://channel6.press");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let request = request.body(Body::from(json.to_string())).unwrap();
        let response = app(mailer, config).oneshot(request).await.unwrap();
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "*",
            "CORS header missing"
        );
        response.status()
    }

    fn with_tokens(tokens: &[&str]) -> Config {
        Config {
            tokens: Some(tokens.iter().map(|t| t.to_string()).collect()),
        }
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

    #[tokio::test]
    async fn requires_a_token_when_some_are_configured() {
        let config = with_tokens(&["shredder", "krang"]);
        let recorder = Arc::new(Recorder::default());
        let attempt =
            |authorization| post_with(recorder.clone(), config.clone(), authorization, TIP);
        assert_eq!(attempt(None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            attempt(Some("Bearer splinter")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(attempt(Some("Bearer ")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(attempt(Some("Basic krang")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(attempt(Some("Bearer kran")).await, StatusCode::UNAUTHORIZED);
        assert!(recorder.0.lock().unwrap().is_empty(), "nothing sent so far");
        assert_eq!(attempt(Some("Bearer krang")).await, StatusCode::OK);
        assert_eq!(attempt(Some("bearer shredder")).await, StatusCode::OK);
        assert_eq!(recorder.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_empty_token_list_refuses_everybody() {
        let status = post_with(
            Arc::new(Recorder::default()),
            with_tokens(&[]),
            Some("Bearer anything"),
            TIP,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_needs_no_token() {
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = app(Arc::new(Recorder::default()), with_tokens(&["krang"]))
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn parses_the_config_file() {
        assert_eq!(
            Config::parse("tokens = [\"a\", \"b\"]").unwrap(),
            with_tokens(&["a", "b"])
        );
        assert_eq!(Config::parse("").unwrap(), Config::default());
        assert_eq!(Config::parse("tokens = []").unwrap(), with_tokens(&[]));
        assert!(
            Config::parse("token = [\"a\"]").is_err(),
            "typos must not go unnoticed"
        );
        assert!(Config::parse("tokens = \"a\"").is_err());
    }

    #[test]
    fn picks_the_bind_address() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(bind_address_from(&[], None, None), "127.0.0.1:8025");
        assert_eq!(bind_address_from(&[], None, Some("8101")), "0.0.0.0:8101");
        assert_eq!(
            bind_address_from(&[], Some("10.0.0.7"), Some("8101")),
            "10.0.0.7:8101"
        );
        assert_eq!(
            bind_address_from(&[], Some("fd00::5:55f8"), Some("8101")),
            "[fd00::5:55f8]:8101",
            "IPv6 needs brackets"
        );
        assert_eq!(
            bind_address_from(&[], Some("fd00::5:55f8"), None),
            "127.0.0.1:8025",
            "IP alone is not enough"
        );
        assert_eq!(
            bind_address_from(
                &args(&["relay", "--bind", "[::1]:9000"]),
                Some("x"),
                Some("1")
            ),
            "[::1]:9000"
        );
        assert_eq!(
            bind_address_from(&args(&["relay", "--bind=:::9000"]), None, None),
            ":::9000"
        );
    }

    #[test]
    fn a_missing_config_file_means_no_authentication() {
        let path = std::env::temp_dir().join("smtp-http-relay-does-not-exist.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }
}
