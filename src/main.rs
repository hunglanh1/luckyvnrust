mod auth;
mod bot;
mod web;

use std::sync::Arc;

use auth::AppHub;

#[cfg(windows)]
fn enable_windows_utf8_console() {
    let _ = std::process::Command::new("cmd")
        .args(["/C", "chcp 65001 >nul"])
        .status();
}

#[cfg(not(windows))]
fn enable_windows_utf8_console() {}

#[tokio::main]
async fn main() {
    enable_windows_utf8_console();

    let hub = AppHub::new();
    let port: u16 = hub.listen_port();
    hub.set_active_port(port);
    AppHub::spawn_background_sync(Arc::clone(&hub));

    let ctrl_c_hub = Arc::clone(&hub);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_c_hub.stop_all_bots();
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            std::process::exit(0);
        }
    });

    if let Err(err) = web::serve(hub, port).await {
        eprintln!("Khong the khoi dong web server tren port {port}: {err}");
        std::process::exit(1);
    }
}
