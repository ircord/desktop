#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod handoff;
mod notifications;
mod server;
mod session;
mod speech;
mod transport;
mod tray;
mod updates;

use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use tauri::RunEvent;
use tauri::{
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    http::header::{CONTENT_SECURITY_POLICY, HeaderValue},
    utils::config::{Csp, CspDirectiveSources},
    webview::{NewWindowResponse, PermissionKind, PermissionResponse},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_window_state::StateFlags;
use transport::Transport;

const WORKSPACE_STATE: StateFlags = StateFlags::SIZE
    .union(StateFlags::POSITION)
    .union(StateFlags::MAXIMIZED);

const TITLE_BAR: &str = if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(target_os = "windows") {
    "windows"
} else {
    "linux"
};

fn setup_window(app: &AppHandle) -> tauri::Result<()> {
    WebviewWindowBuilder::new(
        app,
        "setup",
        WebviewUrl::App("desktop-setup/index.html".into()),
    )
    .title("IRCord")
    .inner_size(560., 440.)
    .min_inner_size(360., 350.)
    .center()
    .build()?;
    Ok(())
}

/// What the web code learns about the shell (`window.__IRCordDesktop`).
fn desktop_marker(origin: &str, version: &str, can_check_for_updates: bool) -> serde_json::Value {
    serde_json::json!({
        "serverOrigin": origin,
        "titleBar": TITLE_BAR,
        "version": version,
        "canCheckForUpdates": can_check_for_updates,
        "supportsSpeechService": true,
        "supportsBrowserSignIn": true,
        "supportsPasskeyUnlock": true,
        "supportsPasskeyTurnOn": true,
    })
}

fn open_window(app: &AppHandle, server: &Url) -> tauri::Result<()> {
    let origin = server.origin().ascii_serialization();
    let marker = desktop_marker(
        &origin,
        &app.package_info().version.to_string(),
        updates::available(),
    );
    let desktop_marker = format!(
        "Object.defineProperty(window, '__IRCordDesktop', {{ value: Object.freeze({marker}) }});"
    );
    let open = app.clone();
    let voice_websocket = origin
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let voice_http = origin.clone();
    let dev_origin = tauri::is_dev()
        .then(|| app.config().build.dev_url.as_ref().map(Url::origin))
        .flatten();
    let mut window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("IRCord")
        .inner_size(1280., 840.)
        .min_inner_size(380., 350.)
        .initialization_script(desktop_marker)
        .on_web_resource_request(move |request, response| {
            if !matches!(request.uri().host(), Some("localhost" | "tauri.localhost")) {
                return;
            }
            if let Some(header) = response.headers_mut().get_mut(CONTENT_SECURITY_POLICY)
                && let Ok(policy) = header.to_str()
            {
                let mut directives: std::collections::HashMap<String, CspDirectiveSources> =
                    Csp::Policy(policy.to_owned()).into();
                if let Some(connections) = directives.get_mut("connect-src") {
                    connections.push(&format!("{voice_websocket}/voice/"));
                    connections.push(&format!("{voice_http}/voice/"));
                    if let Ok(value) = HeaderValue::from_str(&Csp::from(directives).to_string()) {
                        *header = value;
                    }
                }
            }
        })
        .on_permission_request(|_, kind| match kind {
            PermissionKind::Camera => PermissionResponse::Deny,
            _ => PermissionResponse::Default,
        })
        .disable_drag_drop_handler()
        .on_navigation(move |url| {
            (url.host_str() == Some("localhost") && url.scheme() == "tauri")
                || (url.host_str() == Some("tauri.localhost")
                    && matches!(url.scheme(), "http" | "https"))
                || dev_origin
                    .as_ref()
                    .is_some_and(|origin| *origin == url.origin())
                || url.as_str() == "about:blank"
        })
        .on_new_window(move |url, _| {
            if matches!(url.scheme(), "http" | "https" | "mailto") {
                let _ = open.opener().open_url(url.as_str(), None::<&str>);
            }
            NewWindowResponse::Deny
        });
    let fingerprint = Sha256::digest(origin.as_bytes());
    #[cfg(target_os = "macos")]
    {
        window = window
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            .traffic_light_position(tauri::LogicalPosition::new(15., 16.));
        let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
        window = if version.majorVersion >= 14 {
            window.data_store_identifier(fingerprint[..16].try_into().unwrap())
        } else {
            window.incognito(true)
        };
    }
    #[cfg(not(target_os = "macos"))]
    {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let fingerprint = URL_SAFE_NO_PAD.encode(fingerprint);
        let directory = app
            .path()
            .app_local_data_dir()?
            .join(format!("server-{fingerprint}"));
        window = window.decorations(false).data_directory(directory);
    }
    window.build()?;
    Ok(())
}

fn show_error(app: &AppHandle) {
    let exit = app.clone();
    app.dialog()
        .message("IRCord could not open its window. Quit IRCord and open it again.")
        .title("IRCord")
        .kind(MessageDialogKind::Error)
        .show(move |_| exit.exit(1));
}

fn open_or_focus(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(window) = app
        .get_webview_window("setup")
        .or_else(|| app.get_webview_window("main"))
    {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    } else if let Some(server) = server::configured(app)? {
        app.state::<Transport>().select(app, server.clone())?;
        open_window(app, &server)?;
    } else {
        setup_window(app)?;
    }
    Ok(())
}

fn activate(app: &AppHandle) {
    if open_or_focus(app).is_err() {
        show_error(app);
    }
}

#[derive(serde::Serialize)]
struct ServerPreview {
    origin: String,
    registration: server::Registration,
}

#[tauri::command]
async fn check_server(
    app: AppHandle,
    window: WebviewWindow,
    address: String,
) -> Result<ServerPreview, String> {
    if window.label() != "setup" {
        return Err("Open the server setup window first.".into());
    }
    let transport = app.state::<Transport>();
    let _connecting = transport
        .connecting
        .try_lock()
        .map_err(|_| "The server is already being checked.")?;
    let address = server::parse(&address)?;
    let registration = server::verify(&transport.client, &address).await?;
    Ok(ServerPreview {
        origin: address.origin().ascii_serialization(),
        registration,
    })
}

#[tauri::command]
async fn connect_server(
    app: AppHandle,
    window: WebviewWindow,
    address: String,
) -> Result<(), String> {
    if window.label() != "setup" {
        return Err("Open the server setup window first.".into());
    }
    let transport = app.state::<Transport>();
    let _connecting = transport
        .connecting
        .try_lock()
        .map_err(|_| "The server is already being checked.")?;
    let address = server::parse(&address)?;
    server::verify(&transport.client, &address).await?;
    server::save(&app, &address).map_err(|_| "Could not save the server address. Try again.")?;
    transport
        .select(&app, address.clone())
        .map_err(|_| "Could not open the IRCord session.")?;
    open_window(&app, &address).map_err(|_| "Could not open IRCord. Try again.")?;
    let _ = window.close();
    Ok(())
}

#[tauri::command]
async fn choose_server(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Open the IRCord workspace first.".into());
    }
    setup_window(&app).map_err(|_| "Could not open the server chooser.")?;
    window
        .destroy()
        .map_err(|_| "Could not close the IRCord window.".into())
}

fn main() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            activate(app)
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_denylist(&["setup"])
                .with_state_flags(WORKSPACE_STATE)
                .build(),
        );
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .manage(Transport::new().expect("Create the native IRCord client"))
        .invoke_handler(tauri::generate_handler![
            check_server,
            updates::check_for_updates,
            connect_server,
            choose_server,
            transport::api_request,
            transport::cancel_request,
            handoff::browser_sign_in,
            handoff::cancel_browser_sign_in,
            handoff::passkey_unlock,
            handoff::cancel_passkey_unlock,
            speech::speech_request,
            transport::open_socket,
            transport::send_socket,
            transport::close_socket,
            notifications::notification_permission,
            notifications::request_notification_permission,
            notifications::show_notification,
            notifications::focus_notification_window,
        ])
        .setup(|app| {
            notifications::listen(app.handle())?;
            activate(app.handle());
            if let Err(error) = tray::register(app.handle()) {
                eprintln!("Could not open the IRCord tray menu: {error}");
            }
            updates::schedule(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("Build IRCord Desktop")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            match _event {
                RunEvent::Reopen {
                    has_visible_windows: false,
                    ..
                } => activate(_app),
                RunEvent::ExitRequested {
                    code: None, api, ..
                } => api.prevent_exit(),
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_tells_the_web_code_what_the_shell_supports() {
        let marker = desktop_marker("https://ircord.example", "1.2.3", false);
        assert_eq!(
            marker,
            serde_json::json!({
                "serverOrigin": "https://ircord.example",
                "titleBar": TITLE_BAR,
                "version": "1.2.3",
                "canCheckForUpdates": false,
                "supportsSpeechService": true,
                "supportsBrowserSignIn": true,
                "supportsPasskeyUnlock": true,
                "supportsPasskeyTurnOn": true,
            })
        );
    }
}
