// Sign-in through the system browser. The app makes a secret, opens the server's
// desktop sign-in page with the secret's SHA-256 and a loopback port, and waits for the
// page to send the browser back with a one-time code. The secret never leaves native
// code: only the exchange request carries it, and the backend refuses a code that was
// issued for another app's challenge.

use crate::transport::{Transport, read_body};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, header};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tauri::{AppHandle, Manager, State, Url, WebviewWindow};
use tauri_plugin_opener::OpenerExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const PAGE: &str = "/desktop/sign-in";
const CALLBACK: &str = "/callback";
const EXCHANGE: &str = "/api/v1/auth/handoff/exchange";
const WAIT: Duration = Duration::from_secs(5 * 60);
const READ: Duration = Duration::from_secs(10);
const MAX_REQUEST: usize = 8 << 10;
const MAX_CODE: usize = 64;
const MAX_RESULT: usize = 1 << 20;
const CANCELLED: &str = "The sign-in was cancelled.";
const FAILED: &str = "Could not sign in through the browser. Try again.";

pub struct Secret {
    pub verifier: String,
    pub challenge: String,
}

impl Secret {
    pub fn new() -> Result<Self, &'static str> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| FAILED)?;
        Ok(Self::from_verifier(URL_SAFE_NO_PAD.encode(bytes)))
    }

    fn from_verifier(verifier: String) -> Self {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

pub fn page(server: &Url, challenge: &str, port: u16) -> Url {
    let mut page = server.join(PAGE).expect("The sign-in page path is valid");
    page.query_pairs_mut()
        .append_pair("challenge", challenge)
        .append_pair("port", &port.to_string());
    page
}

#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Code(String),
    Cancelled,
    Invalid,
    Other,
}

fn parse_request(head: &str) -> Callback {
    let mut parts = head.lines().next().unwrap_or_default().split(' ');
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Invalid;
    };
    let Ok(url) = Url::parse("http://127.0.0.1").and_then(|base| base.join(target)) else {
        return Callback::Invalid;
    };
    if method != "GET" || url.path() != CALLBACK || !target.starts_with('/') {
        return Callback::Other;
    }
    let mut code = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "error" => return Callback::Cancelled,
            _ => {}
        }
    }
    match code {
        Some(code) if !code.is_empty() && code.len() <= MAX_CODE => Callback::Code(code),
        _ => Callback::Invalid,
    }
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    tokio::time::timeout(READ, async {
        loop {
            let read = stream.read(&mut buffer).await.ok()?;
            if read == 0 {
                return None;
            }
            head.extend_from_slice(&buffer[..read]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                return String::from_utf8(head).ok();
            }
            if head.len() > MAX_REQUEST {
                return None;
            }
        }
    })
    .await
    .ok()
    .flatten()
}

async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>IRCord</title>\
         <body style=\"font-family:system-ui,sans-serif;text-align:center;padding:4rem 1rem\">\
         <p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

// Answers requests on the loopback port until the page delivers the callback.
// Other paths, such as a favicon, get a 404 and the listener keeps waiting.
async fn wait_for_code(listener: TcpListener) -> Result<String, &'static str> {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            continue;
        };
        let Some(head) = read_head(&mut stream).await else {
            continue;
        };
        match parse_request(&head) {
            Callback::Code(code) => {
                respond(
                    &mut stream,
                    "200 OK",
                    "You can close this tab and return to IRCord.",
                )
                .await;
                return Ok(code);
            }
            Callback::Cancelled => {
                respond(
                    &mut stream,
                    "200 OK",
                    "Sign-in was cancelled. You can close this tab.",
                )
                .await;
                return Err(CANCELLED);
            }
            Callback::Invalid => {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "This sign-in link is invalid.",
                )
                .await
            }
            Callback::Other => respond(&mut stream, "404 Not Found", "Not found.").await,
        }
    }
}

pub async fn exchange(
    client: &Client,
    server: &Url,
    code: &str,
    verifier: &str,
) -> Result<(header::HeaderMap, serde_json::Value), &'static str> {
    let url = server.join(EXCHANGE).map_err(|_| FAILED)?;
    let response = client
        .post(url)
        .header(header::ACCEPT, "application/json")
        .json(&serde_json::json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .map_err(|_| "Could not reach the IRCord server.")?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED => return Err("The sign-in expired. Try again."),
        StatusCode::TOO_MANY_REQUESTS => {
            return Err("Too many sign-in attempts. Wait a minute and try again.");
        }
        _ => return Err(FAILED),
    }
    let headers = response.headers().clone();
    let body = read_body(response, MAX_RESULT).await?;
    let result = serde_json::from_slice::<serde_json::Value>(&body).map_err(|_| FAILED)?;
    if !result
        .get("account")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(FAILED);
    }
    Ok((headers, result))
}

/// Signs the workspace in through the system browser and resolves with the backend's
/// `LoginResult`. Starting a new sign-in cancels one that is still waiting.
#[tauri::command]
pub async fn browser_sign_in(
    app: AppHandle,
    window: WebviewWindow,
    transport: State<'_, Transport>,
) -> Result<serde_json::Value, String> {
    let server = transport.server(&window)?;
    let secret = Secret::new()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| FAILED)?;
    let port = listener.local_addr().map_err(|_| FAILED)?.port();
    let (cancel, cancelled) = oneshot::channel();
    if let Some(previous) = transport.handoff.lock().unwrap().replace(cancel) {
        let _ = previous.send(());
    }
    let result = async {
        app.opener()
            .open_url(
                page(&server, &secret.challenge, port).as_str(),
                None::<&str>,
            )
            .map_err(|_| "Could not open your browser.")?;
        let code = tokio::select! {
            _ = cancelled => Err(CANCELLED),
            _ = tokio::time::sleep(WAIT) => Err("The sign-in took too long. Try again."),
            code = wait_for_code(listener) => code,
        }?;
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.unminimize();
            let _ = main.set_focus();
        }
        let (headers, result) =
            exchange(&transport.client, &server, &code, &secret.verifier).await?;
        transport.store_session(&server, &headers)?;
        Ok::<_, &'static str>(result)
    }
    .await;
    // Leave a newer sign-in's cancel handle in place.
    let mut current = transport.handoff.lock().unwrap();
    if current.as_ref().is_some_and(oneshot::Sender::is_closed) {
        *current = None;
    }
    result.map_err(str::to_owned)
}

#[tauri::command]
pub fn cancel_browser_sign_in(transport: State<'_, Transport>) {
    if let Some(cancel) = transport.handoff.lock().unwrap().take() {
        let _ = cancel.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_is_the_base64url_sha256_of_the_verifier() {
        // Computed independently: base64url(sha256(verifier)) without padding.
        let secret =
            Secret::from_verifier("dBjftJeZ4CVP-mJ0z2nYdT0fGGvXnM2EaN5zD1KUAHk".to_owned());
        assert_eq!(
            secret.challenge,
            "KW5IU_tOby90GC6BldD8Wj9L6iq3xhrlsh4A_JLbS6Y"
        );
        let secret = Secret::new().unwrap();
        assert_eq!(secret.verifier.len(), 43);
        assert_eq!(secret.challenge.len(), 43);
        assert_ne!(secret.verifier, Secret::new().unwrap().verifier);
    }

    #[test]
    fn page_is_on_the_selected_server() {
        let server = Url::parse("https://ircord.example:8443").unwrap();
        let url = page(
            &server,
            "KW5IU_tOby90GC6BldD8Wj9L6iq3xhrlsh4A_JLbS6Y",
            49152,
        );
        assert_eq!(
            url.as_str(),
            "https://ircord.example:8443/desktop/sign-in?challenge=KW5IU_tOby90GC6BldD8Wj9L6iq3xhrlsh4A_JLbS6Y&port=49152"
        );
    }

    #[test]
    fn callback_requests_are_parsed() {
        let request = |target: &str| parse_request(&format!("GET {target} HTTP/1.1\r\n\r\n"));
        assert_eq!(request("/callback?code=abc"), Callback::Code("abc".into()));
        assert_eq!(request("/callback?error=cancelled"), Callback::Cancelled);
        assert_eq!(request("/callback?code=a&error=x"), Callback::Cancelled);
        assert_eq!(request("/callback"), Callback::Invalid);
        assert_eq!(request("/callback?code="), Callback::Invalid);
        assert_eq!(
            request(&format!("/callback?code={}", "a".repeat(65))),
            Callback::Invalid
        );
        assert_eq!(request("/favicon.ico"), Callback::Other);
        assert_eq!(
            request("http://other.example/callback?code=abc"),
            Callback::Other
        );
        assert_eq!(
            parse_request("POST /callback?code=abc HTTP/1.1\r\n\r\n"),
            Callback::Other
        );
        assert_eq!(parse_request(""), Callback::Invalid);
    }

    async fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn listener_waits_for_the_callback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_code(listener));
        assert!(get(port, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, "/callback").await.starts_with("HTTP/1.1 400"));
        let done = get(port, "/callback?code=one-time").await;
        assert!(done.starts_with("HTTP/1.1 200"));
        assert!(done.contains("return to IRCord"));
        assert_eq!(waiting.await.unwrap(), Ok("one-time".into()));
        // The listener is closed once the code has arrived.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn listener_stops_when_the_page_cancels() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_code(listener));
        assert!(
            get(port, "/callback?error=cancelled")
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(waiting.await.unwrap(), Err(CANCELLED));
    }

    // A one-request backend that records the exchange and answers with `response`.
    async fn backend(response: &'static str) -> (Url, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let server = Url::parse(&format!(
            "http://127.0.0.1:{}",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                received.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&received);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_owned)
                        })
                        .and_then(|length| length.parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            String::from_utf8(received).unwrap()
        });
        (server, request)
    }

    #[tokio::test]
    async fn exchange_trades_the_code_and_secret_for_a_session() {
        let body = r#"{"account":{"id":"a1","username":"ada"}}"#;
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Set-Cookie: ircord_session=new.session; Path=/; HttpOnly; Max-Age=600\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (server, request) = backend(response).await;
        let (headers, result) = exchange(&Client::new(), &server, "one-time", "verifier")
            .await
            .unwrap();
        assert_eq!(result["account"]["username"], "ada");
        assert!(
            headers[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .starts_with("ircord_session=new.session")
        );
        let request = request.await.unwrap();
        assert!(request.starts_with("POST /api/v1/auth/handoff/exchange HTTP/1.1"));
        assert!(request.ends_with(r#"{"code":"one-time","verifier":"verifier"}"#));
    }

    #[tokio::test]
    async fn exchange_reports_an_expired_code() {
        let (server, _request) = backend(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/problem+json\r\n\
             Content-Length: 2\r\n\r\n{}",
        )
        .await;
        assert_eq!(
            exchange(&Client::new(), &server, "used", "verifier").await,
            Err("The sign-in expired. Try again.")
        );
    }
}
