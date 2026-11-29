// Sign-in through the system browser. The app makes a secret, opens the server's
// desktop sign-in page with the secret's SHA-256 and a loopback port, and waits for the
// page to send the browser back with a one-time code. The secret never leaves native
// code: only the exchange request carries it, and the backend refuses a code that was
// issued for another app's challenge.

use crate::transport::{Transport, read_body};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, StatusCode, header};
use sha2::{Digest, Sha256};
use std::{sync::Mutex, time::Duration};
use tauri::{AppHandle, Manager, State, Url, WebviewWindow};
use tauri_plugin_opener::OpenerExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinSet,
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
const TOO_LONG: &str = "The sign-in took too long. Try again.";
const FAILED: &str = "Could not sign in through the browser. Try again.";
pub const SERVER_CHANGED: &str = "The IRCord server changed. Sign in again.";

/// The cancel handle of the browser sign-in that is waiting, if any. Starting another
/// sign-in, cancelling, and switching servers each resolve the waiting one's receiver.
#[derive(Default)]
pub struct HandoffSlot(Mutex<Option<oneshot::Sender<()>>>);

impl HandoffSlot {
    pub fn begin(&self) -> oneshot::Receiver<()> {
        let (cancel, cancelled) = oneshot::channel();
        if let Some(previous) = self.0.lock().unwrap().replace(cancel) {
            let _ = previous.send(());
        }
        cancelled
    }

    pub fn cancel(&self) {
        if let Some(cancel) = self.0.lock().unwrap().take() {
            let _ = cancel.send(());
        }
    }

    /// Called once a sign-in has dropped its receiver. A newer sign-in's handle still
    /// has its receiver, so it stays in place.
    pub fn end(&self) {
        let mut current = self.0.lock().unwrap();
        if current.as_ref().is_some_and(oneshot::Sender::is_closed) {
            *current = None;
        }
    }
}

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
    // A local server is saved as 127.0.0.1, but browsers refuse passkeys on an IP
    // address, and a loopback backend uses the relying-party ID `localhost`.
    if page.scheme() == "http" && page.host_str() == Some("127.0.0.1") {
        page.set_host(Some("localhost"))
            .expect("localhost is a valid host");
    }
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

// Answers one connection. The callback ends the wait; anything else gets an error page.
async fn serve(mut stream: TcpStream) -> Option<Result<String, &'static str>> {
    let head = read_head(&mut stream).await?;
    let (status, message, result) = match parse_request(&head) {
        Callback::Code(code) => (
            "200 OK",
            "You can close this tab and return to IRCord.",
            Some(Ok(code)),
        ),
        Callback::Cancelled => (
            "200 OK",
            "Sign-in was cancelled. You can close this tab.",
            Some(Err(CANCELLED)),
        ),
        Callback::Invalid => ("400 Bad Request", "This sign-in link is invalid.", None),
        Callback::Other => ("404 Not Found", "Not found.", None),
    };
    respond(&mut stream, status, message).await;
    result
}

// Answers requests on the loopback port until the page delivers the callback. Each
// connection is served on its own task, so an idle one can't hold up the callback.
// Other paths, such as a favicon, get a 404 and the listener keeps waiting.
async fn wait_for_code(listener: TcpListener) -> Result<String, &'static str> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(serve(stream));
                }
                // Errors such as running out of file handles repeat, so don't spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(Ok(Some(result))) = connections.join_next() => return result,
        }
    }
}

// Waits for the callback, a cancel, or the time limit, whichever comes first.
async fn wait_for_callback(
    listener: TcpListener,
    cancelled: oneshot::Receiver<()>,
    limit: Duration,
) -> Result<String, &'static str> {
    tokio::select! {
        _ = cancelled => Err(CANCELLED),
        _ = tokio::time::sleep(limit) => Err(TOO_LONG),
        code = wait_for_code(listener) => code,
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
        StatusCode::CONFLICT => {
            return Err(
                "Sign-in is paused while this account's password changes. Try again later.",
            );
        }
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
/// `LoginResult`. Starting a new sign-in cancels one that is still waiting, and so does
/// switching servers.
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
    let cancelled = transport.handoff.begin();
    let result = async {
        app.opener()
            .open_url(
                page(&server, &secret.challenge, port).as_str(),
                None::<&str>,
            )
            .map_err(|_| "Could not open your browser.")?;
        let code = wait_for_callback(listener, cancelled, WAIT).await?;
        // A switch just after the code arrived: don't sign in to a server the app left.
        if !transport.is_selected(&server) {
            return Err(SERVER_CHANGED);
        }
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.unminimize();
            let _ = main.set_focus();
        }
        let (headers, result) =
            exchange(&transport.client, &server, &code, &secret.verifier).await?;
        transport.store_new_session(&server, &headers)?;
        Ok::<_, &'static str>(result)
    }
    .await;
    transport.handoff.end();
    result.map_err(str::to_owned)
}

#[tauri::command]
pub fn cancel_browser_sign_in(transport: State<'_, Transport>) {
    transport.handoff.cancel();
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
        let local = page(&Url::parse("http://127.0.0.1:3000").unwrap(), "c", 1024);
        assert_eq!(
            local.as_str(),
            "http://localhost:3000/desktop/sign-in?challenge=c&port=1024"
        );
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

    const LIMIT: Duration = Duration::from_secs(5);

    // Fails the test instead of hanging it when the code under test stops answering.
    async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(LIMIT, future)
            .await
            .expect("finished within the test's time limit")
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
        assert!(
            within(get(port, "/favicon.ico"))
                .await
                .starts_with("HTTP/1.1 404")
        );
        assert!(
            within(get(port, "/callback"))
                .await
                .starts_with("HTTP/1.1 400")
        );
        let done = within(get(port, "/callback?code=one-time")).await;
        assert!(done.starts_with("HTTP/1.1 200"));
        assert!(done.contains("return to IRCord"));
        assert_eq!(within(waiting).await.unwrap(), Ok("one-time".into()));
        // The listener is closed once the code has arrived.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn listener_stops_when_the_page_cancels() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_code(listener));
        assert!(
            within(get(port, "/callback?error=cancelled"))
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(within(waiting).await.unwrap(), Err(CANCELLED));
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

    #[tokio::test]
    async fn an_idle_connection_does_not_hold_up_the_callback() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_code(listener));
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let started = std::time::Instant::now();
        assert!(
            within(get(port, "/callback?code=one-time"))
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(within(waiting).await.unwrap(), Ok("one-time".into()));
        assert!(started.elapsed() < READ / 2);
    }

    #[tokio::test]
    async fn the_wait_ends_on_cancel_or_time_limit() {
        let slot = HandoffSlot::default();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let waiting = tokio::spawn(wait_for_callback(listener, slot.begin(), LIMIT * 2));
        slot.cancel();
        assert_eq!(within(waiting).await.unwrap(), Err(CANCELLED));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (_cancel, cancelled) = oneshot::channel();
        assert_eq!(
            within(wait_for_callback(
                listener,
                cancelled,
                Duration::from_millis(50)
            ))
            .await,
            Err(TOO_LONG)
        );
    }

    #[tokio::test]
    async fn a_new_sign_in_replaces_the_waiting_one() {
        let slot = HandoffSlot::default();
        let first = slot.begin();
        let second = slot.begin();
        assert_eq!(within(first).await, Ok(()));
        // The first sign-in finishes after the second began: the second stays cancellable.
        slot.end();
        slot.cancel();
        assert_eq!(within(second).await, Ok(()));

        // A sign-in that finishes on its own clears its handle.
        let third = slot.begin();
        drop(third);
        slot.end();
        assert!(slot.0.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn exchange_reports_a_paused_sign_in() {
        let (server, _request) = backend(
            "HTTP/1.1 409 Conflict\r\nContent-Type: application/problem+json\r\n\
             Content-Length: 2\r\n\r\n{}",
        )
        .await;
        assert_eq!(
            exchange(&Client::new(), &server, "code", "verifier").await,
            Err("Sign-in is paused while this account's password changes. Try again later.")
        );
    }
}
