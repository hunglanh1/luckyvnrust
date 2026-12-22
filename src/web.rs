use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::broadcast::error::RecvError,
};

use crate::{
    auth::{
        AppHub, DEVICE_COOKIE_NAME, DiscordOAuthConfig, GlobalRegistryPayload, SESSION_COOKIE_NAME,
        ServerModeConfig, SyncConfigUpdateReq, detect_machine_lan_ip, is_web_user_admin,
    },
    bot::{
        AccountConfig, BossFarmStartReq, BossFarmStopReq, BotManager, BroadcastMsg,
        CollectRequest, DropSlotReq, DungeonClickReq, DungeonCloseReq, DungeonScanReq,
        DungeonStartReq, DungeonStopReq,
        EnchantRunReq, FarmSettings, GlobalSettings, GuildRunReq, MapConfig, MineSettings,
        ReforgeRunReq, ScanCollectReq, TaskSettings,
    },
};

const INDEX_HTML: &str = include_str!("../web/index.html");
const LOGO_JPG: &[u8] = include_bytes!("../web/logo.jpg");
const AVATAR_JPG: &[u8] = include_bytes!("../web/avatar.jpg");
const ITEMS_JSON: &str = include_str!("../web/items.json");
const ITEMS_PAK: &[u8] = include_bytes!("../web/items.pak");
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn item_icons_map() -> &'static HashMap<&'static str, &'static [u8]> {
    static MAP: OnceLock<HashMap<&'static str, &'static [u8]>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = HashMap::new();
        let data = ITEMS_PAK;
        if data.len() < 4 {
            return map;
        }
        let count = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let mut offset = 4usize;
        for _ in 0..count {
            if offset + 2 > data.len() {
                break;
            }
            let klen = u16::from_le_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + klen + 4 > data.len() {
                break;
            }
            let key = std::str::from_utf8(&data[offset..offset + klen]).unwrap_or("");
            offset += klen;
            let dlen = u32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]) as usize;
            offset += 4;
            if offset + dlen > data.len() {
                break;
            }
            if !key.is_empty() {
                map.insert(key, &data[offset..offset + dlen]);
            }
            offset += dlen;
        }
        map
    })
}

#[derive(Deserialize)]
struct IdsReq {
    #[serde(default)]
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct IdReq {
    id: String,
}

#[derive(Deserialize)]
struct OpenPvReq {
    id: String,
    pv: u8,
}

#[derive(Deserialize)]
struct MasteryClickReq {
    id: String,
    slot: usize,
    #[serde(default)]
    right_click: bool,
}

#[derive(Deserialize)]
struct FarmToggleReq {
    #[serde(default)]
    ids: Vec<String>,
    enabled: bool,
}

#[derive(Deserialize)]
struct MineSettingsReq {
    #[serde(flatten)]
    mine: MineSettings,
    #[serde(default)]
    autoclick_command: Option<String>,
}

#[derive(Deserialize)]
struct ChangeMapReq {
    #[serde(default)]
    id: String,
    #[serde(default)]
    ids: Vec<String>,
    map_id: String,
}

#[derive(Deserialize)]
struct ImportReq {
    text: String,
    default_map_id: Option<String>,
}

#[derive(Deserialize)]
struct ActionReq {
    id: String,
    action: String,
}

#[derive(Deserialize)]
struct ChatReq {
    account_id: Option<String>,
    message: String,
}

#[derive(Deserialize)]
struct AdminRoleReq {
    discord_id: String,
    role: String,
}

#[derive(Deserialize)]
struct AdminDisableReq {
    discord_id: String,
    disabled: bool,
}

#[derive(Deserialize)]
struct AdminDiscordIdReq {
    discord_id: String,
}

#[derive(Deserialize)]
struct ActivateKeyReq {
    key: String,
    #[serde(default)]
    device_label: Option<String>,
}

#[derive(Deserialize)]
struct AdminCreateKeysReq {
    #[serde(default = "default_one")]
    count: usize,
    #[serde(default)]
    duration_days: Option<u64>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    custom_key: Option<String>,
    #[serde(default)]
    tier: String,
}

#[derive(Deserialize)]
struct AdminKeyTierReq {
    key: String,
    tier: String,
}

fn default_one() -> usize {
    1
}

#[derive(Deserialize)]
struct AdminKeyCodeReq {
    key: String,
}

#[derive(Deserialize)]
struct AdminRevokeKeyReq {
    key: String,
    revoked: bool,
}

fn summarize_user_agent(ua: &str) -> String {
    let low = ua.to_ascii_lowercase();
    let os = if low.contains("windows") {
        "Windows"
    } else if low.contains("android") {
        "Android"
    } else if low.contains("iphone") || low.contains("ipad") {
        "iOS"
    } else if low.contains("mac os") || low.contains("macintosh") {
        "macOS"
    } else if low.contains("linux") {
        "Linux"
    } else {
        "Thiết bị"
    };
    let browser = if low.contains("edg/") {
        "Edge"
    } else if low.contains("opr/") || low.contains("opera") {
        "Opera"
    } else if low.contains("firefox/") {
        "Firefox"
    } else if low.contains("chrome/") {
        "Chrome"
    } else if low.contains("safari/") {
        "Safari"
    } else {
        "Trình duyệt"
    };
    format!("{os} • {browser}")
}

pub async fn serve(hub: Arc<AppHub>, port: u16) -> std::io::Result<()> {
    hub.set_active_port(port);
    let srv = hub.server_mode_status();
    let bind_host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let addr = format!("{bind_host}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    println!("====================================================");
    println!("  LUCKYVN MANAGER (Rust + Azalea Multi-User)");
    if srv.mode == "custom" && !srv.public_url.is_empty() {
        println!("  Che do Server : HOST TUY CHINH");
        println!("  Dia chi Web   : {}", srv.public_url);
        println!("  Lang nghe     : http://{bind_host}:{port}");
    } else {
        println!("  Che do Server : LOCALHOST (Tu dong lay IP may)");
        println!("  IP may (LAN)  : {}", srv.local_ip_url);
        println!("  Localhost     : {}", srv.localhost_url);
    }
    println!("  Discord CB    : {}", srv.active_callback_url);
    println!("====================================================");

    loop {
        let (stream, _) = listener.accept().await?;
        let hub_clone = Arc::clone(&hub);
        tokio::spawn(async move {
            let _ = handle_connection(stream, hub_clone).await;
        });
    }
}

fn parse_query_params(raw_path: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some((_, query)) = raw_path.split_once('?') {
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    map
}

fn build_error_redirect(msg: &str) -> String {
    let encoded: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("auth_error", msg)
        .finish();
    format!("/?{encoded}")
}

async fn handle_connection(stream: TcpStream, hub: Arc<AppHub>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(());
    }

    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0];
    let raw_path = parts[1];
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length: usize = 0;
    let mut cookie_header: Option<String> = None;
    let mut host_header: Option<String> = None;
    let mut forwarded_proto: Option<String> = None;
    let mut forwarded_for_header: Option<String> = None;
    let mut real_ip_header: Option<String> = None;
    let mut cf_ip_header: Option<String> = None;
    let mut sync_secret_header: Option<String> = None;
    let mut user_agent_header: Option<String> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.parse::<usize>() {
                    content_length = len.min(MAX_BODY_BYTES);
                }
            } else if key.eq_ignore_ascii_case("cookie") {
                cookie_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("host") {
                host_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("x-forwarded-proto") {
                forwarded_proto = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("x-forwarded-for") {
                forwarded_for_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("x-real-ip") {
                real_ip_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("cf-connecting-ip") {
                cf_ip_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("x-sync-secret") {
                sync_secret_header = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("user-agent") {
                user_agent_header = Some(val.to_string());
            }
        }
    }

    let has_forwarded_for = forwarded_for_header.is_some();
    let proto = forwarded_proto
        .as_deref()
        .map(|p| p.split(',').next().unwrap_or("http").trim())
        .filter(|p| *p == "https" || *p == "http")
        .unwrap_or("http");
    let host = host_header
        .as_deref()
        .filter(|h| !h.is_empty())
        .unwrap_or("localhost:3000");
    let origin = format!("{proto}://{host}");
    let secure_flag = if proto == "https" { "; Secure" } else { "" };

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }

    let mut stream = reader.into_inner();
    let peer_ip_opt = stream.peer_addr().ok().map(|a| a.ip());
    let is_local_client = !has_forwarded_for
        && peer_ip_opt.is_some_and(|ip| match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
            std::net::IpAddr::V6(v6) => v6.is_loopback(),
        });
    let client_ip = cf_ip_header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            real_ip_header
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .or_else(|| {
            forwarded_for_header
                .as_deref()
                .and_then(|v| v.split(',').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .unwrap_or_else(|| match peer_ip_opt {
            Some(ip) if ip.is_loopback() => detect_machine_lan_ip(),
            Some(ip) => ip.to_string(),
            None => detect_machine_lan_ip(),
        });

    if method == "OPTIONS" {
        return write_response(&mut stream, "204 No Content", "text/plain", b"").await;
    }

    // ------------------------------------------------------------------------
    // PUBLIC STATIC & DISCORD AUTHENTICATION ROUTES
    // ------------------------------------------------------------------------
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            return write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
            )
            .await;
        }
        ("GET", "/logo.jpg") | ("GET", "/favicon.ico") => {
            return write_response(&mut stream, "200 OK", "image/jpeg", LOGO_JPG).await;
        }
        ("GET", "/avatar.jpg") => {
            return write_cached_response(&mut stream, "200 OK", "image/jpeg", AVATAR_JPG).await;
        }
        ("GET", "/items.json") => {
            return write_cached_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                ITEMS_JSON.as_bytes(),
            )
            .await;
        }
        ("GET", p) if p.starts_with("/mc-items/") => {
            let file = &p["/mc-items/".len()..];
            if let Some(bytes) = item_icons_map().get(file) {
                return write_cached_response(&mut stream, "200 OK", "image/png", bytes).await;
            }
            return write_response(&mut stream, "404 Not Found", "text/plain", b"Not found").await;
        }
        ("GET", "/healthz") => {
            let srv = hub.server_mode_status();
            return write_json(
                &mut stream,
                "200 OK",
                &json!({ "ok": true, "mode": srv.mode, "ip": srv.detected_ip, "port": srv.active_port }),
            )
            .await;
        }
        ("GET", "/api/server/mode") => {
            let srv = hub.server_mode_status();
            return write_json(&mut stream, "200 OK", &json!({ "ok": true, "server": srv })).await;
        }
        ("GET", "/api/sync/snapshot") => {
            if !hub.verify_hub_sync_secret(sync_secret_header.as_deref()) {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": "Sai mã bí mật đồng bộ hoặc Hub Server chưa bật." }),
                )
                .await;
            }
            let data = hub.export_global_registry();
            return write_json(&mut stream, "200 OK", &json!({ "ok": true, "data": data })).await;
        }
        ("POST", "/api/sync/merge") => {
            if !hub.verify_hub_sync_secret(sync_secret_header.as_deref()) {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": "Sai mã bí mật đồng bộ hoặc Hub Server chưa bật." }),
                )
                .await;
            }
            match serde_json::from_slice::<GlobalRegistryPayload>(&body) {
                Ok(incoming) => {
                    let merged = hub.merge_global_registry(incoming);
                    return write_json(&mut stream, "200 OK", &json!({ "ok": true, "data": merged })).await;
                }
                Err(err) => return write_err(&mut stream, format!("Dữ liệu đồng bộ không hợp lệ: {err}")).await,
            }
        }
        ("GET", "/api/auth/me") => {
            hub.sync_if_stale(10, false).await;
            if let Some(u) = hub.authenticate_cookie(cookie_header.as_deref()) {
                hub.touch_user_presence(&u.discord_id, cookie_header.as_deref(), &origin, &client_ip);
            }
            let status = hub.auth_status(cookie_header.as_deref(), Some(&origin), is_local_client);
            return write_json(&mut stream, "200 OK", &json!({ "ok": true, "auth": status })).await;
        }
        ("POST", "/api/auth/setup") => match serde_json::from_slice::<DiscordOAuthConfig>(&body) {
            Ok(cfg) => {
                let caller = hub.authenticate_cookie(cookie_header.as_deref());
                match hub.update_oauth_config(caller.as_ref(), cfg, is_local_client) {
                    Ok(()) => {
                        let status =
                            hub.auth_status(cookie_header.as_deref(), Some(&origin), is_local_client);
                        return write_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "ok": true, "auth": status }),
                        )
                        .await;
                    }
                    Err(err) => return write_err(&mut stream, err).await,
                }
            }
            Err(err) => return write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/auth/logout") => {
            hub.logout_cookie(cookie_header.as_deref());
            let clear_cookie = format!(
                "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_flag}"
            );
            return write_json_with_cookie(
                &mut stream,
                "200 OK",
                &json!({ "ok": true }),
                Some(&clear_cookie),
            )
            .await;
        }
        ("GET", "/auth/discord/login") => match hub.build_discord_authorize_url(&origin) {
            Ok(url) => return write_redirect(&mut stream, &url, None).await,
            Err(err) => {
                let dest = build_error_redirect(&err);
                return write_redirect(&mut stream, &dest, None).await;
            }
        },
        ("GET", "/auth/discord/callback") => {
            let params = parse_query_params(raw_path);
            if let Some(err_code) = params.get("error") {
                let desc = params
                    .get("error_description")
                    .cloned()
                    .unwrap_or_else(|| format!("Discord hủy xác thực: {err_code}"));
                let dest = build_error_redirect(&desc);
                return write_redirect(&mut stream, &dest, None).await;
            }
            let code = params.get("code").map(String::as_str).unwrap_or("");
            let state = params.get("state").map(String::as_str).unwrap_or("");
            match hub.complete_discord_oauth(code, state, &origin, &client_ip).await {
                Ok((_, token)) => {
                    let set_cookie = format!(
                        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000{secure_flag}"
                    );
                    return write_redirect(&mut stream, "/", Some(&set_cookie)).await;
                }
                Err(err) => {
                    let dest = build_error_redirect(&err);
                    return write_redirect(&mut stream, &dest, None).await;
                }
            }
        }
        _ => {}
    }

    // ------------------------------------------------------------------------
    // AUTHENTICATION GATE FOR ALL DASHBOARD & ADMIN APIs
    // ------------------------------------------------------------------------
    let Some(user) = hub.authenticate_cookie(cookie_header.as_deref()) else {
        return write_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "Chưa đăng nhập tài khoản Discord.", "unauthorized": true }),
        )
        .await;
    };

    // ------------------------------------------------------------------------
    // LICENSE KEY ACTIVATION (LOGGED-IN DISCORD USER)
    // ------------------------------------------------------------------------
    if method == "POST" && path == "/api/auth/activate-key" {
        return match serde_json::from_slice::<ActivateKeyReq>(&body) {
            Ok(req) => {
                // Pull latest global keys first so 1-key / 1-machine / 1-account holds across all webs & IPs
                let _ = hub.sync_now(false).await;
                let label = req
                    .device_label
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| user_agent_header.as_deref().map(summarize_user_agent));
                match hub.activate_license_key(
                    &user,
                    &req.key,
                    cookie_header.as_deref(),
                    label.as_deref(),
                    &origin,
                    &client_ip,
                ) {
                    Ok((device_token, _)) => {
                        let _ = hub.sync_now(true).await;
                        let updated_cookie = format!(
                            "{}; {DEVICE_COOKIE_NAME}={device_token}",
                            cookie_header.as_deref().unwrap_or("")
                        );
                        let status =
                            hub.auth_status(Some(&updated_cookie), Some(&origin), is_local_client);
                        let set_device_cookie = format!(
                            "{DEVICE_COOKIE_NAME}={device_token}; HttpOnly; SameSite=Lax; Path=/; Max-Age=315360000{secure_flag}"
                        );
                        write_json_with_cookie(
                            &mut stream,
                            "200 OK",
                            &json!({ "ok": true, "auth": status }),
                            Some(&set_device_cookie),
                        )
                        .await
                    }
                    Err(err) => write_err(&mut stream, err).await,
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        };
    }

    // ------------------------------------------------------------------------
    // ADMIN MANAGEMENT ROUTES (@realheung_, @dino9632)
    // ------------------------------------------------------------------------
    if path.starts_with("/api/admin/") {
        if !is_web_user_admin(&user) {
            return write_json(
                &mut stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": "Chỉ tài khoản quản trị viên mới có quyền truy cập." }),
            )
            .await;
        }
        return match (method, path) {
            ("GET", "/api/admin/users") => {
                let _ = hub.sync_now(true).await;
                let users = hub.list_users_admin();
                let sync = hub.sync_status();
                write_json(&mut stream, "200 OK", &json!({ "ok": true, "users": users, "sync": sync })).await
            }
            ("POST", "/api/admin/users/role") => match serde_json::from_slice::<AdminRoleReq>(&body) {
                Ok(req) => match hub.set_user_role(&user.discord_id, &req.discord_id, &req.role) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            },
            ("POST", "/api/admin/users/disable") => {
                match serde_json::from_slice::<AdminDisableReq>(&body) {
                    Ok(req) => {
                        match hub.set_user_disabled(&user.discord_id, &req.discord_id, req.disabled)
                        {
                            Ok(()) => {
                                let _ = hub.sync_now(true).await;
                                write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                            }
                            Err(err) => write_err(&mut stream, err).await,
                        }
                    }
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/users/delete") => {
                match serde_json::from_slice::<AdminDiscordIdReq>(&body) {
                    Ok(req) => match hub.delete_user(&user.discord_id, &req.discord_id) {
                        Ok(()) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("GET", "/api/admin/keys") => {
                let _ = hub.sync_now(true).await;
                let keys = hub.admin_list_keys();
                let sync = hub.sync_status();
                write_json(&mut stream, "200 OK", &json!({ "ok": true, "keys": keys, "sync": sync })).await
            }
            ("POST", "/api/admin/keys/create") => {
                match serde_json::from_slice::<AdminCreateKeysReq>(&body) {
                    Ok(req) => {
                        match hub.admin_create_keys(
                            req.count,
                            req.duration_days,
                            req.note,
                            req.custom_key,
                            req.tier,
                        ) {
                            Ok(created) => {
                                let _ = hub.sync_now(true).await;
                                write_json(&mut stream, "200 OK", &json!({ "ok": true, "keys": created }))
                                    .await
                            }
                            Err(err) => write_err(&mut stream, err).await,
                        }
                    }
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/keys/tier") => {
                match serde_json::from_slice::<AdminKeyTierReq>(&body) {
                    Ok(req) => match hub.admin_set_key_tier(&req.key, &req.tier) {
                        Ok(tier) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true, "tier": tier })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/keys/reset-device") => {
                match serde_json::from_slice::<AdminKeyCodeReq>(&body) {
                    Ok(req) => match hub.admin_reset_key_device(&req.key) {
                        Ok(()) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/keys/unbind") => {
                match serde_json::from_slice::<AdminKeyCodeReq>(&body) {
                    Ok(req) => match hub.admin_unbind_key(&req.key) {
                        Ok(()) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/keys/revoke") => {
                match serde_json::from_slice::<AdminRevokeKeyReq>(&body) {
                    Ok(req) => match hub.admin_revoke_key(&req.key, req.revoked) {
                        Ok(()) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/keys/delete") => {
                match serde_json::from_slice::<AdminKeyCodeReq>(&body) {
                    Ok(req) => match hub.admin_delete_key(&req.key) {
                        Ok(()) => {
                            let _ = hub.sync_now(true).await;
                            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("GET", "/api/admin/sync") => {
                let sync = hub.sync_status();
                write_json(&mut stream, "200 OK", &json!({ "ok": true, "sync": sync })).await
            }
            ("GET", "/api/admin/sync/export") => match hub.export_sync_config_json() {
                Ok(config_json) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "config_json": config_json })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            ("POST", "/api/admin/sync/config") => {
                match serde_json::from_slice::<SyncConfigUpdateReq>(&body) {
                    Ok(req) => match hub.update_sync_config(&user, req).await {
                        Ok(sync) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "sync": sync })).await,
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/sync/now") => match hub.sync_now(true).await {
                Ok(sync) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "sync": sync })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            ("POST", "/api/admin/server-mode") => {
                match serde_json::from_slice::<ServerModeConfig>(&body) {
                    Ok(cfg) => match hub.update_server_mode(Some(&user), cfg) {
                        Ok(srv) => {
                            let status = hub.auth_status(
                                cookie_header.as_deref(),
                                Some(&origin),
                                is_local_client,
                            );
                            write_json(
                                &mut stream,
                                "200 OK",
                                &json!({ "ok": true, "server": srv, "auth": status }),
                            )
                            .await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            ("POST", "/api/admin/discord-config") => {
                match serde_json::from_slice::<DiscordOAuthConfig>(&body) {
                    Ok(cfg) => match hub.update_oauth_config(Some(&user), cfg, true) {
                        Ok(()) => {
                            let status = hub.auth_status(
                                cookie_header.as_deref(),
                                Some(&origin),
                                is_local_client,
                            );
                            write_json(&mut stream, "200 OK", &json!({ "ok": true, "auth": status }))
                                .await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    },
                    Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
                }
            }
            _ => {
                write_json(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "ok": false, "error": "Not found" }),
                )
                .await
            }
        };
    }

    // ------------------------------------------------------------------------
    // LICENSE ENFORCEMENT GATE (1 KEY = 1 ACCOUNT & 1 DEVICE)
    // ------------------------------------------------------------------------
    let lic_eval = hub.evaluate_user_license(&user, cookie_header.as_deref());
    if !lic_eval.active {
        return write_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "ok": false,
                "license_required": true,
                "license_status": lic_eval.status,
                "error": lic_eval.reason,
            }),
        )
        .await;
    }

    // ------------------------------------------------------------------------
    // PER-USER ISOLATED BOT MANAGER ROUTES
    // ------------------------------------------------------------------------
    let manager = hub.manager_for_user(&user.discord_id);
    manager.set_auto_daily_enabled(lic_eval.allow_daily);
    manager.set_hidden_chat_event_enabled(lic_eval.allow_chat_event);

    match (method, path) {
        ("GET", "/api/state") => {
            let snap = manager.initial_dashboard();
            let payload = serde_json::to_vec(&snap).unwrap_or_default();
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &payload,
            )
            .await
        }
        ("GET", "/api/events") => handle_sse(stream, manager).await,

        ("POST", "/api/accounts") => match serde_json::from_slice::<AccountConfig>(&body) {
            Ok(mut acc) => {
                if !lic_eval.allow_nuker {
                    acc.nuker_mode = false;
                }
                match manager.upsert_account(acc, lic_eval.max_accounts) {
                    Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "account": saved })).await,
                    Err(err) => write_err(&mut stream, err).await,
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/import") => match serde_json::from_slice::<ImportReq>(&body) {
            Ok(req) => match manager.bulk_import_accounts(&req.text, req.default_map_id, lic_eval.max_accounts) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/delete") => match serde_json::from_slice::<IdsReq>(&body) {
            Ok(req) => match manager.delete_accounts(&req.ids) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/pin") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.toggle_pin(&req.id) {
                Ok(pinned) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "pinned": pinned })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/map") => match serde_json::from_slice::<ChangeMapReq>(&body) {
            Ok(req) => {
                if !req.ids.is_empty() {
                    let mut ok_count = 0usize;
                    let mut last_err: Option<String> = None;
                    for id in req.ids {
                        match manager.change_account_map(&id, req.map_id.clone()) {
                            Ok(()) => ok_count += 1,
                            Err(err) => last_err = Some(err),
                        }
                    }
                    if ok_count == 0
                        && let Some(err) = last_err
                    {
                        write_err(&mut stream, err).await
                    } else {
                        write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": ok_count })).await
                    }
                } else {
                    match manager.change_account_map(&req.id, req.map_id) {
                        Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": 1 })).await,
                        Err(err) => write_err(&mut stream, err).await,
                    }
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/start") => {
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            if ids.len() == 1 {
                match manager.start_account(&ids[0]) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": 1 })).await,
                    Err(err) => write_err(&mut stream, err).await,
                }
            } else {
                let count = manager.start_many(ids);
                write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await
            }
        }
        ("POST", "/api/accounts/stop") => {
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            let count = manager.stop_many(ids);
            write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await
        }
        ("POST", "/api/accounts/action") => match serde_json::from_slice::<ActionReq>(&body) {
            Ok(req) => match manager.trigger_action(&req.id, &req.action) {
                Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/inventory") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.get_account_inventory(&req.id) {
                Ok(inv) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "inventory": inv })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/pv") => match serde_json::from_slice::<OpenPvReq>(&body) {
            Ok(req) => match manager.open_account_pv(&req.id, req.pv).await {
                Ok(inv) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "inventory": inv })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/stats-gui") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.scan_account_stats_gui(&req.id).await {
                Ok(stats) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "stats": stats })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/mastery/open") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.open_account_mastery(&req.id).await {
                Ok(mastery) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "mastery": mastery })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/mastery/click") => {
            match serde_json::from_slice::<MasteryClickReq>(&body) {
                Ok(req) => match manager
                    .click_account_mastery_slot(&req.id, req.slot, req.right_click)
                    .await
                {
                    Ok(mastery) => {
                        write_json(&mut stream, "200 OK", &json!({ "ok": true, "mastery": mastery }))
                            .await
                    }
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/accounts/mastery/close") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => {
                manager.close_account_container(&req.id);
                write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/mastery/read") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.read_account_mastery_live(&req.id) {
                Ok(mastery) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "mastery": mastery })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/gui-cache") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => {
                let (stats, mastery) = manager.get_account_gui_cache(&req.id);
                write_json(
                    &mut stream,
                    "200 OK",
                    &json!({ "ok": true, "stats": stats, "mastery": mastery }),
                )
                .await
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/drop-slot") => match serde_json::from_slice::<DropSlotReq>(&body) {
            Ok(req) => match manager.drop_account_slot(req).await {
                Ok(inv) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "inventory": inv })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/farm") => match serde_json::from_slice::<FarmToggleReq>(&body) {
            Ok(req) => match manager.set_accounts_farm_mode(req.ids, req.enabled) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/prestige") => match serde_json::from_slice::<FarmToggleReq>(&body) {
            Ok(req) => match manager.set_accounts_auto_prestige(req.ids, req.enabled) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/auto-pv") => match serde_json::from_slice::<FarmToggleReq>(&body) {
            Ok(req) => match manager.set_accounts_auto_pv_deposit(req.ids, req.enabled) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/deposit-pv") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.deposit_account_inventory_to_pvs(&req.id).await {
                Ok(moved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "moved": moved })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/farm/settings") => match serde_json::from_slice::<FarmSettings>(&body) {
            Ok(farm) => {
                if !lic_eval.allow_auto_skill && farm.auto_skill {
                    return write_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({
                            "ok": false,
                            "error": "Chức năng Auto Skill chỉ dành cho Key Pro / Key Premium! Vui lòng nâng cấp Key để sử dụng.",
                        }),
                    )
                    .await;
                }
                match manager.update_farm_settings(farm) {
                    Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "farm": saved })).await,
                    Err(err) => write_err(&mut stream, err).await,
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/farm/boss/start") => {
            if !lic_eval.allow_boss_farm {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Farm Boss chỉ dành cho Key Premium! Vui lòng nâng cấp lên Key Premium để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<BossFarmStartReq>(&body) {
                Ok(req) => match manager.start_boss_farm_task(req) {
                    Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        },
        ("POST", "/api/farm/boss/stop") => match serde_json::from_slice::<BossFarmStopReq>(&body) {
            Ok(req) => match manager.stop_boss_farm_task(req.ids) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/dungeon/scan") => match serde_json::from_slice::<DungeonScanReq>(&body) {
            Ok(req) => match manager.scan_dungeon_gui(req).await {
                Ok(gui) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "gui": gui })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/dungeon/click") => match serde_json::from_slice::<DungeonClickReq>(&body) {
            Ok(req) => match manager.click_dungeon_slot(req).await {
                Ok(gui) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "gui": gui })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/dungeon/close") => match serde_json::from_slice::<DungeonCloseReq>(&body) {
            Ok(req) => {
                manager.close_dungeon_gui(&req.account_id);
                write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/dungeon/start") => match serde_json::from_slice::<DungeonStartReq>(&body) {
            Ok(req) => match manager.start_dungeon_task(req) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/dungeon/stop") => match serde_json::from_slice::<DungeonStopReq>(&body) {
            Ok(req) => match manager.stop_dungeon_task(req.ids) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/mine/settings") => match serde_json::from_slice::<MineSettingsReq>(&body) {
            Ok(mut req) => {
                if !lic_eval.allow_nuker {
                    req.mine.nuker_enabled = false;
                }
                match manager.update_mine_settings(req.mine, req.autoclick_command) {
                    Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "mine": saved })).await,
                    Err(err) => write_err(&mut stream, err).await,
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/accounts/mine/nuker") => {
            match serde_json::from_slice::<FarmToggleReq>(&body) {
                Ok(req) => {
                    if !lic_eval.allow_nuker && req.enabled {
                        return write_json(
                            &mut stream,
                            "403 Forbidden",
                            &json!({
                                "ok": false,
                                "error": "Chức năng Nuker chỉ dành cho Key Pro / Key Premium! Vui lòng nâng cấp Key để sử dụng.",
                            }),
                        )
                        .await;
                    }
                    match manager.set_accounts_nuker_mode(req.ids, req.enabled) {
                        Ok(count) => {
                            write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count }))
                                .await
                        }
                        Err(err) => write_err(&mut stream, err).await,
                    }
                }
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/accounts/mine/run-nuker") => {
            if !lic_eval.allow_nuker {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Nuker chỉ dành cho Key Pro / Key Premium! Vui lòng nâng cấp Key để sử dụng.",
                    }),
                )
                .await;
            }
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            match manager.trigger_nuker_now(ids) {
                Ok(count) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            }
        }
        ("POST", "/api/accounts/mine/autoclick") => {
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            match manager.trigger_autoclick_now(ids) {
                Ok(count) => {
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await
                }
                Err(err) => write_err(&mut stream, err).await,
            }
        }
        ("POST", "/api/tasks/settings") => match serde_json::from_slice::<TaskSettings>(&body) {
            Ok(tasks) => match manager.update_task_settings(tasks) {
                Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "tasks": saved })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/tasks/stop") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.stop_account_task(&req.id) {
                Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/tasks/guild") => {
            if !lic_eval.allow_guild {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Guild chỉ dành cho Key Premium! Vui lòng nâng cấp lên Key Premium để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<GuildRunReq>(&body) {
                Ok(req) => match manager.start_guild_task(req) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/tasks/enchant/scan") => {
            if !lic_eval.allow_enchant {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Auto Enchant chỉ dành cho Key Pro / Key Premium! Vui lòng nâng cấp Key để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<IdReq>(&body) {
                Ok(req) => match manager.start_enchant_scan(&req.id) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/tasks/enchant/start") => {
            if !lic_eval.allow_enchant {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Auto Enchant chỉ dành cho Key Pro / Key Premium! Vui lòng nâng cấp Key để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<EnchantRunReq>(&body) {
                Ok(req) => match manager.start_enchant_run(req) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/tasks/reforge/scan") => {
            if !lic_eval.allow_reforge {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Reforge chỉ dành cho Key Premium! Vui lòng nâng cấp lên Key Premium để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<IdReq>(&body) {
                Ok(req) => match manager.start_reforge_scan(&req.id) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("Invalid JSON: {err}")).await,
            }
        }
        ("POST", "/api/tasks/reforge/start") => {
            if !lic_eval.allow_reforge {
                return write_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({
                        "ok": false,
                        "error": "Chức năng Reforge chỉ dành cho Key Premium! Vui lòng nâng cấp lên Key Premium để sử dụng.",
                    }),
                )
                .await;
            }
            match serde_json::from_slice::<ReforgeRunReq>(&body) {
                Ok(req) => match manager.start_reforge_run(req) {
                    Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                    Err(err) => write_err(&mut stream, err).await,
                },
                Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
            }
        }
        ("POST", "/api/collect/start") => match serde_json::from_slice::<CollectRequest>(&body) {
            Ok(req) => match manager.start_collect(req) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/collect/stop") => {
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            match manager.stop_collect(ids) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            }
        }
        ("POST", "/api/collect/scan") => match serde_json::from_slice::<ScanCollectReq>(&body) {
            Ok(req) => match manager.scan_collect_items(req).await {
                Ok(items) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "items": items })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/ping") => match manager.check_ping() {
            Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
            Err(err) => write_err(&mut stream, err).await,
        },
        ("POST", "/api/stats/refresh") => {
            let ids = serde_json::from_slice::<IdsReq>(&body)
                .map(|r| r.ids)
                .unwrap_or_default();
            match manager.refresh_account_stats(ids) {
                Ok(count) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "count": count })).await,
                Err(err) => write_err(&mut stream, err).await,
            }
        }
        ("POST", "/api/chat") => match serde_json::from_slice::<ChatReq>(&body) {
            Ok(req) => match manager.send_chat(req.account_id, req.message) {
                Ok(sent) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "sent": sent })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/maps") => match serde_json::from_slice::<MapConfig>(&body) {
            Ok(map) => match manager.upsert_map(map) {
                Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "map": saved })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/maps/delete") => match serde_json::from_slice::<IdReq>(&body) {
            Ok(req) => match manager.delete_map(&req.id) {
                Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
                Err(err) => write_err(&mut stream, err).await,
            },
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/maps/reset") => match manager.reset_default_maps() {
            Ok(()) => write_json(&mut stream, "200 OK", &json!({ "ok": true })).await,
            Err(err) => write_err(&mut stream, err).await,
        },
        ("POST", "/api/settings") => match serde_json::from_slice::<GlobalSettings>(&body) {
            Ok(mut settings) => {
                if !lic_eval.allow_chat_event {
                    settings.chat_event_account_id = manager.get_settings().chat_event_account_id;
                }
                match manager.update_settings(settings) {
                    Ok(saved) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "settings": saved })).await,
                    Err(err) => write_err(&mut stream, err).await,
                }
            }
            Err(err) => write_err(&mut stream, format!("JSON không hợp lệ: {err}")).await,
        },
        ("POST", "/api/logs/clear") => {
            manager.clear_logs();
            write_json(&mut stream, "200 OK", &json!({ "ok": true })).await
        }
        _ => {
            write_json(
                &mut stream,
                "404 Not Found",
                &json!({ "ok": false, "error": "Not found" }),
            )
            .await
        }
    }
}

async fn write_err(stream: &mut TcpStream, err: String) -> std::io::Result<()> {
    write_json(
        stream,
        "400 Bad Request",
        &json!({ "ok": false, "error": err }),
    )
    .await
}

async fn write_json(
    stream: &mut TcpStream,
    status: &str,
    value: &serde_json::Value,
) -> std::io::Result<()> {
    write_json_with_cookie(stream, status, value, None).await
}

async fn write_json_with_cookie(
    stream: &mut TcpStream,
    status: &str,
    value: &serde_json::Value,
    set_cookie: Option<&str>,
) -> std::io::Result<()> {
    let payload = serde_json::to_vec(value).unwrap_or_default();
    let cookie_line = set_cookie
        .map(|c| format!("Set-Cookie: {c}\r\n"))
        .unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         {cookie_line}\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

async fn write_redirect(
    stream: &mut TcpStream,
    location: &str,
    set_cookie: Option<&str>,
) -> std::io::Result<()> {
    let cookie_line = set_cookie
        .map(|c| format!("Set-Cookie: {c}\r\n"))
        .unwrap_or_default();
    let header = format!(
        "HTTP/1.1 302 Found\r\n\
         Location: {location}\r\n\
         {cookie_line}\
         Content-Length: 0\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes()).await?;
    stream.flush().await
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn write_cached_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Cache-Control: public, max-age=86400\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn handle_sse(mut stream: TcpStream, manager: Arc<BotManager>) -> std::io::Result<()> {
    let header = "HTTP/1.1 200 OK\r\n\
                  Content-Type: text/event-stream; charset=utf-8\r\n\
                  Cache-Control: no-cache\r\n\
                  Connection: keep-alive\r\n\
                  Access-Control-Allow-Origin: *\r\n\r\n";
    stream.write_all(header.as_bytes()).await?;
    stream.flush().await?;

    let initial = serde_json::to_string(&manager.state_snapshot()).unwrap_or_default();
    let mut last_sent_state = initial.clone();
    stream
        .write_all(format!("event: state\ndata: {initial}\n\n").as_bytes())
        .await?;
    stream.flush().await?;

    let mut rx = manager.subscribe();
    let mut ticker = tokio::time::interval(Duration::from_millis(2500));

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(BroadcastMsg::Log(entry)) => {
                        let data = serde_json::to_string(&entry).unwrap_or_default();
                        if stream.write_all(format!("event: log\ndata: {data}\n\n").as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stream.flush().await;
                    }
                    Ok(BroadcastMsg::State(snap)) => {
                        let data = serde_json::to_string(&snap).unwrap_or_default();
                        if data == last_sent_state {
                            continue;
                        }
                        last_sent_state = data.clone();
                        if stream.write_all(format!("event: state\ndata: {data}\n\n").as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stream.flush().await;
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                let snap = serde_json::to_string(&manager.state_snapshot()).unwrap_or_default();
                if snap == last_sent_state {
                    // Send tiny SSE keepalive comment instead of re-sending identical full snapshot
                    if stream.write_all(b": keepalive\n\n").await.is_err() {
                        break;
                    }
                    let _ = stream.flush().await;
                    continue;
                }
                last_sent_state = snap.clone();
                if stream.write_all(format!("event: state\ndata: {snap}\n\n").as_bytes()).await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
            }
        }
    }

    Ok(())
}
