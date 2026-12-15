use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Local;
use parking_lot::Mutex;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::bot::{BotManager, ManagerStore};

const AUTH_STORE_FILE: &str = "auth-store.json";
const SYNC_CONFIG_FILE: &str = "sync-config.json";
const GLOBAL_GIST_FILENAME: &str = "luckyvn-global-auth.json";
const USERS_DIR_NAME: &str = "users";
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600; // 30 days
pub const SESSION_COOKIE_NAME: &str = "lvn_session";
pub const DEVICE_COOKIE_NAME: &str = "lvn_device";
pub const OWNER_ADMIN_DISCORD_ID: &str = "903536141083488306";
pub const MINI_MAX_ACCOUNTS: usize = 5;
pub const PRO_MAX_ACCOUNTS: usize = 15;
pub const PREMIUM_MAX_ACCOUNTS: usize = 20;

pub fn is_owner_admin(discord_id: &str) -> bool {
    discord_id == OWNER_ADMIN_DISCORD_ID
}

pub fn is_owner_admin_username(username: &str) -> bool {
    let u = username.trim().trim_start_matches('@').to_ascii_lowercase();
    matches!(u.as_str(), "realheung_" | "dino9632")
}

pub fn is_owner_admin_user(discord_id: &str, username: &str) -> bool {
    is_owner_admin(discord_id) || is_owner_admin_username(username)
}

pub fn is_web_user_admin(user: &WebUser) -> bool {
    is_owner_admin_user(&user.discord_id, &user.username)
}

fn is_admin_id_in_store(store: &AuthStore, discord_id: &str) -> bool {
    is_owner_admin(discord_id)
        || store
            .users
            .iter()
            .any(|u| u.discord_id == discord_id && is_owner_admin_username(&u.username))
}

fn default_sync_mode() -> String {
    "off".to_string()
}

pub fn normalize_sync_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "github_gist" | "gist" => "github_gist".to_string(),
        "firebase" | "firebase_rtdb" => "firebase".to_string(),
        "hub_server" | "server" => "hub_server".to_string(),
        "hub_client" | "client" | "hub" => "hub_client".to_string(),
        _ => "off".to_string(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CentralSyncConfig {
    #[serde(default = "default_sync_mode")]
    pub mode: String, // "off" | "github_gist" | "firebase" | "hub_server" | "hub_client"
    #[serde(default)]
    pub endpoint_url: String,
    #[serde(default)]
    pub gist_id: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub instance_name: String,
}

impl Default for CentralSyncConfig {
    fn default() -> Self {
        Self {
            mode: default_sync_mode(),
            endpoint_url: String::new(),
            gist_id: String::new(),
            token: String::new(),
            instance_name: String::new(),
        }
    }
}

impl CentralSyncConfig {
    pub fn is_remote_enabled(&self) -> bool {
        match self.mode.as_str() {
            "github_gist" => !self.gist_id.trim().is_empty() && !self.token.trim().is_empty(),
            "firebase" => !self.endpoint_url.trim().is_empty(),
            "hub_client" => !self.endpoint_url.trim().is_empty() && !self.token.trim().is_empty(),
            _ => false,
        }
    }

    pub fn is_hub_server(&self) -> bool {
        self.mode == "hub_server" && !self.token.trim().is_empty()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SyncStatusDto {
    pub mode: String,
    pub enabled: bool,
    pub endpoint_url: String,
    pub gist_id: String,
    pub has_token: bool,
    pub instance_name: String,
    pub last_sync_at: Option<String>,
    pub last_sync_ok: bool,
    pub last_sync_error: String,
    pub total_webs_seen: usize,
    pub total_ips_seen: usize,
    pub config_source: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SyncConfigUpdateReq {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub endpoint_url: String,
    #[serde(default)]
    pub gist_id: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub instance_name: String,
    #[serde(default)]
    pub auto_create_gist: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct GlobalRegistryPayload {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at_unix: i64,
    #[serde(default)]
    pub users: Vec<WebUser>,
    #[serde(default)]
    pub keys: Vec<LicenseKey>,
    #[serde(default)]
    pub deleted_keys: HashMap<String, i64>,
    #[serde(default)]
    pub deleted_users: HashMap<String, i64>,
}

#[derive(Clone, Debug, Default)]
struct SyncRuntimeMeta {
    last_sync_at: Option<String>,
    last_sync_instant: Option<Instant>,
    last_sync_ok: bool,
    last_sync_error: String,
}

pub fn default_key_tier() -> String {
    "pro".to_string()
}

pub fn normalize_key_tier(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    match t.as_str() {
        "premium" => "premium".to_string(),
        "mini" => "mini".to_string(),
        // Legacy "standard" keys seamlessly migrate to "pro" (Key Pro)
        _ => "pro".to_string(),
    }
}

pub fn key_tier_rank(tier: &str) -> u8 {
    match normalize_key_tier(tier).as_str() {
        "premium" => 3,
        "pro" => 2,
        "mini" => 1,
        _ => 0,
    }
}

pub fn tier_max_accounts(tier: &str) -> Option<usize> {
    match tier {
        "admin" => None,
        "premium" => Some(PREMIUM_MAX_ACCOUNTS),
        "mini" => Some(MINI_MAX_ACCOUNTS),
        _ => Some(PRO_MAX_ACCOUNTS),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct DiscordOAuthConfig {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub redirect_uri: String,
}

fn default_server_mode() -> String {
    "localhost".to_string()
}

fn default_server_port() -> u16 {
    3000
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerModeConfig {
    #[serde(default = "default_server_mode")]
    pub mode: String, // "localhost" | "custom"
    #[serde(default)]
    pub user_selected: bool,
    #[serde(default = "default_server_port")]
    pub localhost_port: u16,
    #[serde(default)]
    pub public_url: String,
}

impl Default for ServerModeConfig {
    fn default() -> Self {
        Self {
            mode: default_server_mode(),
            user_selected: false,
            localhost_port: default_server_port(),
            public_url: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ServerModeStatusDto {
    pub mode: String, // "localhost" | "custom"
    pub detected_ip: String,
    pub active_port: u16,
    pub localhost_port: u16,
    pub local_ip_url: String,
    pub localhost_url: String,
    pub public_url: String,
    pub active_base_url: String,
    pub active_callback_url: String,
    pub local_ip_callback_url: String,
    pub localhost_callback_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebUser {
    pub discord_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: String,
    pub role: String, // "admin" | "user"
    #[serde(default)]
    pub disabled: bool,
    pub created_at: String,
    pub last_login_at: String,
    #[serde(default)]
    pub last_web_url: String,
    #[serde(default)]
    pub last_ip: String,
    #[serde(default)]
    pub known_webs: Vec<String>,
    #[serde(default)]
    pub known_ips: Vec<String>,
    #[serde(default)]
    pub last_mc_accounts: usize,
    #[serde(default)]
    pub last_mc_running: usize,
    #[serde(default)]
    pub updated_at_unix: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRecord {
    pub token: String,
    pub discord_id: String,
    pub expires_at_unix: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LicenseKey {
    pub key: String,
    #[serde(default = "default_key_tier")]
    pub tier: String, // "standard" | "premium"
    #[serde(default)]
    pub note: String,
    pub created_at: String,
    #[serde(default)]
    pub duration_days: Option<u64>,
    #[serde(default)]
    pub expires_at_unix: Option<i64>,
    #[serde(default)]
    pub bound_discord_id: Option<String>,
    #[serde(default)]
    pub bound_device_id: Option<String>,
    #[serde(default)]
    pub bound_device_label: Option<String>,
    #[serde(default)]
    pub activated_at: Option<String>,
    #[serde(default)]
    pub activated_web_url: Option<String>,
    #[serde(default)]
    pub activated_ip: Option<String>,
    #[serde(default)]
    pub last_seen_web_url: Option<String>,
    #[serde(default)]
    pub last_seen_ip: Option<String>,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub updated_at_unix: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct AuthStore {
    #[serde(default)]
    oauth: DiscordOAuthConfig,
    #[serde(default)]
    server: ServerModeConfig,
    #[serde(default)]
    sync: CentralSyncConfig,
    #[serde(default)]
    users: Vec<WebUser>,
    #[serde(default)]
    sessions: Vec<SessionRecord>,
    #[serde(default)]
    keys: Vec<LicenseKey>,
    #[serde(default)]
    deleted_keys: HashMap<String, i64>,
    #[serde(default)]
    deleted_users: HashMap<String, i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AdminKeyDto {
    pub key: String,
    pub tier: String, // "standard" | "premium"
    pub max_accounts: usize,
    pub note: String,
    pub created_at: String,
    pub duration_days: Option<u64>,
    pub expires_at_unix: Option<i64>,
    pub expires_at_text: String,
    pub bound_discord_id: Option<String>,
    pub bound_username: Option<String>,
    pub bound_device_bound: bool,
    pub bound_device_label: Option<String>,
    pub activated_at: Option<String>,
    pub activated_web_url: Option<String>,
    pub activated_ip: Option<String>,
    pub last_seen_web_url: Option<String>,
    pub last_seen_ip: Option<String>,
    pub last_seen_at: Option<String>,
    pub revoked: bool,
    pub status: String, // "unused" | "active" | "expired" | "revoked"
}

#[derive(Clone, Debug, Serialize)]
pub struct AdminUserSummaryDto {
    pub discord_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: String,
    pub role: String,
    pub disabled: bool,
    pub created_at: String,
    pub last_login_at: String,
    pub last_web_url: String,
    pub last_ip: String,
    pub known_webs: Vec<String>,
    pub known_ips: Vec<String>,
    pub mc_accounts: usize,
    pub mc_running: usize,
    pub license_key: Option<String>,
    pub license_status: String,
    pub license_tier: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AuthStatusDto {
    pub oauth_configured: bool,
    pub authenticated: bool,
    pub is_admin: bool,
    pub client_id: String,
    pub has_client_secret: bool,
    pub redirect_uri: String,
    pub user: Option<WebUser>,
    pub user_count: usize,
    pub license_active: bool,
    pub license_status: String, // "none" | "admin" | "active" | "required" | "device_mismatch" | "expired" | "revoked"
    pub license_reason: String,
    pub license_key_masked: Option<String>,
    pub license_expires_text: Option<String>,
    pub license_tier: String, // "none" | "mini" | "pro" | "premium" | "admin"
    pub license_max_accounts: Option<usize>,
    pub allow_guild: bool,
    pub allow_reforge: bool,
    pub allow_enchant: bool,
    pub allow_nuker: bool,
    pub allow_auto_skill: bool,
    pub allow_boss_farm: bool,
    pub allow_daily: bool,
    pub allow_chat_event: bool,
    pub can_reconfigure_oauth: bool,
    pub server: ServerModeStatusDto,
}

#[derive(Clone, Debug)]
pub struct LicenseEvaluation {
    pub active: bool,
    pub status: String,
    pub reason: String,
    pub key_masked: Option<String>,
    pub expires_text: Option<String>,
    pub tier: String,
    pub max_accounts: Option<usize>,
    pub allow_guild: bool,
    pub allow_reforge: bool,
    pub allow_enchant: bool,
    pub allow_nuker: bool,
    pub allow_auto_skill: bool,
    pub allow_boss_farm: bool,
    pub allow_daily: bool,
    pub allow_chat_event: bool,
}

#[derive(Deserialize)]
struct DiscordTokenResp {
    access_token: String,
}

#[derive(Deserialize)]
struct DiscordUserResp {
    id: String,
    username: String,
    #[serde(default)]
    global_name: Option<String>,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default)]
    discriminator: Option<String>,
}

pub fn detect_machine_lan_ip() -> String {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(addr) = socket.local_addr()
    {
        let ip = addr.ip();
        if ip.is_ipv4() && !ip.is_loopback() && !ip.is_unspecified() {
            return ip.to_string();
        }
    }
    "127.0.0.1".to_string()
}

fn base_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DATA_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn auth_store_path() -> PathBuf {
    base_dir().join(AUTH_STORE_FILE)
}

fn sync_config_path() -> PathBuf {
    base_dir().join(SYNC_CONFIG_FILE)
}

fn push_unique_capped(list: &mut Vec<String>, val: &str, cap: usize) {
    let clean = val.trim();
    if clean.is_empty() {
        return;
    }
    if let Some(pos) = list.iter().position(|x| x.eq_ignore_ascii_case(clean)) {
        list.remove(pos);
    }
    list.insert(0, clean.to_string());
    if list.len() > cap {
        list.truncate(cap);
    }
}

fn clean_web_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').chars().take(160).collect()
}

fn clean_ip_label(raw: &str) -> String {
    raw.trim().chars().take(80).collect()
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() || ab.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_firebase_json_url(raw: &str, token: &str) -> Result<String, String> {
    let mut base = raw.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err("Thiếu địa chỉ Firebase Realtime Database.".to_string());
    }
    if !base.starts_with("http://") && !base.starts_with("https://") {
        base = format!("https://{base}");
    }
    let (path_part, existing_query) = match base.split_once('?') {
        Some((p, q)) => (p.trim_end_matches('/'), Some(q)),
        None => (base.as_str(), None),
    };
    let json_path = if path_part.ends_with(".json") {
        path_part.to_string()
    } else if path_part.matches('/').count() <= 2 {
        format!("{path_part}/luckyvn_global_auth.json")
    } else {
        format!("{path_part}.json")
    };
    let tok = token.trim();
    let url = if let Some(q) = existing_query {
        if tok.is_empty() || q.contains("auth=") {
            format!("{json_path}?{q}")
        } else {
            format!("{json_path}?{q}&auth={tok}")
        }
    } else if !tok.is_empty() {
        format!("{json_path}?auth={tok}")
    } else {
        json_path
    };
    Ok(url)
}

fn sanitize_discord_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_digit()).collect()
}

fn user_store_path(discord_id: &str) -> PathBuf {
    let safe = sanitize_discord_id(discord_id);
    let folder = if safe.is_empty() {
        "unknown".to_string()
    } else {
        safe
    };
    base_dir()
        .join(USERS_DIR_NAME)
        .join(folder)
        .join("manager.json")
}

fn random_hex_32() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn generate_license_key_code(tier: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut chars = Vec::with_capacity(12);
    for b in bytes {
        chars.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
    }
    let prefix = match tier {
        "premium" => "PREM",
        "mini" => "MINI",
        _ => "PRO",
    };
    format!(
        "{prefix}-{}{}{}{}-{}{}{}{}-{}{}{}{}",
        chars[0], chars[1], chars[2], chars[3],
        chars[4], chars[5], chars[6], chars[7],
        chars[8], chars[9], chars[10], chars[11]
    )
}

fn normalize_key(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn mask_key(key: &str) -> String {
    if key.len() <= 8 {
        return key.to_string();
    }
    format!("{}••••{}", &key[..4], &key[key.len() - 4..])
}

fn format_expiry_unix(exp: Option<i64>, duration_days: Option<u64>, activated: bool) -> String {
    if let Some(ts) = exp {
        if let Some(dt) = chrono::DateTime::from_timestamp(ts, 0) {
            return dt.with_timezone(&Local).format("%d/%m/%Y %H:%M").to_string();
        }
    }
    if !activated
        && let Some(days) = duration_days
        && days > 0
    {
        return format!("{days} ngày từ lúc kích hoạt");
    }
    "Vĩnh viễn".to_string()
}

fn build_discord_avatar_url(u: &DiscordUserResp) -> String {
    if let Some(ref hash) = u.avatar
        && !hash.is_empty()
    {
        let ext = if hash.starts_with("a_") { "gif" } else { "png" };
        return format!(
            "https://cdn.discordapp.com/avatars/{}/{hash}.{ext}?size=128",
            u.id
        );
    }
    let idx: u64 = if let Some(ref disc) = u.discriminator
        && disc != "0"
        && let Ok(n) = disc.parse::<u64>()
    {
        n % 5
    } else {
        u.id.parse::<u64>().map(|id| (id >> 22) % 6).unwrap_or(0)
    };
    format!("https://cdn.discordapp.com/embed/avatars/{idx}.png")
}

impl AuthStore {
    fn load_or_default() -> Self {
        let path = auth_store_path();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(mut store) = serde_json::from_str::<AuthStore>(&raw)
        {
            let now = Local::now().timestamp();
            store.sessions.retain(|s| s.expires_at_unix > now);
            let mut changed = false;
            for u in &mut store.users {
                let is_adm = is_web_user_admin(u);
                let expected = if is_adm {
                    "admin"
                } else {
                    "user"
                };
                if u.role != expected {
                    u.role = expected.to_string();
                    changed = true;
                }
                if is_adm && u.disabled {
                    u.disabled = false;
                    changed = true;
                }
            }
            if changed {
                let _ = store.save();
            }
            return store;
        }
        let store = Self::default();
        let _ = store.save();
        store
    }

    fn save(&self) -> Result<(), String> {
        let path = auth_store_path();
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())
    }
}

pub struct AppHub {
    store: Mutex<AuthStore>,
    oauth_states: Mutex<HashMap<String, (Instant, String)>>,
    managers: Mutex<HashMap<String, Arc<BotManager>>>,
    http: reqwest::Client,
    active_port: Mutex<u16>,
    oauth_broken: AtomicBool,
    sync_meta: Mutex<SyncRuntimeMeta>,
    sync_lock: tokio::sync::Mutex<()>,
}

impl AppHub {
    pub fn new() -> Arc<Self> {
        let store = AuthStore::load_or_default();
        let initial_port = std::env::var("PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or_else(|| {
                if store.server.localhost_port >= 1024 {
                    store.server.localhost_port
                } else {
                    3000
                }
            });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent("LuckyVN-Manager/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            store: Mutex::new(store),
            oauth_states: Mutex::new(HashMap::new()),
            managers: Mutex::new(HashMap::new()),
            http,
            active_port: Mutex::new(initial_port),
            oauth_broken: AtomicBool::new(false),
            sync_meta: Mutex::new(SyncRuntimeMeta::default()),
            sync_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn effective_sync_config(&self) -> (CentralSyncConfig, String) {
        let env_mode = std::env::var("CENTRAL_SYNC_MODE")
            .ok()
            .map(|s| normalize_sync_mode(&s))
            .filter(|s| s != "off");
        if let Some(mode) = env_mode {
            let endpoint_url = std::env::var("CENTRAL_SYNC_URL")
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .to_string();
            let gist_id = std::env::var("CENTRAL_SYNC_GIST_ID")
                .or_else(|_| std::env::var("CENTRAL_GIST_ID"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let token = std::env::var("CENTRAL_SYNC_TOKEN")
                .or_else(|_| std::env::var("CENTRAL_GITHUB_TOKEN"))
                .or_else(|_| std::env::var("CENTRAL_SYNC_SECRET"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let instance_name = std::env::var("CENTRAL_INSTANCE_NAME")
                .unwrap_or_default()
                .trim()
                .to_string();
            return (
                CentralSyncConfig {
                    mode,
                    endpoint_url,
                    gist_id,
                    token,
                    instance_name,
                },
                "env".to_string(),
            );
        }

        let saved = self.store.lock().sync.clone();
        let saved_mode = normalize_sync_mode(&saved.mode);
        if saved_mode != "off" {
            let mut cfg = saved;
            cfg.mode = saved_mode;
            return (cfg, "store".to_string());
        }

        if let Ok(raw) = std::fs::read_to_string(sync_config_path())
            && let Ok(mut file_cfg) = serde_json::from_str::<CentralSyncConfig>(&raw)
        {
            file_cfg.mode = normalize_sync_mode(&file_cfg.mode);
            if file_cfg.mode != "off" {
                return (file_cfg, "file".to_string());
            }
        }

        (CentralSyncConfig::default(), "off".to_string())
    }

    pub fn sync_status(&self) -> SyncStatusDto {
        let (cfg, source) = self.effective_sync_config();
        let meta = self.sync_meta.lock().clone();
        let (webs_count, ips_count) = {
            let store = self.store.lock();
            let mut webs = std::collections::HashSet::<String>::new();
            let mut ips = std::collections::HashSet::<String>::new();
            for u in &store.users {
                if !u.last_web_url.is_empty() {
                    webs.insert(u.last_web_url.to_ascii_lowercase());
                }
                for w in &u.known_webs {
                    if !w.is_empty() {
                        webs.insert(w.to_ascii_lowercase());
                    }
                }
                if !u.last_ip.is_empty() {
                    ips.insert(u.last_ip.to_ascii_lowercase());
                }
                for ip in &u.known_ips {
                    if !ip.is_empty() {
                        ips.insert(ip.to_ascii_lowercase());
                    }
                }
            }
            for k in &store.keys {
                for w in [k.activated_web_url.as_deref(), k.last_seen_web_url.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    if !w.is_empty() {
                        webs.insert(w.to_ascii_lowercase());
                    }
                }
                for ip in [k.activated_ip.as_deref(), k.last_seen_ip.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    if !ip.is_empty() {
                        ips.insert(ip.to_ascii_lowercase());
                    }
                }
            }
            (webs.len(), ips.len())
        };
        SyncStatusDto {
            enabled: cfg.is_remote_enabled() || cfg.is_hub_server(),
            mode: cfg.mode,
            endpoint_url: cfg.endpoint_url,
            gist_id: cfg.gist_id,
            has_token: !cfg.token.trim().is_empty(),
            instance_name: cfg.instance_name,
            last_sync_at: meta.last_sync_at,
            last_sync_ok: meta.last_sync_ok,
            last_sync_error: meta.last_sync_error,
            total_webs_seen: webs_count,
            total_ips_seen: ips_count,
            config_source: source,
        }
    }

    pub fn export_sync_config_json(&self) -> Result<String, String> {
        let (cfg, _) = self.effective_sync_config();
        let out_cfg = if cfg.mode == "hub_server" {
            let srv = self.server_mode_status();
            CentralSyncConfig {
                mode: "hub_client".to_string(),
                endpoint_url: srv.active_base_url,
                gist_id: String::new(),
                token: cfg.token,
                instance_name: String::new(),
            }
        } else {
            CentralSyncConfig {
                mode: cfg.mode,
                endpoint_url: cfg.endpoint_url,
                gist_id: cfg.gist_id,
                token: cfg.token,
                instance_name: String::new(),
            }
        };
        serde_json::to_string_pretty(&out_cfg).map_err(|e| e.to_string())
    }

    pub fn verify_hub_sync_secret(&self, supplied: Option<&str>) -> bool {
        let (cfg, _) = self.effective_sync_config();
        if !cfg.is_hub_server() {
            return false;
        }
        let Some(got) = supplied.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        constant_time_eq(cfg.token.trim(), got)
    }

    fn refresh_local_mc_counts_into_store(&self) {
        let loaded = self.managers.lock().clone();
        let mut store = self.store.lock();
        let mut changed = false;
        for u in &mut store.users {
            if let Some(mgr) = loaded.get(&u.discord_id) {
                let (acc, run) = mgr.quick_counts();
                if u.last_mc_accounts != acc || u.last_mc_running != run {
                    u.last_mc_accounts = acc;
                    u.last_mc_running = run;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = store.save();
        }
    }

    pub fn export_global_registry(&self) -> GlobalRegistryPayload {
        self.refresh_local_mc_counts_into_store();
        let store = self.store.lock();
        GlobalRegistryPayload {
            schema_version: 1,
            updated_at_unix: Local::now().timestamp(),
            users: store.users.clone(),
            keys: store.keys.clone(),
            deleted_keys: store.deleted_keys.clone(),
            deleted_users: store.deleted_users.clone(),
        }
    }

    pub fn merge_global_registry(&self, remote: GlobalRegistryPayload) -> GlobalRegistryPayload {
        let now_unix = Local::now().timestamp();
        let prune_before = now_unix - 90 * 86_400;
        let mut users_to_stop: Vec<String> = Vec::new();

        let merged_payload = {
            let mut store = self.store.lock();

            // 1. Merge tombstones
            for (k, ts) in remote.deleted_keys {
                let norm = normalize_key(&k);
                if norm.is_empty() {
                    continue;
                }
                let entry = store.deleted_keys.entry(norm).or_insert(ts);
                if ts > *entry {
                    *entry = ts;
                }
            }
            for (uid, ts) in remote.deleted_users {
                let safe = sanitize_discord_id(&uid);
                if safe.is_empty() || is_admin_id_in_store(&store, &safe) {
                    continue;
                }
                let entry = store.deleted_users.entry(safe).or_insert(ts);
                if ts > *entry {
                    *entry = ts;
                }
            }
            store.deleted_keys.retain(|_, ts| *ts >= prune_before);
            store.deleted_users.retain(|_, ts| *ts >= prune_before);

            // 2. Merge users by discord_id
            let mut user_map: HashMap<String, WebUser> = HashMap::new();
            let mut user_order: Vec<String> = Vec::new();
            let local_users = std::mem::take(&mut store.users);
            for mut u in local_users.into_iter().chain(remote.users.into_iter()) {
                let id = sanitize_discord_id(&u.discord_id);
                if id.is_empty() {
                    continue;
                }
                u.discord_id = id.clone();
                let u_is_admin = is_web_user_admin(&u);
                u.role = if u_is_admin {
                    "admin".to_string()
                } else {
                    "user".to_string()
                };
                if u_is_admin {
                    u.disabled = false;
                }
                if !u_is_admin
                    && let Some(&del_ts) = store.deleted_users.get(&id)
                    && del_ts >= u.updated_at_unix
                {
                    users_to_stop.push(id);
                    continue;
                }
                if let Some(existing) = user_map.get_mut(&id) {
                    // Preserve all known webs & IPs from both sides
                    let mut webs = existing.known_webs.clone();
                    let mut ips = existing.known_ips.clone();
                    if !existing.last_web_url.is_empty() {
                        push_unique_capped(&mut webs, &existing.last_web_url, 25);
                    }
                    if !existing.last_ip.is_empty() {
                        push_unique_capped(&mut ips, &existing.last_ip, 25);
                    }
                    for w in &u.known_webs {
                        push_unique_capped(&mut webs, w, 25);
                    }
                    for ip in &u.known_ips {
                        push_unique_capped(&mut ips, ip, 25);
                    }
                    if !u.last_web_url.is_empty() {
                        push_unique_capped(&mut webs, &u.last_web_url, 25);
                    }
                    if !u.last_ip.is_empty() {
                        push_unique_capped(&mut ips, &u.last_ip, 25);
                    }

                    let take_incoming = u.updated_at_unix > existing.updated_at_unix
                        || (u.updated_at_unix == existing.updated_at_unix
                            && (u.disabled && !existing.disabled));
                    if take_incoming {
                        let fallback_web = existing.last_web_url.clone();
                        let fallback_ip = existing.last_ip.clone();
                        let fallback_created = existing.created_at.clone();
                        *existing = u;
                        if existing.last_web_url.is_empty() {
                            existing.last_web_url = fallback_web;
                        }
                        if existing.last_ip.is_empty() {
                            existing.last_ip = fallback_ip;
                        }
                        if existing.created_at.is_empty() {
                            existing.created_at = fallback_created;
                        }
                    } else {
                        if existing.last_web_url.is_empty() && !u.last_web_url.is_empty() {
                            existing.last_web_url = u.last_web_url;
                        }
                        if existing.last_ip.is_empty() && !u.last_ip.is_empty() {
                            existing.last_ip = u.last_ip;
                        }
                        if existing.last_mc_accounts == 0 && u.last_mc_accounts > 0 {
                            existing.last_mc_accounts = u.last_mc_accounts;
                        }
                        if existing.last_mc_running == 0 && u.last_mc_running > 0 {
                            existing.last_mc_running = u.last_mc_running;
                        }
                    }
                    existing.known_webs = webs;
                    existing.known_ips = ips;
                    let ex_is_admin = is_web_user_admin(existing);
                    existing.role = if ex_is_admin {
                        "admin".to_string()
                    } else {
                        "user".to_string()
                    };
                    if ex_is_admin {
                        existing.disabled = false;
                    }
                } else {
                    if !u.last_web_url.is_empty() {
                        let w = u.last_web_url.clone();
                        push_unique_capped(&mut u.known_webs, &w, 25);
                    }
                    if !u.last_ip.is_empty() {
                        let ip = u.last_ip.clone();
                        push_unique_capped(&mut u.known_ips, &ip, 25);
                    }
                    user_order.push(id.clone());
                    user_map.insert(id, u);
                }
            }
            for id in user_order {
                if let Some(u) = user_map.remove(&id) {
                    if u.disabled && !is_web_user_admin(&u) {
                        users_to_stop.push(u.discord_id.clone());
                    }
                    store.users.push(u);
                }
            }

            // 3. Merge keys by normalized key code
            let mut key_map: HashMap<String, LicenseKey> = HashMap::new();
            let mut key_order: Vec<String> = Vec::new();
            let local_keys = std::mem::take(&mut store.keys);
            for mut k in local_keys.into_iter().chain(remote.keys.into_iter()) {
                let norm = normalize_key(&k.key);
                if norm.is_empty() {
                    continue;
                }
                k.key = norm.clone();
                k.tier = normalize_key_tier(&k.tier);
                if let Some(&del_ts) = store.deleted_keys.get(&norm)
                    && del_ts >= k.updated_at_unix
                {
                    if let Some(uid) = k.bound_discord_id {
                        users_to_stop.push(uid);
                    }
                    continue;
                }
                if let Some(existing) = key_map.get_mut(&norm) {
                    let take_incoming = if k.updated_at_unix != existing.updated_at_unix {
                        k.updated_at_unix > existing.updated_at_unix
                    } else {
                        // Legacy tie-breaker: prefer revoked or activated state
                        (k.revoked && !existing.revoked)
                            || (k.bound_discord_id.is_some() && existing.bound_discord_id.is_none())
                    };
                    if take_incoming {
                        if let Some(old_uid) = existing.bound_discord_id.clone()
                            && (k.revoked || k.bound_discord_id.as_deref() != Some(old_uid.as_str()))
                        {
                            users_to_stop.push(old_uid);
                        }
                        *existing = k;
                    }
                } else {
                    key_order.push(norm.clone());
                    key_map.insert(norm, k);
                }
            }
            for code in key_order {
                if let Some(k) = key_map.remove(&code) {
                    if k.revoked
                        && let Some(ref uid) = k.bound_discord_id
                    {
                        users_to_stop.push(uid.clone());
                    }
                    store.keys.push(k);
                }
            }

            // Revoke local sessions of disabled/deleted users
            let active_user_ids: std::collections::HashSet<String> = store
                .users
                .iter()
                .filter(|u| !u.disabled || is_web_user_admin(u))
                .map(|u| u.discord_id.clone())
                .collect();
            store
                .sessions
                .retain(|s| active_user_ids.contains(&s.discord_id));

            let _ = store.save();

            GlobalRegistryPayload {
                schema_version: 1,
                updated_at_unix: now_unix,
                users: store.users.clone(),
                keys: store.keys.clone(),
                deleted_keys: store.deleted_keys.clone(),
                deleted_users: store.deleted_users.clone(),
            }
        };

        // Stop running bots for any disabled/deleted/revoked non-admin users who no longer have an active key
        users_to_stop.sort();
        users_to_stop.dedup();
        for uid in users_to_stop {
            if is_admin_id_in_store(&self.store.lock(), &uid) {
                continue;
            }
            let still_allowed = {
                let store = self.store.lock();
                let user_ok = store
                    .users
                    .iter()
                    .any(|u| u.discord_id == uid && !u.disabled);
                let has_key = store.keys.iter().any(|k| {
                    k.bound_discord_id.as_deref() == Some(uid.as_str())
                        && !k.revoked
                        && k.expires_at_unix.is_none_or(|e| e > now_unix)
                });
                user_ok && has_key
            };
            if !still_allowed {
                let mgr_opt = self.managers.lock().get(&uid).cloned();
                if let Some(mgr) = mgr_opt {
                    mgr.stop_many(vec![]);
                }
            }
        }

        merged_payload
    }

    async fn pull_remote_registry(
        &self,
        cfg: &CentralSyncConfig,
    ) -> Result<GlobalRegistryPayload, String> {
        match cfg.mode.as_str() {
            "github_gist" => {
                let gist_id = cfg.gist_id.trim();
                let token = cfg.token.trim();
                if gist_id.is_empty() || token.is_empty() {
                    return Err("Thiếu GitHub Gist ID hoặc Personal Access Token.".to_string());
                }
                let url = format!("https://api.github.com/gists/{gist_id}");
                let resp = self
                    .http
                    .get(&url)
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .send()
                    .await
                    .map_err(|e| format!("Không kết nối được GitHub Gist: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("GitHub Gist trả lỗi {st}: {}", body.chars().take(180).collect::<String>()));
                }
                let val: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("Lỗi đọc JSON GitHub Gist: {e}"))?;
                let content = val
                    .get("files")
                    .and_then(|f| f.as_object())
                    .and_then(|files| {
                        files
                            .get(GLOBAL_GIST_FILENAME)
                            .or_else(|| files.values().next())
                    })
                    .and_then(|file| file.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                if content.trim().is_empty() || content.trim() == "{}" {
                    return Ok(GlobalRegistryPayload::default());
                }
                serde_json::from_str::<GlobalRegistryPayload>(content)
                    .map_err(|e| format!("Dữ liệu JSON trong Gist không hợp lệ: {e}"))
            }
            "firebase" => {
                let url = normalize_firebase_json_url(&cfg.endpoint_url, &cfg.token)?;
                let resp = self
                    .http
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("Không kết nối được Firebase Realtime DB: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("Firebase trả lỗi {st}: {}", body.chars().take(180).collect::<String>()));
                }
                let text = resp.text().await.unwrap_or_default();
                let trimmed = text.trim();
                if trimmed.is_empty() || trimmed == "null" || trimmed == "{}" {
                    return Ok(GlobalRegistryPayload::default());
                }
                serde_json::from_str::<GlobalRegistryPayload>(trimmed)
                    .map_err(|e| format!("Dữ liệu Firebase không hợp lệ: {e}"))
            }
            "hub_client" => {
                let base = cfg.endpoint_url.trim().trim_end_matches('/');
                let token = cfg.token.trim();
                if base.is_empty() || token.is_empty() {
                    return Err("Thiếu URL Hub Server hoặc Mã bí mật đồng bộ.".to_string());
                }
                let url = format!("{base}/api/sync/snapshot");
                let resp = self
                    .http
                    .get(&url)
                    .header("X-Sync-Secret", token)
                    .send()
                    .await
                    .map_err(|e| format!("Không kết nối được Hub Server: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    return Err(format!("Hub Server trả lỗi {st}: {}", body.chars().take(180).collect::<String>()));
                }
                let val: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("Lỗi đọc phản hồi Hub Server: {e}"))?;
                let data = val.get("data").cloned().unwrap_or(serde_json::Value::Null);
                if data.is_null() {
                    return Ok(GlobalRegistryPayload::default());
                }
                serde_json::from_value::<GlobalRegistryPayload>(data)
                    .map_err(|e| format!("Dữ liệu Hub Server không hợp lệ: {e}"))
            }
            _ => Ok(GlobalRegistryPayload::default()),
        }
    }

    async fn push_remote_registry(
        &self,
        cfg: &CentralSyncConfig,
        payload: &GlobalRegistryPayload,
    ) -> Result<Option<GlobalRegistryPayload>, String> {
        match cfg.mode.as_str() {
            "github_gist" => {
                let gist_id = cfg.gist_id.trim();
                let token = cfg.token.trim();
                if gist_id.is_empty() || token.is_empty() {
                    return Err("Thiếu GitHub Gist ID hoặc Personal Access Token.".to_string());
                }
                let content = serde_json::to_string_pretty(payload).map_err(|e| e.to_string())?;
                let url = format!("https://api.github.com/gists/{gist_id}");
                let body = serde_json::json!({
                    "files": {
                        GLOBAL_GIST_FILENAME: {
                            "content": content
                        }
                    }
                });
                let resp = self
                    .http
                    .patch(&url)
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| format!("Không thể ghi lên GitHub Gist: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    return Err(format!("GitHub Gist từ chối cập nhật {st}: {}", text.chars().take(180).collect::<String>()));
                }
                Ok(None)
            }
            "firebase" => {
                let url = normalize_firebase_json_url(&cfg.endpoint_url, &cfg.token)?;
                let resp = self
                    .http
                    .put(&url)
                    .json(payload)
                    .send()
                    .await
                    .map_err(|e| format!("Không thể ghi lên Firebase Realtime DB: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    return Err(format!("Firebase từ chối cập nhật {st}: {}", text.chars().take(180).collect::<String>()));
                }
                Ok(None)
            }
            "hub_client" => {
                let base = cfg.endpoint_url.trim().trim_end_matches('/');
                let token = cfg.token.trim();
                if base.is_empty() || token.is_empty() {
                    return Err("Thiếu URL Hub Server hoặc Mã bí mật đồng bộ.".to_string());
                }
                let url = format!("{base}/api/sync/merge");
                let resp = self
                    .http
                    .post(&url)
                    .header("X-Sync-Secret", token)
                    .json(payload)
                    .send()
                    .await
                    .map_err(|e| format!("Không thể đồng bộ lên Hub Server: {e}"))?;
                if !resp.status().is_success() {
                    let st = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    return Err(format!("Hub Server từ chối đồng bộ {st}: {}", text.chars().take(180).collect::<String>()));
                }
                let val: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("Lỗi đọc phản hồi Hub Server: {e}"))?;
                if let Some(data) = val.get("data").cloned()
                    && let Ok(parsed) = serde_json::from_value::<GlobalRegistryPayload>(data)
                {
                    return Ok(Some(parsed));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn create_private_github_gist(&self, token: &str) -> Result<String, String> {
        let tok = token.trim();
        if tok.is_empty() {
            return Err("Vui lòng nhập GitHub Personal Access Token có quyền gist.".to_string());
        }
        let initial = self.export_global_registry();
        let content = serde_json::to_string_pretty(&initial).map_err(|e| e.to_string())?;
        let body = serde_json::json!({
            "description": "LuckyVN Manager Global License Keys & Discord Users",
            "public": false,
            "files": {
                GLOBAL_GIST_FILENAME: {
                    "content": content
                }
            }
        });
        let resp = self
            .http
            .post("https://api.github.com/gists")
            .bearer_auth(tok)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Không thể tạo GitHub Gist mới: {e}"))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("GitHub từ chối tạo Gist ({st}): {}", text.chars().take(200).collect::<String>()));
        }
        let val: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Lỗi đọc phản hồi tạo Gist: {e}"))?;
        val.get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "GitHub không trả về Gist ID.".to_string())
    }

    pub async fn sync_now(&self, push_local: bool) -> Result<SyncStatusDto, String> {
        let (cfg, _) = self.effective_sync_config();
        if !cfg.is_remote_enabled() {
            return Ok(self.sync_status());
        }
        let _guard = self.sync_lock.lock().await;
        self.refresh_local_mc_counts_into_store();

        let res: Result<(), String> = async {
            if cfg.mode == "hub_client" && push_local {
                let local = self.export_global_registry();
                if let Some(merged_from_hub) = self.push_remote_registry(&cfg, &local).await? {
                    let _ = self.merge_global_registry(merged_from_hub);
                }
                return Ok(());
            }
            let remote = self.pull_remote_registry(&cfg).await?;
            let merged = self.merge_global_registry(remote);
            if push_local {
                if let Some(hub_back) = self.push_remote_registry(&cfg, &merged).await? {
                    let _ = self.merge_global_registry(hub_back);
                }
            }
            Ok(())
        }
        .await;

        let now_str = Local::now().format("%d/%m/%Y %H:%M:%S").to_string();
        match res {
            Ok(()) => {
                let mut meta = self.sync_meta.lock();
                meta.last_sync_at = Some(now_str);
                meta.last_sync_instant = Some(Instant::now());
                meta.last_sync_ok = true;
                meta.last_sync_error.clear();
                Ok(self.sync_status())
            }
            Err(err) => {
                let mut meta = self.sync_meta.lock();
                meta.last_sync_at = Some(now_str);
                meta.last_sync_instant = Some(Instant::now());
                meta.last_sync_ok = false;
                meta.last_sync_error = err.clone();
                Err(err)
            }
        }
    }

    pub async fn sync_if_stale(&self, max_age_secs: u64, push_local: bool) {
        let (cfg, _) = self.effective_sync_config();
        if !cfg.is_remote_enabled() {
            return;
        }
        let stale = {
            let meta = self.sync_meta.lock();
            meta.last_sync_instant
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(max_age_secs))
        };
        if stale {
            let _ = self.sync_now(push_local).await;
        }
    }

    pub async fn update_sync_config(
        &self,
        caller: &WebUser,
        req: SyncConfigUpdateReq,
    ) -> Result<SyncStatusDto, String> {
        if !is_web_user_admin(caller) {
            return Err("Chỉ tài khoản quản trị viên mới có quyền cấu hình đồng bộ đa Web.".to_string());
        }
        let mode = normalize_sync_mode(&req.mode);
        let mut endpoint_url = req.endpoint_url.trim().trim_end_matches('/').to_string();
        if !endpoint_url.is_empty()
            && !endpoint_url.starts_with("http://")
            && !endpoint_url.starts_with("https://")
        {
            endpoint_url = format!("https://{endpoint_url}");
        }
        let mut gist_id = req.gist_id.trim().to_string();
        let existing_token = self.store.lock().sync.token.clone();
        let token = if req.token.trim().is_empty() {
            existing_token
        } else {
            req.token.trim().to_string()
        };
        let instance_name = req.instance_name.trim().chars().take(60).collect::<String>();

        match mode.as_str() {
            "github_gist" => {
                if token.is_empty() {
                    return Err("Vui lòng nhập GitHub Personal Access Token có quyền gist.".to_string());
                }
                if gist_id.is_empty() && req.auto_create_gist {
                    gist_id = self.create_private_github_gist(&token).await?;
                }
                if gist_id.is_empty() {
                    return Err("Vui lòng nhập Gist ID hoặc chọn tự tạo Gist riêng mới.".to_string());
                }
            }
            "firebase" => {
                if endpoint_url.is_empty() {
                    return Err("Vui lòng nhập URL Firebase Realtime Database.".to_string());
                }
            }
            "hub_server" => {
                if token.len() < 8 {
                    return Err("Mã bí mật Hub Server phải có ít nhất 8 ký tự.".to_string());
                }
            }
            "hub_client" => {
                if endpoint_url.is_empty() || token.is_empty() {
                    return Err("Vui lòng nhập đầy đủ URL Hub Server và Mã bí mật.".to_string());
                }
            }
            _ => {}
        }

        let new_cfg = CentralSyncConfig {
            mode: mode.clone(),
            endpoint_url,
            gist_id,
            token,
            instance_name,
        };
        {
            let mut store = self.store.lock();
            store.sync = new_cfg.clone();
            store.save()?;
        }

        if new_cfg.is_remote_enabled() {
            self.sync_now(true).await
        } else {
            let mut meta = self.sync_meta.lock();
            meta.last_sync_ok = true;
            meta.last_sync_error.clear();
            Ok(self.sync_status())
        }
    }

    pub fn spawn_background_sync(hub: Arc<Self>) {
        tokio::spawn(async move {
            // Initial startup sync
            let _ = hub.sync_now(true).await;
            let mut ticker = tokio::time::interval(Duration::from_secs(20));
            loop {
                ticker.tick().await;
                let (cfg, _) = hub.effective_sync_config();
                if cfg.is_remote_enabled() {
                    let _ = hub.sync_now(true).await;
                }
            }
        });
    }

    pub fn set_active_port(&self, port: u16) {
        *self.active_port.lock() = port;
    }

    pub fn listen_port(&self) -> u16 {
        for key in ["PORT", "SERVER_PORT", "APP_PORT"] {
            if let Ok(p) = std::env::var(key)
                && let Ok(parsed) = p.trim().parse::<u16>()
            {
                return parsed;
            }
        }
        let saved = self.store.lock().server.localhost_port;
        if saved >= 1024 { saved } else { 3000 }
    }

    pub fn server_mode_status(&self) -> ServerModeStatusDto {
        let saved = self.store.lock().server.clone();
        let env_mode = std::env::var("SERVER_MODE")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s == "localhost" || s == "custom");
        let mode = if saved.user_selected && (saved.mode == "localhost" || saved.mode == "custom") {
            saved.mode.clone()
        } else if let Some(m) = env_mode {
            m
        } else if saved.mode == "custom" {
            "custom".to_string()
        } else {
            "localhost".to_string()
        };

        let public_url = saved.public_url.trim().trim_end_matches('/').to_string();

        let active_port = *self.active_port.lock();
        let localhost_port = if saved.localhost_port >= 1024 {
            saved.localhost_port
        } else {
            3000
        };
        let detected_ip = detect_machine_lan_ip();
        let local_ip_url = format!("http://{detected_ip}:{active_port}");
        let localhost_url = format!("http://localhost:{active_port}");
        let local_ip_callback_url = format!("{local_ip_url}/auth/discord/callback");
        let localhost_callback_url = format!("{localhost_url}/auth/discord/callback");

        let active_base_url = if mode == "custom" && !public_url.is_empty() {
            public_url.clone()
        } else {
            local_ip_url.clone()
        };
        let active_callback_url = format!("{}/auth/discord/callback", active_base_url.trim_end_matches('/'));

        ServerModeStatusDto {
            mode,
            detected_ip,
            active_port,
            localhost_port,
            local_ip_url,
            localhost_url,
            public_url,
            active_base_url,
            active_callback_url,
            local_ip_callback_url,
            localhost_callback_url,
        }
    }

    pub fn update_server_mode(
        &self,
        caller: Option<&WebUser>,
        mut incoming: ServerModeConfig,
    ) -> Result<ServerModeStatusDto, String> {
        let already_configured = self.is_oauth_configured();
        let is_admin = caller.is_some_and(is_web_user_admin);
        if caller.is_some() && !is_admin {
            return Err("Chỉ tài khoản quản trị viên mới được đổi chế độ Server.".to_string());
        }
        if already_configured && !is_admin {
            return Err("Chỉ tài khoản quản trị viên mới được đổi chế độ Server.".to_string());
        }

        let mode = incoming.mode.trim().to_ascii_lowercase();
        incoming.mode = if mode == "custom" {
            "custom".to_string()
        } else {
            "localhost".to_string()
        };
        incoming.user_selected = true;
        incoming.public_url = incoming.public_url.trim().trim_end_matches('/').to_string();
        if !incoming.public_url.is_empty()
            && !incoming.public_url.starts_with("http://")
            && !incoming.public_url.starts_with("https://")
        {
            incoming.public_url = format!("https://{}", incoming.public_url);
        }
        if incoming.localhost_port < 1024 {
            incoming.localhost_port = 3000;
        }

        {
            let mut store = self.store.lock();
            store.server = incoming;
            store.save()?;
        }
        Ok(self.server_mode_status())
    }

    pub fn effective_oauth(&self, fallback_origin: Option<&str>) -> DiscordOAuthConfig {
        let saved = self.store.lock().oauth.clone();
        let srv = self.server_mode_status();
        let client_id = std::env::var("DISCORD_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(saved.client_id);
        let client_secret = std::env::var("DISCORD_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(saved.client_secret);
        let env_redirect = std::env::var("DISCORD_REDIRECT_URI")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let redirect_uri = if let Some(r) = env_redirect {
            r
        } else if srv.mode == "custom" && !srv.public_url.is_empty() {
            format!("{}/auth/discord/callback", srv.public_url.trim_end_matches('/'))
        } else if let Some(origin) = fallback_origin.filter(|o| !o.trim().is_empty()) {
            format!("{}/auth/discord/callback", origin.trim_end_matches('/'))
        } else if !saved.redirect_uri.trim().is_empty() {
            saved.redirect_uri
        } else {
            srv.local_ip_callback_url
        };
        DiscordOAuthConfig {
            client_id: client_id.trim().to_string(),
            client_secret: client_secret.trim().to_string(),
            redirect_uri: redirect_uri.trim().to_string(),
        }
    }

    pub fn is_oauth_configured(&self) -> bool {
        let cfg = self.effective_oauth(None);
        !cfg.client_id.is_empty() && !cfg.client_secret.is_empty()
    }

    pub fn auth_status(
        &self,
        cookie_header: Option<&str>,
        fallback_origin: Option<&str>,
        is_local_client: bool,
    ) -> AuthStatusDto {
        let cfg = self.effective_oauth(fallback_origin);
        let configured = !cfg.client_id.is_empty() && !cfg.client_secret.is_empty();
        let user = self.authenticate_cookie(cookie_header);
        let is_admin = user.as_ref().is_some_and(is_web_user_admin);
        let (user_count, only_owner_or_empty) = {
            let store = self.store.lock();
            (
                store.users.len(),
                store.users.is_empty() || store.users.iter().all(is_web_user_admin),
            )
        };
        let can_reconfigure_oauth = if user.is_some() && !is_admin {
            false
        } else {
            !configured
                || is_admin
                || only_owner_or_empty
                || is_local_client
                || self.oauth_broken.load(Ordering::SeqCst)
        };
        let lic = if let Some(ref u) = user {
            self.evaluate_user_license(u, cookie_header)
        } else {
            LicenseEvaluation {
                active: false,
                status: "none".to_string(),
                reason: String::new(),
                key_masked: None,
                expires_text: None,
                tier: "none".to_string(),
                max_accounts: Some(MINI_MAX_ACCOUNTS),
                allow_guild: false,
                allow_reforge: false,
                allow_enchant: false,
                allow_nuker: false,
                allow_auto_skill: false,
                allow_boss_farm: false,
                allow_daily: false,
                allow_chat_event: false,
            }
        };
        AuthStatusDto {
            oauth_configured: configured,
            authenticated: user.is_some(),
            is_admin,
            client_id: if can_reconfigure_oauth {
                cfg.client_id
            } else {
                String::new()
            },
            has_client_secret: !cfg.client_secret.is_empty(),
            redirect_uri: if can_reconfigure_oauth {
                cfg.redirect_uri
            } else {
                String::new()
            },
            user,
            user_count,
            license_active: lic.active,
            license_status: lic.status,
            license_reason: lic.reason,
            license_key_masked: lic.key_masked,
            license_expires_text: lic.expires_text,
            license_tier: lic.tier,
            license_max_accounts: lic.max_accounts,
            allow_guild: lic.allow_guild,
            allow_reforge: lic.allow_reforge,
            allow_enchant: lic.allow_enchant,
            allow_nuker: lic.allow_nuker,
            allow_auto_skill: lic.allow_auto_skill,
            allow_boss_farm: lic.allow_boss_farm,
            allow_daily: lic.allow_daily,
            allow_chat_event: lic.allow_chat_event,
            can_reconfigure_oauth,
            server: self.server_mode_status(),
        }
    }

    pub fn update_oauth_config(
        &self,
        caller: Option<&WebUser>,
        mut incoming: DiscordOAuthConfig,
        _is_local_client: bool,
    ) -> Result<(), String> {
        let is_admin = caller.is_some_and(is_web_user_admin);
        if caller.is_some() && !is_admin {
            return Err("Chỉ tài khoản quản trị viên mới được thay đổi cấu hình Discord OAuth2.".to_string());
        }

        incoming.client_id = incoming.client_id.trim().to_string();
        incoming.client_secret = incoming.client_secret.trim().to_string();
        incoming.redirect_uri = incoming.redirect_uri.trim().to_string();

        if incoming.client_id.is_empty() {
            return Err("Discord Client ID không được để trống.".to_string());
        }

        {
            let mut store = self.store.lock();
            if incoming.client_secret.is_empty() {
                if store.oauth.client_secret.is_empty() {
                    return Err("Discord Client Secret không được để trống.".to_string());
                }
                incoming.client_secret = store.oauth.client_secret.clone();
            }
            store.oauth = incoming;
            store.save()?;
        }
        self.oauth_broken.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn build_discord_authorize_url(&self, fallback_origin: &str) -> Result<String, String> {
        let cfg = self.effective_oauth(Some(fallback_origin));
        if cfg.client_id.is_empty() || cfg.client_secret.is_empty() {
            return Err("Chưa cấu hình Discord Client ID và Client Secret.".to_string());
        }

        let state = random_hex_32();
        {
            let mut states = self.oauth_states.lock();
            let now = Instant::now();
            states.retain(|_, (ts, _)| now.duration_since(*ts) < Duration::from_secs(600));
            states.insert(state.clone(), (now, cfg.redirect_uri.clone()));
        }

        let mut url = Url::parse("https://discord.com/oauth2/authorize")
            .map_err(|e| e.to_string())?;
        url.query_pairs_mut()
            .append_pair("client_id", &cfg.client_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &cfg.redirect_uri)
            .append_pair("scope", "identify")
            .append_pair("state", &state)
            .append_pair("prompt", "consent");
        Ok(url.to_string())
    }

    pub async fn complete_discord_oauth(
        &self,
        code: &str,
        state: &str,
        fallback_origin: &str,
        client_ip: &str,
    ) -> Result<(WebUser, String), String> {
        if code.trim().is_empty() || state.trim().is_empty() {
            return Err("Thiếu mã xác thực từ Discord.".to_string());
        }

        let used_redirect_uri = {
            let mut states = self.oauth_states.lock();
            let entry = states
                .remove(state)
                .ok_or_else(|| "Phiên xác thực Discord không hợp lệ hoặc đã hết hạn. Vui lòng thử đăng nhập lại.".to_string())?;
            if entry.0.elapsed() > Duration::from_secs(600) {
                return Err("Phiên xác thực Discord đã hết hạn. Vui lòng thử đăng nhập lại.".to_string());
            }
            entry.1
        };

        let cfg = self.effective_oauth(Some(fallback_origin));
        if cfg.client_id.is_empty() || cfg.client_secret.is_empty() {
            return Err("Chưa cấu hình Discord Client ID và Client Secret.".to_string());
        }

        let token_res = self
            .http
            .post("https://discord.com/api/oauth2/token")
            .form(&[
                ("client_id", cfg.client_id.as_str()),
                ("client_secret", cfg.client_secret.as_str()),
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", used_redirect_uri.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("Không thể kết nối tới Discord OAuth2: {e}"))?;

        if !token_res.status().is_success() {
            let status = token_res.status();
            let body = token_res.text().await.unwrap_or_default();
            if status.as_u16() == 401
                || body.contains("invalid_client")
                || body.contains("redirect_uri")
            {
                self.oauth_broken.store(true, Ordering::SeqCst);
            }
            return Err(format!(
                "Discord từ chối cấp token xác thực ({status}). Kiểm tra lại Client Secret và Redirect URI: {body}"
            ));
        }

        self.oauth_broken.store(false, Ordering::SeqCst);

        let token_data: DiscordTokenResp = token_res
            .json()
            .await
            .map_err(|e| format!("Lỗi đọc phản hồi token Discord: {e}"))?;

        let user_res = self
            .http
            .get("https://discord.com/api/users/@me")
            .bearer_auth(&token_data.access_token)
            .send()
            .await
            .map_err(|e| format!("Không thể lấy thông tin tài khoản Discord: {e}"))?;

        if !user_res.status().is_success() {
            let status = user_res.status();
            return Err(format!("Discord trả lỗi khi lấy hồ sơ người dùng: {status}"));
        }

        let discord_user: DiscordUserResp = user_res
            .json()
            .await
            .map_err(|e| format!("Lỗi đọc hồ sơ Discord: {e}"))?;

        let safe_id = sanitize_discord_id(&discord_user.id);
        if safe_id.is_empty() {
            return Err("Discord ID không hợp lệ.".to_string());
        }

        let display_name = discord_user
            .global_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| discord_user.username.clone());
        let avatar_url = build_discord_avatar_url(&discord_user);
        let now_str = Local::now().format("%d/%m/%Y %H:%M").to_string();
        let now_unix = Local::now().timestamp();
        let session_token = random_hex_32();

        let is_owner = is_owner_admin_user(&safe_id, &discord_user.username);
        let assigned_role = if is_owner { "admin" } else { "user" }.to_string();
        let srv = self.server_mode_status();
        let web_origin = if srv.mode == "custom" && !srv.public_url.is_empty() {
            clean_web_url(&srv.public_url)
        } else {
            clean_web_url(fallback_origin)
        };
        let ip_clean = clean_ip_label(client_ip);

        // Pull latest global state before login so global ban/disable status is respected immediately
        self.sync_if_stale(5, false).await;

        let user_saved = {
            let mut store = self.store.lock();
            store.sessions.retain(|s| s.expires_at_unix > now_unix);
            store.deleted_users.remove(&safe_id);

            let user = if let Some(existing) =
                store.users.iter_mut().find(|u| u.discord_id == safe_id)
            {
                if existing.disabled && !is_owner {
                    return Err("Tài khoản web của bạn đang bị quản trị viên tạm khóa.".to_string());
                }
                existing.username = discord_user.username.clone();
                existing.display_name = display_name;
                existing.avatar_url = avatar_url;
                existing.role = assigned_role;
                if is_owner {
                    existing.disabled = false;
                }
                existing.last_login_at = now_str;
                if !web_origin.is_empty() {
                    existing.last_web_url = web_origin.clone();
                    push_unique_capped(&mut existing.known_webs, &web_origin, 25);
                }
                if !ip_clean.is_empty() {
                    existing.last_ip = ip_clean.clone();
                    push_unique_capped(&mut existing.known_ips, &ip_clean, 25);
                }
                existing.updated_at_unix = now_unix;
                existing.clone()
            } else {
                let mut known_webs = Vec::new();
                let mut known_ips = Vec::new();
                if !web_origin.is_empty() {
                    push_unique_capped(&mut known_webs, &web_origin, 25);
                }
                if !ip_clean.is_empty() {
                    push_unique_capped(&mut known_ips, &ip_clean, 25);
                }
                let u = WebUser {
                    discord_id: safe_id.clone(),
                    username: discord_user.username.clone(),
                    display_name,
                    avatar_url,
                    role: assigned_role,
                    disabled: false,
                    created_at: now_str.clone(),
                    last_login_at: now_str,
                    last_web_url: web_origin,
                    last_ip: ip_clean,
                    known_webs,
                    known_ips,
                    last_mc_accounts: 0,
                    last_mc_running: 0,
                    updated_at_unix: now_unix,
                };
                store.users.push(u.clone());
                u
            };

            store.sessions.push(SessionRecord {
                token: session_token.clone(),
                discord_id: safe_id.clone(),
                expires_at_unix: now_unix + SESSION_TTL_SECS,
            });
            store.save()?;
            user
        };

        // Immediately sync registered Discord user + web/IP to global registry
        let _ = self.sync_now(true).await;

        // Only the designated Owner Admin inherits legacy luckyvn-manager.json if present
        if is_owner {
            let legacy_path = ManagerStore::store_path();
            let target_path = user_store_path(&safe_id);
            if legacy_path.exists() && !target_path.exists() {
                if let Some(parent) = target_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&legacy_path, &target_path);
            }
        }

        // Ensure manager is initialized
        let _ = self.manager_for_user(&safe_id);
        Ok((user_saved, session_token))
    }

    pub fn extract_cookie(cookie_header: Option<&str>, name: &str) -> Option<String> {
        let raw = cookie_header?;
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                let tok = v.trim();
                if !tok.is_empty() {
                    return Some(tok.to_string());
                }
            }
        }
        None
    }

    pub fn extract_session_token(cookie_header: Option<&str>) -> Option<String> {
        Self::extract_cookie(cookie_header, SESSION_COOKIE_NAME)
    }

    pub fn extract_device_token(cookie_header: Option<&str>) -> Option<String> {
        Self::extract_cookie(cookie_header, DEVICE_COOKIE_NAME)
    }

    pub fn evaluate_user_license(
        &self,
        user: &WebUser,
        _cookie_header: Option<&str>,
    ) -> LicenseEvaluation {
        if is_web_user_admin(user) {
            return LicenseEvaluation {
                active: true,
                status: "admin".to_string(),
                reason: String::new(),
                key_masked: Some("QUẢN TRỊ VIÊN".to_string()),
                expires_text: Some("Vĩnh viễn".to_string()),
                tier: "admin".to_string(),
                max_accounts: None,
                allow_guild: true,
                allow_reforge: true,
                allow_enchant: true,
                allow_nuker: true,
                allow_auto_skill: true,
                allow_boss_farm: true,
                allow_daily: true,
                allow_chat_event: true,
            };
        }

        let now_unix = Local::now().timestamp();
        let store = self.store.lock();

        let bound_keys: Vec<&LicenseKey> = store
            .keys
            .iter()
            .filter(|k| k.bound_discord_id.as_deref() == Some(user.discord_id.as_str()))
            .collect();

        if bound_keys.is_empty() {
            return LicenseEvaluation {
                active: false,
                status: "required".to_string(),
                reason: "Vui lòng nhập Key kích hoạt cho tài khoản Discord của bạn.".to_string(),
                key_masked: None,
                expires_text: None,
                tier: "none".to_string(),
                max_accounts: Some(MINI_MAX_ACCOUNTS),
                allow_guild: false,
                allow_reforge: false,
                allow_enchant: false,
                allow_nuker: false,
                allow_auto_skill: false,
                allow_boss_farm: false,
                allow_daily: false,
                allow_chat_event: false,
            };
        }

        // 1 Key = 1 Tài khoản Discord (works from any device/browser logged into this Discord account).
        // Prioritize highest active tier (Premium > Pro > Mini) so upgrades take effect immediately.
        let mut best_active: Option<&LicenseKey> = None;
        for k in bound_keys.iter().rev() {
            if k.revoked {
                continue;
            }
            if let Some(exp) = k.expires_at_unix
                && exp <= now_unix
            {
                continue;
            }
            let better = match best_active {
                None => true,
                Some(cur) => key_tier_rank(&k.tier) > key_tier_rank(&cur.tier),
            };
            if better {
                best_active = Some(*k);
            }
        }
        if let Some(k) = best_active {
            let tier = normalize_key_tier(&k.tier);
            let is_premium = tier == "premium";
            let is_pro_or_premium = tier == "pro" || tier == "premium";
            let is_mini = tier == "mini";
            return LicenseEvaluation {
                active: true,
                status: "active".to_string(),
                reason: String::new(),
                key_masked: Some(mask_key(&k.key)),
                expires_text: Some(format_expiry_unix(k.expires_at_unix, k.duration_days, true)),
                max_accounts: tier_max_accounts(&tier),
                allow_guild: is_premium,
                allow_reforge: is_premium,
                allow_enchant: is_pro_or_premium,
                allow_nuker: is_pro_or_premium,
                allow_auto_skill: is_pro_or_premium,
                allow_boss_farm: is_premium,
                allow_daily: !is_mini,
                allow_chat_event: false,
                tier,
            };
        }

        // Otherwise all keys on this account are expired or revoked
        let latest = bound_keys.last().copied();
        if let Some(k) = latest
            && k.revoked
        {
            return LicenseEvaluation {
                active: false,
                status: "revoked".to_string(),
                reason: "Key của tài khoản này đã bị thu hồi. Vui lòng nhập Key mới để tiếp tục.".to_string(),
                key_masked: Some(mask_key(&k.key)),
                expires_text: None,
                tier: normalize_key_tier(&k.tier),
                max_accounts: Some(MINI_MAX_ACCOUNTS),
                allow_guild: false,
                allow_reforge: false,
                allow_enchant: false,
                allow_nuker: false,
                allow_auto_skill: false,
                allow_boss_farm: false,
                allow_daily: false,
                allow_chat_event: false,
            };
        }

        LicenseEvaluation {
            active: false,
            status: "expired".to_string(),
            reason: "Key của tài khoản này đã hết hạn sử dụng. Vui lòng nhập Key mới để gia hạn.".to_string(),
            key_masked: latest.map(|k| mask_key(&k.key)),
            expires_text: latest.map(|k| format_expiry_unix(k.expires_at_unix, k.duration_days, true)),
            tier: latest
                .map(|k| normalize_key_tier(&k.tier))
                .unwrap_or_else(|| "none".to_string()),
            max_accounts: Some(MINI_MAX_ACCOUNTS),
            allow_guild: false,
            allow_reforge: false,
            allow_enchant: false,
            allow_nuker: false,
            allow_auto_skill: false,
            allow_boss_farm: false,
            allow_daily: false,
            allow_chat_event: false,
        }
    }

    pub fn touch_user_presence(
        &self,
        discord_id: &str,
        _cookie_header: Option<&str>,
        web_origin: &str,
        client_ip: &str,
    ) {
        let srv = self.server_mode_status();
        let web = if srv.mode == "custom" && !srv.public_url.is_empty() {
            clean_web_url(&srv.public_url)
        } else {
            clean_web_url(web_origin)
        };
        let ip = clean_ip_label(client_ip);
        if web.is_empty() && ip.is_empty() {
            return;
        }
        let now_unix = Local::now().timestamp();
        let now_str = Local::now().format("%d/%m/%Y %H:%M").to_string();

        let mut store = self.store.lock();
        let mut changed = false;
        if let Some(u) = store.users.iter_mut().find(|u| u.discord_id == discord_id) {
            if !web.is_empty() && u.last_web_url != web {
                u.last_web_url = web.clone();
                push_unique_capped(&mut u.known_webs, &web, 25);
                changed = true;
            }
            if !ip.is_empty() && u.last_ip != ip {
                u.last_ip = ip.clone();
                push_unique_capped(&mut u.known_ips, &ip, 25);
                changed = true;
            }
            if changed {
                u.updated_at_unix = now_unix;
            }
        }
        for k in &mut store.keys {
            if k.bound_discord_id.as_deref() == Some(discord_id)
                && !k.revoked
                && k.expires_at_unix.is_none_or(|e| e > now_unix)
            {
                let mut k_changed = false;
                if !web.is_empty() && k.last_seen_web_url.as_deref() != Some(web.as_str()) {
                    k.last_seen_web_url = Some(web.clone());
                    k_changed = true;
                }
                if !ip.is_empty() && k.last_seen_ip.as_deref() != Some(ip.as_str()) {
                    k.last_seen_ip = Some(ip.clone());
                    k_changed = true;
                }
                if k_changed {
                    k.last_seen_at = Some(now_str.clone());
                    k.updated_at_unix = now_unix;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = store.save();
        }
    }

    pub fn activate_license_key(
        &self,
        user: &WebUser,
        raw_key: &str,
        cookie_header: Option<&str>,
        device_label: Option<&str>,
        web_origin: &str,
        client_ip: &str,
    ) -> Result<(String, LicenseKey), String> {
        let code = normalize_key(raw_key);
        if code.is_empty() {
            return Err("Vui lòng nhập mã Key kích hoạt.".to_string());
        }

        let existing_device = Self::extract_device_token(cookie_header);
        let device_token = existing_device.unwrap_or_else(random_hex_32);
        let now_unix = Local::now().timestamp();
        let now_str = Local::now().format("%d/%m/%Y %H:%M").to_string();
        let clean_label = device_label
            .map(|s| s.trim().chars().take(80).collect::<String>())
            .filter(|s| !s.is_empty());
        let srv = self.server_mode_status();
        let web_clean = if srv.mode == "custom" && !srv.public_url.is_empty() {
            clean_web_url(&srv.public_url)
        } else {
            clean_web_url(web_origin)
        };
        let ip_clean = clean_ip_label(client_ip);

        let mut store = self.store.lock();
        let idx = store
            .keys
            .iter()
            .position(|k| normalize_key(&k.key) == code)
            .ok_or_else(|| "Mã Key không tồn tại. Vui lòng kiểm tra lại.".to_string())?;

        let key = &mut store.keys[idx];
        if key.revoked {
            return Err("Mã Key này đã bị quản trị viên thu hồi.".to_string());
        }
        if let Some(exp) = key.expires_at_unix
            && exp <= now_unix
        {
            return Err("Mã Key này đã hết hạn sử dụng.".to_string());
        }

        match key.bound_discord_id.as_deref() {
            Some(owner_id) if owner_id != user.discord_id => {
                return Err(
                    "Mã Key này đã được kích hoạt cho một tài khoản Discord khác. Mỗi key chỉ dùng cho 1 tài khoản Discord!"
                        .to_string(),
                );
            }
            Some(_) => {
                // Already owned by this Discord user: allow seamlessly from any device!
                if let Some(lbl) = clean_label {
                    key.bound_device_label = Some(lbl);
                }
            }
            None => {
                // Brand new activation: strictly lock to 1 Discord account (no device lock)
                key.bound_discord_id = Some(user.discord_id.clone());
                key.bound_device_id = None;
                key.bound_device_label = clean_label;
                key.activated_at = Some(now_str.clone());
                if !web_clean.is_empty() {
                    key.activated_web_url = Some(web_clean.clone());
                }
                if !ip_clean.is_empty() {
                    key.activated_ip = Some(ip_clean.clone());
                }
                if key.expires_at_unix.is_none()
                    && let Some(days) = key.duration_days
                    && days > 0
                {
                    key.expires_at_unix = Some(now_unix + (days as i64) * 86_400);
                }
            }
        }

        if !web_clean.is_empty() {
            key.last_seen_web_url = Some(web_clean.clone());
        }
        if !ip_clean.is_empty() {
            key.last_seen_ip = Some(ip_clean.clone());
        }
        key.last_seen_at = Some(now_str);
        key.updated_at_unix = now_unix;

        let saved_key = key.clone();
        if let Some(u) = store.users.iter_mut().find(|u| u.discord_id == user.discord_id) {
            if !web_clean.is_empty() {
                u.last_web_url = web_clean.clone();
                push_unique_capped(&mut u.known_webs, &web_clean, 25);
            }
            if !ip_clean.is_empty() {
                u.last_ip = ip_clean.clone();
                push_unique_capped(&mut u.known_ips, &ip_clean, 25);
            }
            u.updated_at_unix = now_unix;
        }
        store.save()?;
        Ok((device_token, saved_key))
    }

    pub fn admin_list_keys(&self) -> Vec<AdminKeyDto> {
        let store = self.store.lock();
        let now_unix = Local::now().timestamp();
        let user_map: HashMap<&str, String> = store
            .users
            .iter()
            .map(|u| (u.discord_id.as_str(), format!("{} (@{})", u.display_name, u.username)))
            .collect();

        store
            .keys
            .iter()
            .rev()
            .map(|k| {
                let expired = k.expires_at_unix.is_some_and(|e| e <= now_unix);
                let status = if k.revoked {
                    "revoked"
                } else if expired {
                    "expired"
                } else if k.bound_discord_id.is_some() {
                    "active"
                } else {
                    "unused"
                };
                let tier = normalize_key_tier(&k.tier);
                let max_accounts = tier_max_accounts(&tier).unwrap_or(PRO_MAX_ACCOUNTS);
                AdminKeyDto {
                    key: k.key.clone(),
                    tier,
                    max_accounts,
                    note: k.note.clone(),
                    created_at: k.created_at.clone(),
                    duration_days: k.duration_days,
                    expires_at_unix: k.expires_at_unix,
                    expires_at_text: format_expiry_unix(
                        k.expires_at_unix,
                        k.duration_days,
                        k.bound_discord_id.is_some(),
                    ),
                    bound_discord_id: k.bound_discord_id.clone(),
                    bound_username: k
                        .bound_discord_id
                        .as_deref()
                        .and_then(|id| user_map.get(id).cloned()),
                    bound_device_bound: k.bound_device_id.is_some(),
                    bound_device_label: k.bound_device_label.clone(),
                    activated_at: k.activated_at.clone(),
                    activated_web_url: k.activated_web_url.clone(),
                    activated_ip: k.activated_ip.clone(),
                    last_seen_web_url: k.last_seen_web_url.clone(),
                    last_seen_ip: k.last_seen_ip.clone(),
                    last_seen_at: k.last_seen_at.clone(),
                    revoked: k.revoked,
                    status: status.to_string(),
                }
            })
            .collect()
    }

    pub fn admin_create_keys(
        &self,
        count: usize,
        duration_days: Option<u64>,
        note: String,
        custom_key: Option<String>,
        tier: String,
    ) -> Result<Vec<LicenseKey>, String> {
        let n = count.clamp(1, 50);
        let clean_note = note.trim().to_string();
        let clean_days = duration_days.filter(|d| *d > 0);
        let clean_tier = normalize_key_tier(&tier);
        let now_str = Local::now().format("%d/%m/%Y %H:%M").to_string();
        let now_unix = Local::now().timestamp();

        let mut store = self.store.lock();
        let mut created = Vec::new();

        if let Some(raw_custom) = custom_key
            .map(|s| normalize_key(&s))
            .filter(|s| !s.is_empty())
        {
            if raw_custom.len() < 4 {
                return Err("Key tùy chỉnh phải có ít nhất 4 ký tự.".to_string());
            }
            if store.keys.iter().any(|k| normalize_key(&k.key) == raw_custom) {
                return Err("Mã Key này đã tồn tại.".to_string());
            }
            store.deleted_keys.remove(&raw_custom);
            let item = LicenseKey {
                key: raw_custom,
                tier: clean_tier,
                note: clean_note,
                created_at: now_str,
                duration_days: clean_days,
                expires_at_unix: None,
                bound_discord_id: None,
                bound_device_id: None,
                bound_device_label: None,
                activated_at: None,
                activated_web_url: None,
                activated_ip: None,
                last_seen_web_url: None,
                last_seen_ip: None,
                last_seen_at: None,
                revoked: false,
                updated_at_unix: now_unix,
            };
            store.keys.push(item.clone());
            created.push(item);
        } else {
            for _ in 0..n {
                let mut candidate = generate_license_key_code(&clean_tier);
                while store.keys.iter().any(|k| k.key == candidate) {
                    candidate = generate_license_key_code(&clean_tier);
                }
                store.deleted_keys.remove(&candidate);
                let item = LicenseKey {
                    key: candidate,
                    tier: clean_tier.clone(),
                    note: clean_note.clone(),
                    created_at: now_str.clone(),
                    duration_days: clean_days,
                    expires_at_unix: None,
                    bound_discord_id: None,
                    bound_device_id: None,
                    bound_device_label: None,
                    activated_at: None,
                    activated_web_url: None,
                    activated_ip: None,
                    last_seen_web_url: None,
                    last_seen_ip: None,
                    last_seen_at: None,
                    revoked: false,
                    updated_at_unix: now_unix,
                };
                store.keys.push(item.clone());
                created.push(item);
            }
        }

        store.save()?;
        Ok(created)
    }

    pub fn admin_set_key_tier(&self, raw_key: &str, tier: &str) -> Result<String, String> {
        let code = normalize_key(raw_key);
        let clean_tier = normalize_key_tier(tier);
        let now_unix = Local::now().timestamp();
        let bound_did = {
            let mut store = self.store.lock();
            let target = store
                .keys
                .iter_mut()
                .find(|k| normalize_key(&k.key) == code)
                .ok_or_else(|| "Không tìm thấy Key.".to_string())?;
            target.tier = clean_tier.clone();
            target.updated_at_unix = now_unix;
            let did = target.bound_discord_id.clone();
            store.save()?;
            did
        };
        if let Some(did) = bound_did {
            let _ = self.manager_for_user(&did);
        }
        Ok(clean_tier)
    }

    pub fn admin_reset_key_device(&self, raw_key: &str) -> Result<(), String> {
        let code = normalize_key(raw_key);
        let now_unix = Local::now().timestamp();
        let mut store = self.store.lock();
        let target = store
            .keys
            .iter_mut()
            .find(|k| normalize_key(&k.key) == code)
            .ok_or_else(|| "Không tìm thấy Key.".to_string())?;
        target.bound_device_id = None;
        target.bound_device_label = None;
        target.updated_at_unix = now_unix;
        store.save()
    }

    pub fn admin_unbind_key(&self, raw_key: &str) -> Result<(), String> {
        let code = normalize_key(raw_key);
        let now_unix = Local::now().timestamp();
        let owner_to_stop = {
            let mut store = self.store.lock();
            let target = store
                .keys
                .iter_mut()
                .find(|k| normalize_key(&k.key) == code)
                .ok_or_else(|| "Không tìm thấy Key.".to_string())?;
            let owner = target.bound_discord_id.take();
            target.bound_device_id = None;
            target.bound_device_label = None;
            target.activated_at = None;
            target.activated_web_url = None;
            target.activated_ip = None;
            target.last_seen_web_url = None;
            target.last_seen_ip = None;
            target.last_seen_at = None;
            target.expires_at_unix = None;
            target.updated_at_unix = now_unix;
            store.save()?;
            owner
        };
        if let Some(uid) = owner_to_stop {
            let mgr_opt = self.managers.lock().get(&uid).cloned();
            if let Some(mgr) = mgr_opt {
                mgr.stop_many(vec![]);
            }
        }
        Ok(())
    }

    pub fn admin_revoke_key(&self, raw_key: &str, revoked: bool) -> Result<(), String> {
        let code = normalize_key(raw_key);
        let now_unix = Local::now().timestamp();
        let owner_to_stop = {
            let mut store = self.store.lock();
            let target = store
                .keys
                .iter_mut()
                .find(|k| normalize_key(&k.key) == code)
                .ok_or_else(|| "Không tìm thấy Key.".to_string())?;
            target.revoked = revoked;
            target.updated_at_unix = now_unix;
            let owner = if revoked {
                target.bound_discord_id.clone()
            } else {
                None
            };
            store.save()?;
            owner
        };
        if let Some(uid) = owner_to_stop {
            let mgr_opt = self.managers.lock().get(&uid).cloned();
            if let Some(mgr) = mgr_opt {
                mgr.stop_many(vec![]);
            }
        }
        Ok(())
    }

    pub fn admin_delete_key(&self, raw_key: &str) -> Result<(), String> {
        let code = normalize_key(raw_key);
        let now_unix = Local::now().timestamp();
        let owner_to_stop = {
            let mut store = self.store.lock();
            let Some(pos) = store.keys.iter().position(|k| normalize_key(&k.key) == code) else {
                return Err("Không tìm thấy Key.".to_string());
            };
            let removed = store.keys.remove(pos);
            store.deleted_keys.insert(code, now_unix);
            store.save()?;
            removed.bound_discord_id
        };
        if let Some(uid) = owner_to_stop {
            let mgr_opt = self.managers.lock().get(&uid).cloned();
            if let Some(mgr) = mgr_opt {
                mgr.stop_many(vec![]);
            }
        }
        Ok(())
    }

    pub fn authenticate_cookie(&self, cookie_header: Option<&str>) -> Option<WebUser> {
        let token = Self::extract_session_token(cookie_header)?;
        let now_unix = Local::now().timestamp();
        let store = self.store.lock();
        let sess = store
            .sessions
            .iter()
            .find(|s| s.token == token && s.expires_at_unix > now_unix)?;
        let mut user = store
            .users
            .iter()
            .find(|u| u.discord_id == sess.discord_id && (!u.disabled || is_web_user_admin(u)))?
            .clone();
        user.role = if is_web_user_admin(&user) {
            "admin".to_string()
        } else {
            "user".to_string()
        };
        Some(user)
    }

    pub fn logout_cookie(&self, cookie_header: Option<&str>) {
        let Some(token) = Self::extract_session_token(cookie_header) else {
            return;
        };
        let mut store = self.store.lock();
        let before = store.sessions.len();
        store.sessions.retain(|s| s.token != token);
        if store.sessions.len() != before {
            let _ = store.save();
        }
    }

    pub fn manager_for_user(&self, discord_id: &str) -> Arc<BotManager> {
        let safe_id = sanitize_discord_id(discord_id);
        let (allow_daily, allow_chat_event) = {
            let store = self.store.lock();
            if is_admin_id_in_store(&store, &safe_id) {
                (true, true)
            } else {
                let now_unix = Local::now().timestamp();
                let best_active_tier = store
                    .keys
                    .iter()
                    .rev()
                    .filter(|k| {
                        k.bound_discord_id.as_deref() == Some(safe_id.as_str())
                            && !k.revoked
                            && k.expires_at_unix.is_none_or(|e| e > now_unix)
                    })
                    .max_by_key(|k| key_tier_rank(&k.tier))
                    .map(|k| normalize_key_tier(&k.tier));
                let is_pro_or_premium = best_active_tier
                    .as_deref()
                    .is_some_and(|t| t == "pro" || t == "premium");
                // Auto Chat Point is strictly locked for ALL license keys (Mini, Pro, Premium) —
                // ONLY Admin Discord accounts (@realheung_, @dino9632) can enable it!
                (is_pro_or_premium, false)
            }
        };
        let mut map = self.managers.lock();
        if let Some(mgr) = map.get(&safe_id) {
            mgr.set_auto_daily_enabled(allow_daily);
            mgr.set_hidden_chat_event_enabled(allow_chat_event);
            return Arc::clone(mgr);
        }
        let path = user_store_path(&safe_id);
        let mgr = BotManager::new_with_path(path);
        mgr.set_auto_daily_enabled(allow_daily);
        mgr.set_hidden_chat_event_enabled(allow_chat_event);
        map.insert(safe_id, Arc::clone(&mgr));
        mgr
    }

    pub fn list_users_admin(&self) -> Vec<AdminUserSummaryDto> {
        let (users, keys) = {
            let store = self.store.lock();
            (store.users.clone(), store.keys.clone())
        };
        let now_unix = Local::now().timestamp();
        let loaded_managers = self.managers.lock().clone();
        users
            .into_iter()
            .map(|u| {
                let (local_acc, local_run) = if let Some(mgr) = loaded_managers.get(&u.discord_id) {
                    mgr.quick_counts()
                } else {
                    let path = user_store_path(&u.discord_id);
                    let count = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|raw| serde_json::from_str::<ManagerStore>(&raw).ok())
                        .map(|s| s.accounts.len())
                        .unwrap_or(0);
                    (count, 0)
                };
                let mc_accounts = local_acc.max(u.last_mc_accounts);
                let mc_running = local_run.max(u.last_mc_running);
                let is_owner = is_web_user_admin(&u);
                let (license_key, license_status, license_tier) = if is_owner {
                    (None, "admin".to_string(), Some("admin".to_string()))
                } else if let Some(k) = keys
                    .iter()
                    .rev()
                    .filter(|k| {
                        k.bound_discord_id.as_deref() == Some(u.discord_id.as_str())
                            && !k.revoked
                            && k.expires_at_unix.is_none_or(|e| e > now_unix)
                    })
                    .max_by_key(|k| key_tier_rank(&k.tier))
                    .or_else(|| {
                        keys.iter()
                            .rev()
                            .find(|k| k.bound_discord_id.as_deref() == Some(u.discord_id.as_str()))
                    })
                {
                    let expired = k.expires_at_unix.is_some_and(|e| e <= now_unix);
                    let st = if k.revoked {
                        "revoked"
                    } else if expired {
                        "expired"
                    } else {
                        "active"
                    };
                    (Some(k.key.clone()), st.to_string(), Some(normalize_key_tier(&k.tier)))
                } else {
                    (None, "none".to_string(), None)
                };
                AdminUserSummaryDto {
                    discord_id: u.discord_id,
                    username: u.username,
                    display_name: u.display_name,
                    avatar_url: u.avatar_url,
                    role: if is_owner { "admin" } else { "user" }.to_string(),
                    disabled: u.disabled && !is_owner,
                    created_at: u.created_at,
                    last_login_at: u.last_login_at,
                    last_web_url: u.last_web_url,
                    last_ip: u.last_ip,
                    known_webs: u.known_webs,
                    known_ips: u.known_ips,
                    mc_accounts,
                    mc_running,
                    license_key,
                    license_status,
                    license_tier,
                }
            })
            .collect()
    }

    pub fn set_user_role(
        &self,
        _actor_id: &str,
        target_id: &str,
        role: &str,
    ) -> Result<(), String> {
        if is_admin_id_in_store(&self.store.lock(), target_id) {
            return Err("Không thể thay đổi quyền quản trị viên mặc định.".to_string());
        }
        if role == "admin" {
            return Err("Chỉ tài khoản quản trị viên (@realheung_, @dino9632) mới được có quyền quản trị viên.".to_string());
        }
        Ok(())
    }

    pub fn set_user_disabled(
        &self,
        actor_id: &str,
        target_id: &str,
        disabled: bool,
    ) -> Result<(), String> {
        if (actor_id == target_id || is_admin_id_in_store(&self.store.lock(), target_id)) && disabled {
            return Err("Không thể khóa tài khoản quản trị viên.".to_string());
        }
        let now_unix = Local::now().timestamp();
        {
            let mut store = self.store.lock();
            let target = store
                .users
                .iter_mut()
                .find(|u| u.discord_id == target_id)
                .ok_or_else(|| "Không tìm thấy người dùng.".to_string())?;
            target.disabled = disabled;
            target.updated_at_unix = now_unix;
            if disabled {
                store.sessions.retain(|s| s.discord_id != target_id);
            }
            store.save()?;
        }
        if disabled {
            let mgr_opt = self.managers.lock().get(target_id).cloned();
            if let Some(mgr) = mgr_opt {
                mgr.stop_many(vec![]);
            }
        }
        Ok(())
    }

    pub fn delete_user(&self, actor_id: &str, target_id: &str) -> Result<(), String> {
        if actor_id == target_id || is_admin_id_in_store(&self.store.lock(), target_id) {
            return Err("Không thể xóa tài khoản quản trị viên.".to_string());
        }
        let now_unix = Local::now().timestamp();
        {
            let mut store = self.store.lock();
            let before = store.users.len();
            store.users.retain(|u| u.discord_id != target_id);
            if store.users.len() == before {
                return Err("Không tìm thấy người dùng.".to_string());
            }
            store.sessions.retain(|s| s.discord_id != target_id);
            store.deleted_users.insert(target_id.to_string(), now_unix);
            store.save()?;
        }
        let mgr_opt = self.managers.lock().remove(target_id);
        if let Some(mgr) = mgr_opt {
            mgr.stop_many(vec![]);
        }
        Ok(())
    }

    pub fn stop_all_bots(&self) {
        let managers: Vec<Arc<BotManager>> = self.managers.lock().values().cloned().collect();
        for mgr in managers {
            mgr.stop_many(vec![]);
        }
    }
}
