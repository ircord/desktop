// Sign-in through the system browser. The app makes a secret, opens the server's
// desktop sign-in page with the secret's SHA-256 and a loopback port, and waits for the
// page to send the browser back with a one-time code. The secret never leaves native
// code: only the exchange request carries it, and the backend refuses a code that was
// issued for another app's challenge.
//
// Adding the app to encrypted chats with a passkey uses the same listener. The web code
// makes a one-time key pair and passes its public key here; the page seals the passkey's
// secret to it and returns the sealed bytes with the callback. Native code only carries
// those bytes: the web code's encryption worker holds the key pair and opens them. See
// docs/desktop-sign-in.md in the frontend.
//
// Turning a passkey on from the app (wire.md 12.5.1) uses the unlock page too. The web code
// asks the server for a hand-off over the app's session and passes its id and the passkey's
// id here; the page seals the passkey's secret together with the hand-off secret, which the
// web code keeps and native code only relays.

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
const UNLOCK_PAGE: &str = "/desktop/unlock";
const CALLBACK: &str = "/callback";
const EXCHANGE: &str = "/api/v1/auth/handoff/exchange";
const WAIT: Duration = Duration::from_secs(5 * 60);
const READ: Duration = Duration::from_secs(10);
const MAX_REQUEST: usize = 8 << 10;
const MAX_CODE: usize = 64;
// A sealed hand-off (wire.md 12.5): version, HPKE's encapsulated key, and the ciphertext
// of a 32-byte secret and a credential ID of 1 to 1023 bytes, each with a 2-byte length.
// Version 2, from a turn-on (12.5.1), also carries the 32-byte hand-off secret.
const MIN_SEALED: usize = 1 + 32 + 2 + 32 + 2 + 1 + 16;
const MAX_SEALED: usize = 1 + 32 + 2 + 32 + 2 + 1023 + 16;
const HANDOFF_SECRET: usize = 32;
const MAX_RESULT: usize = 1 << 20;
const CANCELLED: &str = "The sign-in was cancelled.";
const TOO_LONG: &str = "The sign-in took too long. Try again.";
const FAILED: &str = "Could not sign in through the browser. Try again.";
pub const SERVER_CHANGED: &str = "The IRCord server changed. Sign in again.";
const UNLOCK_CANCELLED: &str = "The unlock was cancelled.";
const UNLOCK_TOO_LONG: &str = "The passkey took too long. Try again.";
const UNLOCK_FAILED: &str = "Could not use your passkey through the browser. Try again.";
const UNLOCK_SERVER_CHANGED: &str = "The IRCord server changed. Try again.";
const BAD_KEY: &str = "The app's encryption key is not valid. Try again.";
const BAD_RP: &str = "The passkey's domain is not valid.";
const BAD_TURN_ON: &str = "The passkey to turn on is not valid. Try again.";

/// The cancel handle of the browser hand-off (sign-in or passkey unlock) that is waiting,
/// if any. Starting another one, cancelling, and switching servers each resolve the
/// waiting one's receiver.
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

    /// Called once a hand-off has dropped its receiver. A newer hand-off's handle still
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

fn page_at(server: &Url, path: &str, query: &[(&str, &str)]) -> Url {
    let mut page = server
        .join(path)
        .expect("The hand-off page paths are valid");
    // A local server is saved as 127.0.0.1, but browsers refuse passkeys on an IP
    // address, and a loopback backend uses the relying-party ID `localhost`.
    if page.scheme() == "http" && page.host_str() == Some("127.0.0.1") {
        page.set_host(Some("localhost"))
            .expect("localhost is a valid host");
    }
    page.query_pairs_mut().extend_pairs(query);
    page
}

/// The sign-in page. The shell signs in without `unlock` and adds itself to encrypted
/// chats through the unlock page afterwards.
pub fn page(server: &Url, challenge: &str, port: u16) -> Url {
    let port = port.to_string();
    page_at(server, PAGE, &[("challenge", challenge), ("port", &port)])
}

/// A passkey to turn on from the app (wire.md 12.5.1): the id of the hand-off that the web
/// code created over the app's session, and the id of the passkey it is for.
#[derive(Debug, PartialEq, Eq)]
pub struct TurnOn {
    handoff: String,
    passkey: String,
}

impl TurnOn {
    /// Both ids or neither, as the unlock page accepts them: one without the other is
    /// refused rather than dropped, so a turn-on never runs as a plain unlock.
    fn from_args(
        handoff: Option<String>,
        passkey: Option<String>,
    ) -> Result<Option<Self>, &'static str> {
        match (handoff, passkey) {
            (None, None) => Ok(None),
            (Some(handoff), Some(passkey))
                if is_handoff_id(&handoff) && is_passkey_id(&passkey) =>
            {
                Ok(Some(Self { handoff, passkey }))
            }
            _ => Err(BAD_TURN_ON),
        }
    }
}

/// A hand-off id: 16 bytes in base64url without padding, in its one canonical spelling.
fn is_handoff_id(id: &str) -> bool {
    id.len() == 22
        && URL_SAFE_NO_PAD
            .decode(id)
            .is_ok_and(|bytes| bytes.len() == 16)
}

/// A passkey id, as the server lists it.
fn is_passkey_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// The unlock page, for an app that is signed in already: one passkey prompt, and the
/// secret sealed to `unlock`. `rp` names the passkeys' relying party when it differs
/// from the server's host name. With `turn_on`, the page turns that passkey on instead.
pub fn unlock_page(
    server: &Url,
    port: u16,
    unlock: &str,
    rp: Option<&str>,
    turn_on: Option<&TurnOn>,
) -> Url {
    let port = port.to_string();
    let mut query = vec![("port", port.as_str()), ("unlock", unlock)];
    query.extend(rp.map(|rp| ("rp", rp)));
    if let Some(turn_on) = turn_on {
        query.extend([
            ("handoff", turn_on.handoff.as_str()),
            ("passkey", turn_on.passkey.as_str()),
        ]);
    }
    page_at(server, UNLOCK_PAGE, &query)
}

/// The unlock command's arguments from the web code, by name, so that the two ids of a
/// turn-on cannot trade places on the way to the page.
struct UnlockArgs<'a> {
    unlock: &'a str,
    rp: Option<&'a str>,
    handoff: Option<String>,
    passkey: Option<String>,
}

/// Checks the unlock command's arguments and builds what it waits for: the unlock page on
/// `server` with the loopback `port`, and the result that page must send. With `handoff`
/// and `passkey` that is the turn-on page, which must send a hand-off secret.
fn unlock_target(
    server: &Url,
    port: u16,
    UnlockArgs {
        unlock,
        rp,
        handoff,
        passkey,
    }: UnlockArgs,
) -> Result<(Url, Expect), &'static str> {
    check_public_key(unlock)?;
    if let Some(rp) = rp {
        check_rp(rp)?;
    }
    let turn_on = TurnOn::from_args(handoff, passkey)?;
    let expect = if turn_on.is_some() {
        Expect::TurnOn
    } else {
        Expect::Unlock
    };
    Ok((
        unlock_page(server, port, unlock, rp, turn_on.as_ref()),
        expect,
    ))
}

/// A one-time X25519 public key from the web code: 32 bytes in base64url without
/// padding, in its one canonical spelling.
fn check_public_key(key: &str) -> Result<(), &'static str> {
    match URL_SAFE_NO_PAD.decode(key) {
        Ok(bytes) if bytes.len() == 32 && key.len() == 43 => Ok(()),
        _ => Err(BAD_KEY),
    }
}

/// A relying-party ID, as the unlock page accepts it.
fn check_rp(rp: &str) -> Result<(), &'static str> {
    let valid = (1..=253).contains(&rp.len())
        && rp.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte)
        });
    if valid { Ok(()) } else { Err(BAD_RP) }
}

/// Sealed bytes from the page, in base64url, of a version and size a hand-off can have.
/// A turn-on must return version 2, which carries the hand-off secret; anything else may
/// return either version. Native code can't open them; the web code's key pair does, once.
fn is_sealed(value: &str, expect: Expect) -> bool {
    URL_SAFE_NO_PAD.decode(value).is_ok_and(|bytes| {
        let secret = match bytes.first() {
            Some(1) if expect != Expect::TurnOn => 0,
            Some(2) => HANDOFF_SECRET,
            _ => return false,
        };
        (MIN_SEALED + secret..=MAX_SEALED + secret).contains(&bytes.len())
    })
}

/// What the listener waits for: the sign-in page's code, or the unlock page's sealed
/// result of an unlock or a turn-on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Code,
    Unlock,
    TurnOn,
}

/// What a page sent back: the sign-in page's code, or the unlock page's sealed result.
#[derive(Debug, Default, PartialEq, Eq)]
struct Delivery {
    code: Option<String>,
    unlock: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Delivered(Delivery),
    Cancelled,
    Invalid,
    Other,
}

/// Why the wait ended without a delivery.
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    Cancelled,
    TooLong,
}

fn parse_request(head: &str, expect: Expect) -> Callback {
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
    let mut delivery = Delivery::default();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => delivery.code = Some(value.into_owned()),
            "unlock" => delivery.unlock = Some(value.into_owned()),
            "error" => return Callback::Cancelled,
            _ => {}
        }
    }
    // A malformed result is refused, not dropped, so the app never gets less than the
    // page meant to send without saying so.
    if delivery
        .unlock
        .as_deref()
        .is_some_and(|unlock| !is_sealed(unlock, expect))
    {
        return Callback::Invalid;
    }
    match expect {
        Expect::Code => match &delivery.code {
            Some(code) if !code.is_empty() && code.len() <= MAX_CODE => {}
            _ => return Callback::Invalid,
        },
        Expect::Unlock | Expect::TurnOn => {
            if delivery.unlock.is_none() {
                return Callback::Invalid;
            }
            // The unlock page signs nothing in.
            delivery.code = None;
        }
    }
    Callback::Delivered(delivery)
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
async fn serve(mut stream: TcpStream, expect: Expect) -> Option<Result<Delivery, Stopped>> {
    let head = read_head(&mut stream).await?;
    let (status, message, result) = match (parse_request(&head, expect), expect) {
        (Callback::Delivered(delivery), _) => (
            "200 OK",
            "You can close this tab and return to IRCord.",
            Some(Ok(delivery)),
        ),
        (Callback::Cancelled, Expect::Code) => (
            "200 OK",
            "Sign-in was cancelled. You can close this tab.",
            Some(Err(Stopped::Cancelled)),
        ),
        (Callback::Cancelled, Expect::Unlock | Expect::TurnOn) => (
            "200 OK",
            "Cancelled. You can close this tab.",
            Some(Err(Stopped::Cancelled)),
        ),
        (Callback::Invalid, Expect::Code) => {
            ("400 Bad Request", "This sign-in link is invalid.", None)
        }
        (Callback::Invalid, Expect::Unlock | Expect::TurnOn) => {
            ("400 Bad Request", "This passkey link is invalid.", None)
        }
        (Callback::Other, _) => ("404 Not Found", "Not found.", None),
    };
    respond(&mut stream, status, message).await;
    result
}

// Answers requests on the loopback port until the page delivers the callback. Each
// connection is served on its own task, so an idle one can't hold up the callback.
// Other paths, such as a favicon, get a 404 and the listener keeps waiting.
async fn wait_for_delivery(listener: TcpListener, expect: Expect) -> Result<Delivery, Stopped> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(serve(stream, expect));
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
    expect: Expect,
    cancelled: oneshot::Receiver<()>,
    limit: Duration,
) -> Result<Delivery, Stopped> {
    tokio::select! {
        _ = cancelled => Err(Stopped::Cancelled),
        _ = tokio::time::sleep(limit) => Err(Stopped::TooLong),
        delivery = wait_for_delivery(listener, expect) => delivery,
    }
}

async fn listen() -> Result<(TcpListener, u16), ()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| ())?;
    let port = listener.local_addr().map_err(|_| ())?.port();
    Ok((listener, port))
}

fn focus_main(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.set_focus();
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
    let (listener, port) = listen().await.map_err(|_| FAILED)?;
    let cancelled = transport.handoff.begin();
    let result = async {
        let page = page(&server, &secret.challenge, port);
        app.opener()
            .open_url(page.as_str(), None::<&str>)
            .map_err(|_| "Could not open your browser.")?;
        let delivery = wait_for_callback(listener, Expect::Code, cancelled, WAIT)
            .await
            .map_err(|stopped| match stopped {
                Stopped::Cancelled => CANCELLED,
                Stopped::TooLong => TOO_LONG,
            })?;
        // A switch just after the code arrived: don't sign in to a server the app left.
        if !transport.is_selected(&server) {
            return Err(SERVER_CHANGED);
        }
        focus_main(&app);
        let code = delivery.code.as_deref().ok_or(FAILED)?;
        let (headers, result) =
            exchange(&transport.client, &server, code, &secret.verifier).await?;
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

#[derive(Debug, serde::Serialize)]
pub struct Unlocked {
    unlock: String,
}

/// Asks a passkey for its secret through the server's unlock page, for an app that is
/// signed in already, and resolves with `{ unlock }`: the secret sealed to `unlock`, the
/// web code's one-time public key. `rp` is the passkeys' relying-party ID when it differs
/// from the server's host name. With `handoff` and `passkey`, the page turns that passkey
/// on instead, and the result is a version 2 hand-off that only the web code, holding the
/// hand-off secret, can open. Starting another unlock or turn-on cancels one that is still
/// waiting, and so does switching servers. A cancelled turn-on rejects with the same
/// `The unlock was cancelled.` as an unlock, which the web code shows nothing for.
#[tauri::command]
pub async fn passkey_unlock(
    app: AppHandle,
    window: WebviewWindow,
    transport: State<'_, Transport>,
    unlock: String,
    rp: Option<String>,
    handoff: Option<String>,
    passkey: Option<String>,
) -> Result<Unlocked, String> {
    let server = transport.server(&window)?;
    let (listener, port) = listen().await.map_err(|_| UNLOCK_FAILED)?;
    let args = UnlockArgs {
        unlock: &unlock,
        rp: rp.as_deref(),
        handoff,
        passkey,
    };
    let (page, expect) = unlock_target(&server, port, args)?;
    let cancelled = transport.unlock.begin();
    let result = async {
        app.opener()
            .open_url(page.as_str(), None::<&str>)
            .map_err(|_| "Could not open your browser.")?;
        let delivery = wait_for_callback(listener, expect, cancelled, WAIT)
            .await
            .map_err(|stopped| match stopped {
                Stopped::Cancelled => UNLOCK_CANCELLED,
                Stopped::TooLong => UNLOCK_TOO_LONG,
            })?;
        // The result is only of use against this server's wraps.
        if !transport.is_selected(&server) {
            return Err(UNLOCK_SERVER_CHANGED);
        }
        focus_main(&app);
        let unlock = delivery.unlock.ok_or(UNLOCK_FAILED)?;
        Ok::<_, &'static str>(Unlocked { unlock })
    }
    .await;
    transport.unlock.end();
    result.map_err(str::to_owned)
}

#[tauri::command]
pub fn cancel_passkey_unlock(transport: State<'_, Transport>) {
    transport.unlock.cancel();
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

    // A public key and a sealed result of the shapes the pages use.
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    // Sealed bytes of a hand-off version, of `bytes` in all.
    fn sealed_as(version: u8, bytes: usize) -> String {
        let mut sealed = vec![7u8; bytes];
        sealed[0] = version;
        URL_SAFE_NO_PAD.encode(sealed)
    }

    fn sealed(bytes: usize) -> String {
        sealed_as(1, bytes)
    }

    const HANDOFF: &str = "AAECAwQFBgcICQoLDA0ODw";

    fn code(code: &str) -> Callback {
        Callback::Delivered(Delivery {
            code: Some(code.into()),
            unlock: None,
        })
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
    fn the_unlock_page_carries_the_public_key() {
        let server = Url::parse("https://ircord.example").unwrap();
        assert_eq!(
            unlock_page(&server, 49152, KEY, None, None).as_str(),
            format!("https://ircord.example/desktop/unlock?port=49152&unlock={KEY}")
        );
        assert_eq!(
            unlock_page(&server, 49152, KEY, Some("ircord.example"), None).as_str(),
            format!(
                "https://ircord.example/desktop/unlock?port=49152&unlock={KEY}&rp=ircord.example"
            )
        );
        // Passkeys need the local server's host name here too.
        let local = Url::parse("http://127.0.0.1:3000").unwrap();
        assert_eq!(
            unlock_page(&local, 1024, KEY, None, None).as_str(),
            format!("http://localhost:3000/desktop/unlock?port=1024&unlock={KEY}")
        );
    }

    #[test]
    fn the_turn_on_page_carries_the_hand_off_and_passkey() {
        let turn_on = TurnOn::from_args(Some(HANDOFF.into()), Some("pk_1".into()))
            .unwrap()
            .unwrap();
        let server = Url::parse("https://ircord.example").unwrap();
        assert_eq!(
            unlock_page(&server, 49152, KEY, Some("ircord.example"), Some(&turn_on)).as_str(),
            format!(
                "https://ircord.example/desktop/unlock?port=49152&unlock={KEY}&rp=ircord.example\
                 &handoff={HANDOFF}&passkey=pk_1"
            )
        );
    }

    #[test]
    fn the_unlock_command_opens_the_page_it_waits_for() {
        let server = Url::parse("https://ircord.example").unwrap();
        let target = |handoff: Option<&str>, passkey: Option<&str>| {
            let args = UnlockArgs {
                unlock: KEY,
                rp: Some("ircord.example"),
                handoff: handoff.map(str::to_owned),
                passkey: passkey.map(str::to_owned),
            };
            unlock_target(&server, 49152, args)
        };
        let unlock = format!(
            "https://ircord.example/desktop/unlock?port=49152&unlock={KEY}&rp=ircord.example"
        );
        // A passkey id as the server makes them: 24 random bytes in base64url.
        let passkey = "q1w2e3r4t5y6u7i8o9p0a1s2d3f4g5h6";
        assert_eq!(
            target(Some(HANDOFF), Some(passkey)),
            Ok((
                Url::parse(&format!("{unlock}&handoff={HANDOFF}&passkey={passkey}")).unwrap(),
                Expect::TurnOn
            ))
        );
        assert_eq!(
            target(None, None),
            Ok((Url::parse(&unlock).unwrap(), Expect::Unlock))
        );
        // One id alone, or the two swapped, is refused before any page opens.
        for (handoff, passkey) in [
            (Some(HANDOFF), None),
            (None, Some(passkey)),
            (Some(passkey), Some(HANDOFF)),
        ] {
            assert_eq!(
                target(handoff, passkey),
                Err(BAD_TURN_ON),
                "{handoff:?} {passkey:?}"
            );
        }
        // The key and the relying party are checked as before.
        let plain = || UnlockArgs {
            unlock: KEY,
            rp: None,
            handoff: None,
            passkey: None,
        };
        assert_eq!(
            unlock_target(
                &server,
                49152,
                UnlockArgs {
                    unlock: "key",
                    ..plain()
                }
            ),
            Err(BAD_KEY)
        );
        assert_eq!(
            unlock_target(
                &server,
                49152,
                UnlockArgs {
                    rp: Some("IRCord.example"),
                    ..plain()
                }
            ),
            Err(BAD_RP)
        );
    }

    #[test]
    fn hand_off_and_passkey_ids_are_checked() {
        assert_eq!(TurnOn::from_args(None, None), Ok(None));
        for passkey in ["a".to_owned(), "a".repeat(64)] {
            assert!(
                TurnOn::from_args(Some(HANDOFF.into()), Some(passkey)).is_ok_and(|t| t.is_some())
            );
        }
        // One without the other, 15 and 17 bytes, padding, the standard alphabet, a
        // non-canonical last character, and passkey ids that are empty, too long or not
        // of the server's alphabet.
        let bad = [
            (Some(HANDOFF.to_owned()), None),
            (None, Some("pk_1".to_owned())),
            (
                Some(URL_SAFE_NO_PAD.encode([0u8; 15])),
                Some("pk_1".to_owned()),
            ),
            (
                Some(URL_SAFE_NO_PAD.encode([0u8; 17])),
                Some("pk_1".to_owned()),
            ),
            (Some(format!("{HANDOFF}==")), Some("pk_1".to_owned())),
            (Some(format!("/{}", &HANDOFF[1..])), Some("pk_1".to_owned())),
            (
                Some(format!("{}x", &HANDOFF[..21])),
                Some("pk_1".to_owned()),
            ),
            (Some(HANDOFF.to_owned()), Some(String::new())),
            (Some(HANDOFF.to_owned()), Some("a".repeat(65))),
            (Some(HANDOFF.to_owned()), Some("pk 1".to_owned())),
            (Some(HANDOFF.to_owned()), Some("pk&x=1".to_owned())),
        ];
        for (handoff, passkey) in bad {
            assert_eq!(
                TurnOn::from_args(handoff.clone(), passkey.clone()),
                Err(BAD_TURN_ON),
                "{handoff:?} {passkey:?}"
            );
        }
    }

    #[test]
    fn turn_on_callbacks_need_a_hand_off_secret() {
        let request =
            |target: &str, expect| parse_request(&format!("GET {target} HTTP/1.1\r\n\r\n"), expect);
        let delivered = |unlock: &str| {
            Callback::Delivered(Delivery {
                code: None,
                unlock: Some(unlock.into()),
            })
        };
        // The sizes of wire.md 12.5 for version 2, with credential IDs of 1 and 1023 bytes.
        for bytes in [MIN_SEALED + HANDOFF_SECRET, MAX_SEALED + HANDOFF_SECRET] {
            let result = sealed_as(2, bytes);
            let target = format!("/callback?unlock={result}");
            assert_eq!(request(&target, Expect::TurnOn), delivered(&result));
            // An unlock takes either version, and ignores the secret.
            assert_eq!(request(&target, Expect::Unlock), delivered(&result));
        }
        // A turn-on refuses a version 1 result, which has no hand-off secret, and version 2
        // results of a size it cannot have.
        for unlock in [
            sealed_as(1, MIN_SEALED),
            sealed_as(1, MAX_SEALED),
            sealed_as(2, MIN_SEALED + HANDOFF_SECRET - 1),
            sealed_as(2, MAX_SEALED + HANDOFF_SECRET + 1),
            sealed_as(3, MIN_SEALED + HANDOFF_SECRET),
            sealed_as(0, MIN_SEALED),
        ] {
            assert_eq!(
                request(&format!("/callback?unlock={unlock}"), Expect::TurnOn),
                Callback::Invalid,
                "{unlock}"
            );
        }
        // Version 1 at version 2's largest size, and unknown versions, are refused anywhere.
        for unlock in [
            sealed_as(1, MAX_SEALED + HANDOFF_SECRET),
            sealed_as(3, MIN_SEALED),
        ] {
            assert_eq!(
                request(&format!("/callback?unlock={unlock}"), Expect::Unlock),
                Callback::Invalid,
                "{unlock}"
            );
        }
        assert_eq!(
            request("/callback?error=cancelled", Expect::TurnOn),
            Callback::Cancelled
        );
        assert_eq!(
            request("/callback?code=abc", Expect::TurnOn),
            Callback::Invalid
        );
    }

    #[test]
    fn public_keys_and_relying_parties_are_checked() {
        assert_eq!(check_public_key(KEY), Ok(()));
        // 31 and 33 bytes, padding, the standard alphabet, a non-canonical last character.
        for key in [
            URL_SAFE_NO_PAD.encode([0u8; 31]),
            URL_SAFE_NO_PAD.encode([0u8; 33]),
            format!("{KEY}="),
            format!("/{}", &KEY[1..]),
            format!("{}B", &KEY[..42]),
            String::new(),
        ] {
            assert_eq!(check_public_key(&key), Err(BAD_KEY), "{key}");
        }
        assert_eq!(check_rp("ircord.example"), Ok(()));
        assert_eq!(check_rp("localhost"), Ok(()));
        for rp in [
            "",
            "IRCord.example",
            "ircord.example:443",
            "a/b",
            &"a".repeat(254),
        ] {
            assert_eq!(check_rp(rp), Err(BAD_RP), "{rp}");
        }
    }

    #[test]
    fn unlock_callbacks_are_parsed() {
        let request =
            |target: &str, expect| parse_request(&format!("GET {target} HTTP/1.1\r\n\r\n"), expect);
        let result = sealed(MIN_SEALED);
        // The sign-in page sends a code, and a sealed result when the person agreed.
        assert_eq!(
            request(&format!("/callback?code=abc&unlock={result}"), Expect::Code),
            Callback::Delivered(Delivery {
                code: Some("abc".into()),
                unlock: Some(result.clone()),
            })
        );
        assert_eq!(request("/callback?code=abc", Expect::Code), code("abc"));
        assert_eq!(
            request(&format!("/callback?unlock={result}"), Expect::Code),
            Callback::Invalid
        );
        // The unlock page sends only a sealed result.
        assert_eq!(
            request(&format!("/callback?unlock={result}"), Expect::Unlock),
            Callback::Delivered(Delivery {
                code: None,
                unlock: Some(result.clone()),
            })
        );
        assert_eq!(
            request(
                &format!("/callback?code=abc&unlock={result}"),
                Expect::Unlock
            ),
            Callback::Delivered(Delivery {
                code: None,
                unlock: Some(result.clone()),
            })
        );
        assert_eq!(
            request("/callback?code=abc", Expect::Unlock),
            Callback::Invalid
        );
        assert_eq!(
            request("/callback?error=cancelled", Expect::Unlock),
            Callback::Cancelled
        );
        // Results of a size no hand-off has, or not in base64url, are refused.
        // The sizes of wire.md 12.5, with credential IDs of 1 and 1023 bytes.
        assert_eq!((MIN_SEALED, MAX_SEALED), (86, 1108));
        let largest = sealed(MAX_SEALED);
        assert_eq!(largest.len(), 1478);
        assert!(matches!(
            request(&format!("/callback?unlock={largest}"), Expect::Unlock),
            Callback::Delivered(_)
        ));
        for unlock in [
            sealed(MIN_SEALED - 1),
            sealed(MAX_SEALED + 1),
            format!("{result}="),
            result.replace('_', "/").replace('-', "+") + "+",
            String::new(),
        ] {
            assert_eq!(
                request(&format!("/callback?unlock={unlock}"), Expect::Unlock),
                Callback::Invalid,
                "{unlock}"
            );
            assert_eq!(
                request(&format!("/callback?code=abc&unlock={unlock}"), Expect::Code),
                Callback::Invalid,
                "{unlock}"
            );
        }
    }

    #[test]
    fn callback_requests_are_parsed() {
        let request =
            |target: &str| parse_request(&format!("GET {target} HTTP/1.1\r\n\r\n"), Expect::Code);
        assert_eq!(request("/callback?code=abc"), code("abc"));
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
            parse_request("POST /callback?code=abc HTTP/1.1\r\n\r\n", Expect::Code),
            Callback::Other
        );
        assert_eq!(parse_request("", Expect::Code), Callback::Invalid);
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
        let waiting = tokio::spawn(wait_for_delivery(listener, Expect::Code));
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
        assert_eq!(
            within(waiting).await.unwrap(),
            Ok(Delivery {
                code: Some("one-time".into()),
                unlock: None,
            })
        );
        // The listener is closed once the code has arrived.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn listener_stops_when_the_page_cancels() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_delivery(listener, Expect::Code));
        assert!(
            within(get(port, "/callback?error=cancelled"))
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(within(waiting).await.unwrap(), Err(Stopped::Cancelled));
    }

    #[tokio::test]
    async fn listener_waits_for_the_sealed_result() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_delivery(listener, Expect::Unlock));
        // A code alone is not what the unlock page sends.
        let refused = within(get(port, "/callback?code=one-time")).await;
        assert!(refused.starts_with("HTTP/1.1 400"));
        assert!(refused.contains("passkey link is invalid"));
        let result = sealed(200);
        let done = within(get(port, &format!("/callback?unlock={result}"))).await;
        assert!(done.starts_with("HTTP/1.1 200"));
        assert!(done.contains("return to IRCord"));
        assert_eq!(
            within(waiting).await.unwrap(),
            Ok(Delivery {
                code: None,
                unlock: Some(result),
            })
        );
        // One result for each wait: the listener is closed once it arrived.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn listener_waits_for_the_turn_on_result() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiting = tokio::spawn(wait_for_delivery(listener, Expect::TurnOn));
        // A plain unlock result carries no hand-off secret: the listener keeps waiting.
        let refused = within(get(port, &format!("/callback?unlock={}", sealed(200)))).await;
        assert!(refused.starts_with("HTTP/1.1 400"));
        assert!(refused.contains("passkey link is invalid"));
        let result = sealed_as(2, 232);
        let done = within(get(port, &format!("/callback?unlock={result}"))).await;
        assert!(done.starts_with("HTTP/1.1 200"));
        assert_eq!(
            within(waiting).await.unwrap(),
            Ok(Delivery {
                code: None,
                unlock: Some(result),
            })
        );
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
        let waiting = tokio::spawn(wait_for_delivery(listener, Expect::Code));
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let started = std::time::Instant::now();
        assert!(
            within(get(port, "/callback?code=one-time"))
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert_eq!(
            within(waiting).await.unwrap(),
            Ok(Delivery {
                code: Some("one-time".into()),
                unlock: None,
            })
        );
        assert!(started.elapsed() < READ / 2);
    }

    #[tokio::test]
    async fn the_wait_ends_on_cancel_or_time_limit() {
        let slot = HandoffSlot::default();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let waiting = tokio::spawn(wait_for_callback(
            listener,
            Expect::Code,
            slot.begin(),
            LIMIT * 2,
        ));
        slot.cancel();
        assert_eq!(within(waiting).await.unwrap(), Err(Stopped::Cancelled));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (_cancel, cancelled) = oneshot::channel();
        assert_eq!(
            within(wait_for_callback(
                listener,
                Expect::Unlock,
                cancelled,
                Duration::from_millis(50)
            ))
            .await,
            Err(Stopped::TooLong)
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
